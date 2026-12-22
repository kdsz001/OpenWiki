import { useCallback, useEffect, useRef, useState } from "react";
import { invoke } from "@tauri-apps/api/core";
import { useTranslation } from "react-i18next";
import { Check, Copy, FileText, Image as ImageIcon, Link2, Search } from "lucide-react";
import { searchContent } from "../../services/dataHubService";
import { queryContent } from "../../services/storageService";
import type { CapturedContent } from "../../types/content";
import { describeResult, splitMatches } from "./results";

const RECENT_COUNT = 8;
const SEARCH_DELAY = 150;
const isMac = /Mac/i.test(navigator.userAgent);

function Marked({ text, query }: { text: string; query: string }) {
  return (
    <>
      {splitMatches(text, query).map((part, i) =>
        part.match ? (
          <mark key={i} className="bg-orange-200/70 dark:bg-orange-500/35 text-inherit rounded-sm">{part.text}</mark>
        ) : (
          <span key={i}>{part.text}</span>
        )
      )}
    </>
  );
}

interface QuickSearchProps {
  hideSensitive: boolean;
  onClose: () => void;
  onOpenItem: (id: string) => void;
}

/** Search over everything saved: type, pick with the arrow keys, Enter copies it. */
export function QuickSearch({ hideSensitive, onClose, onOpenItem }: QuickSearchProps) {
  const { t } = useTranslation("common");
  const [query, setQuery] = useState("");
  /** Half-typed pinyin is not worth searching for: wait until the characters are chosen. */
  const [composing, setComposing] = useState(false);
  /** The query the visible results belong to. */
  const [shown, setShown] = useState<{ query: string; items: CapturedContent[] } | null>(null);
  const [selected, setSelected] = useState(0);
  const [copiedId, setCopiedId] = useState<string | null>(null);
  const [failed, setFailed] = useState(false);
  const inputRef = useRef<HTMLInputElement>(null);
  const listRef = useRef<HTMLUListElement>(null);

  useEffect(() => {
    // Pressing the shortcut again puts the cursor back, ready to type over the old words.
    const focus = () => { inputRef.current?.focus(); inputRef.current?.select(); };
    focus();
    window.addEventListener("focus", focus);
    window.addEventListener("quick-search-focus", focus);
    return () => {
      window.removeEventListener("focus", focus);
      window.removeEventListener("quick-search-focus", focus);
    };
  }, []);

  useEffect(() => {
    if (composing) return;
    let stale = false;
    const words = query.trim();
    const timer = setTimeout(async () => {
      try {
        const items = words
          ? await searchContent(words, hideSensitive)
          : (await queryContent("all", null, hideSensitive, RECENT_COUNT, 0)).items;
        if (stale) return;
        setShown({ query: words, items });
        setSelected(0);
      } catch (e) {
        console.error("Search failed:", e);
        if (!stale) setShown({ query: words, items: [] });
      }
    }, words ? SEARCH_DELAY : 0);
    return () => {
      stale = true;
      clearTimeout(timer);
    };
  }, [query, composing, hideSensitive]);

  const items = shown?.items ?? [];

  useEffect(() => {
    listRef.current?.children[selected]?.scrollIntoView({ block: "nearest" });
  }, [selected]);

  const cancel = useCallback(() => {
    invoke("forget_quick_search_origin").catch(() => {});
    onClose();
  }, [onClose]);

  const openItem = useCallback((item: CapturedContent) => {
    invoke("forget_quick_search_origin").catch(() => {});
    onOpenItem(item.id);
  }, [onOpenItem]);

  const copyItem = useCallback(async (item: CapturedContent) => {
    setFailed(false);
    try {
      await invoke("copy_content", { id: item.id });
      setCopiedId(item.id);
      // Long enough to see the tick, then back to the app the user came from.
      setTimeout(() => {
        onClose();
        invoke("return_from_quick_search").catch(() => {});
      }, 350);
    } catch (e) {
      console.error("Copy failed:", e);
      setFailed(true);
    }
  }, [onClose]);

  const onKeyDown = (e: React.KeyboardEvent) => {
    // Enter and arrows belong to the Chinese input method while it is composing.
    if (e.nativeEvent.isComposing || e.keyCode === 229) return;
    if (e.key === "Escape") {
      e.preventDefault();
      cancel();
    } else if (e.key === "ArrowDown" || e.key === "ArrowUp") {
      e.preventDefault();
      if (items.length === 0) return;
      const step = e.key === "ArrowDown" ? 1 : -1;
      setSelected((at) => (at + step + items.length) % items.length);
    } else if (e.key === "Enter") {
      e.preventDefault();
      // Results of an older query must not be copied by a fast Enter.
      const item = shown?.query === query.trim() ? items[selected] : undefined;
      if (!item) return;
      if (e.metaKey || e.ctrlKey) openItem(item);
      else void copyItem(item);
    }
  };

  return (
    <div
      className="fixed inset-0 z-40 flex justify-center items-start pt-[12vh] px-6 bg-stone-900/25 dark:bg-black/50"
      onMouseDown={(e) => { if (e.target === e.currentTarget) cancel(); }}
    >
      <div
        role="dialog"
        aria-modal="true"
        aria-label={t("quickSearch.title")}
        onKeyDown={onKeyDown}
        className="w-full max-w-[640px] max-h-[70vh] flex flex-col overflow-hidden rounded-2xl shadow-2xl
                   bg-white dark:bg-[#1C1917] border border-[#E7E5E4] dark:border-[#3D3935]"
      >
        <div className="flex items-center gap-3 px-5 border-b border-[#E7E5E4] dark:border-[#3D3935]">
          <Search className="w-5 h-5 flex-none text-[#57534E] dark:text-[#A8A29E]" aria-hidden />
          <input
            ref={inputRef}
            type="text"
            value={query}
            onChange={(e) => setQuery(e.target.value)}
            onCompositionStart={() => setComposing(true)}
            onCompositionEnd={() => setComposing(false)}
            placeholder={t("quickSearch.placeholder")}
            aria-label={t("quickSearch.title")}
            className="flex-1 min-w-0 h-14 text-base bg-transparent outline-none text-[#1C1917] dark:text-[#FAFAF8]
                       placeholder:text-[#78716C] dark:placeholder:text-[#A8A29E]"
          />
        </div>

        {shown && items.length === 0 ? (
          <p className="px-5 py-10 text-center text-sm text-[#57534E] dark:text-[#A8A29E]">
            {shown.query ? t("quickSearch.nothing", { query: shown.query }) : t("quickSearch.empty")}
          </p>
        ) : (
          <ul ref={listRef} className="flex-1 min-h-0 overflow-y-auto p-2" aria-label={t("quickSearch.results")}>
            {items.map((item, index) => {
              const { title, detail } = describeResult(item, shown?.query ?? "");
              const Icon = item.content_type === "image" ? ImageIcon : item.content_type === "url" ? Link2 : FileText;
              const active = index === selected;
              const copied = copiedId === item.id;
              return (
                <li
                  key={item.id}
                  aria-current={active}
                  onMouseMove={() => { if (!active) setSelected(index); }}
                  className={`group relative flex items-center rounded-xl ${active ? "bg-[#FFF7ED] dark:bg-[#431407]" : ""}`}
                >
                  <button
                    type="button"
                    tabIndex={-1}
                    onClick={() => openItem(item)}
                    className="flex-1 min-w-0 flex items-start gap-3 px-3 py-2.5 text-left"
                  >
                    <Icon className="w-4 h-4 mt-0.5 flex-none text-[#57534E] dark:text-[#A8A29E]" aria-hidden />
                    <span className="flex-1 min-w-0">
                      <span className="block truncate text-sm font-medium text-[#1C1917] dark:text-[#FAFAF8]">
                        <Marked text={title || t("content:card.noContent")} query={shown?.query ?? ""} />
                      </span>
                      {detail && (
                        <span className="block truncate mt-0.5 text-xs text-[#57534E] dark:text-[#D6D3D1]">
                          <Marked text={detail} query={shown?.query ?? ""} />
                        </span>
                      )}
                      <span className="block truncate mt-0.5 text-xs text-[#78716C] dark:text-[#A8A29E]">
                        {item.source_app} · {new Date(item.captured_at).toLocaleDateString()}
                      </span>
                    </span>
                  </button>
                  {(active || copied) && (
                    <button
                      type="button"
                      tabIndex={-1}
                      onClick={() => void copyItem(item)}
                      className="flex-none flex items-center gap-1.5 h-8 mr-3 px-3 rounded-md text-xs font-semibold
                                 bg-[#F97316] text-[#1C1917] hover:bg-[#FB923C]"
                    >
                      {copied ? <Check className="w-3.5 h-3.5" aria-hidden /> : <Copy className="w-3.5 h-3.5" aria-hidden />}
                      {copied ? t("quickSearch.copied") : t("action.copy")}
                    </button>
                  )}
                </li>
              );
            })}
          </ul>
        )}

        <p role="status" className="flex-none px-5 py-2.5 text-xs border-t border-[#E7E5E4] dark:border-[#3D3935] text-[#57534E] dark:text-[#A8A29E]">
          {failed ? t("quickSearch.copyFailed") : t("quickSearch.hint", { open: isMac ? "⌘↵" : "Ctrl+↵" })}
        </p>
      </div>
    </div>
  );
}
