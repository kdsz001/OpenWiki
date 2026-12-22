import { useState, useEffect, useRef, useCallback } from "react";
import { useTranslation } from "react-i18next";
import { listen } from "@tauri-apps/api/event";
import { ClipboardList, Target, Settings, Search, BookOpen } from "lucide-react";
import { ContentList } from "./features/content-list/ContentList";
import { SettingsView } from "./features/settings/SettingsView";
import { RadarView } from "./features/digest/RadarView";
import { WikiView } from "./features/wiki/WikiView";
import { WikiPageDetail } from "./features/wiki/WikiPageDetail";
import { UpdateBanner } from "./features/update/UpdateBanner";
import { QuickSearch } from "./features/quick-search/QuickSearch";
import { WhatsNewDialog } from "./features/whats-new/WhatsNewDialog";
import { PreAuthModal } from "./features/automation/PreAuthModal";
import { AutomationNotices } from "./features/automation/AutomationNotices";
import { useSettingsStore } from "./stores/settingsStore";
import { useContentStore } from "./stores/contentStore";
import { useWikiStore } from "./stores/wikiStore";
import { getWikiPage } from "./services/wikiService";
import type { WikiPage } from "./types/wiki";
import { KNOWLEDGE_AND_INSIGHTS } from "./featureFlags";

type TabId = "content" | "wiki" | "digest" | "settings";

interface TabItem {
  id: TabId;
  labelKey: string;
  icon: React.ComponentType<{ className?: string }>;
}

const TAB_DEFS = [
  { id: "content", labelKey: "nav.content", icon: ClipboardList },
  { id: "wiki", labelKey: "nav.wiki", icon: BookOpen },
  { id: "digest", labelKey: "nav.digest", icon: Target },
  { id: "settings", labelKey: "nav.settings", icon: Settings },
].filter((tab) => KNOWLEDGE_AND_INSIGHTS || (tab.id !== "wiki" && tab.id !== "digest")) as TabItem[];

function App() {
  const { t } = useTranslation();
  const [activeTab, setActiveTab] = useState<TabId>("content");
  const [searchOpen, setSearchOpen] = useState(false);
  const loadFromDB = useSettingsStore((s) => s.loadFromDB);
  const sensitiveFilterEnabled = useSettingsStore((s) => s.sensitiveFilterEnabled);
  const setHighlightedIds = useContentStore((s) => s.setHighlightedIds);
  const deleteWikiPageInStore = useWikiStore((s) => s.deletePage);
  const [previewWikiPage, setPreviewWikiPage] = useState<WikiPage | null>(null);

  // Track scroll positions per tab for restore on switch-back
  const scrollPositions = useRef<Record<TabId, number>>({
    content: 0,
    wiki: 0,
    digest: 0,
    settings: 0,
  });

  // Load settings from database on startup
  useEffect(() => {
    loadFromDB();
  }, [loadFromDB]);

  // Save scroll position before switching away, then switch tab
  const switchTab = useCallback(
    (newTab: TabId, highlightIds?: string[]) => {
      // Save current scroll position
      scrollPositions.current[activeTab] = window.scrollY;

      // Set highlights if navigating to content with specific IDs
      if (newTab === "content" && highlightIds && highlightIds.length > 0) {
        setHighlightedIds(highlightIds);
      }

      setActiveTab(newTab);

      // Restore scroll position for the new tab
      // (skip restore if we have highlights — ContentList will handle scroll-to-item)
      if (!(newTab === "content" && highlightIds && highlightIds.length > 0)) {
        requestAnimationFrame(() => {
          window.scrollTo(0, scrollPositions.current[newTab]);
        });
      }
    },
    [activeTab, setHighlightedIds]
  );

  // Listen for tab navigation events from the tray menu
  useEffect(() => {
    const unlisten = listen<string>("navigate-tab", (event) => {
      const tab = event.payload as TabId;
      if (TAB_DEFS.some((td) => td.id === tab)) {
        switchTab(tab);
      }
    });

    return () => {
      unlisten.then((fn) => fn());
    };
  }, [switchTab]);

  // ⌘⇧Y anywhere, ⌘F inside the window. Pressed while the search is open, it takes the cursor back.
  useEffect(() => {
    const open = () => {
      setSearchOpen(true);
      window.dispatchEvent(new Event("quick-search-focus"));
    };
    const unlisten = listen("quick-search:open", open);
    const onKeyDown = (e: KeyboardEvent) => {
      if (e.key.toLowerCase() === "f" && (e.metaKey || e.ctrlKey) && !e.shiftKey && !e.altKey) {
        e.preventDefault();
        open();
      }
    };
    window.addEventListener("keydown", onKeyDown);
    return () => {
      unlisten.then((fn) => fn());
      window.removeEventListener("keydown", onKeyDown);
    };
  }, []);

  const closeSearch = useCallback(() => setSearchOpen(false), []);
  const openSearchResult = useCallback((id: string) => {
    setSearchOpen(false);
    switchTab("content", [id]);
  }, [switchTab]);

  // Listen for "navigate-to-content" events from ReportCard's "跳转原文" button
  useEffect(() => {
    const handler = (e: Event) => {
      const customEvent = e as CustomEvent<{ contentIds?: string[] }>;
      const contentIds = customEvent.detail?.contentIds ?? [];
      switchTab("content", contentIds);
    };
    window.addEventListener("navigate-to-content", handler);
    return () => window.removeEventListener("navigate-to-content", handler);
  }, [switchTab]);

  // Listen for "navigate-to-wiki-page" events from ContentCard's knowledge tags.
  // Instead of switching to the wiki tab, open the page detail as an overlay
  // on top of whatever tab the user is currently on — keeps context.
  useEffect(() => {
    const handler = async (e: Event) => {
      const customEvent = e as CustomEvent<{ pageId?: string }>;
      const pageId = customEvent.detail?.pageId;
      if (!pageId) return;
      try {
        const page = await getWikiPage(pageId);
        if (page) setPreviewWikiPage(page);
      } catch (err) {
        console.error("Failed to load wiki page for preview:", err);
      }
    };
    window.addEventListener("navigate-to-wiki-page", handler);
    return () => window.removeEventListener("navigate-to-wiki-page", handler);
  }, []);

  return (
    <div className="min-h-screen relative overflow-hidden bg-[#FAFAF8] dark:bg-[#0C0A09] transition-colors duration-300">
      {/* Header: single-row layout, traffic lights + brand + tabs + search in one bar */}
      <header className="sticky top-0 z-10 bg-white/30 dark:bg-white/[0.03] backdrop-blur-xl border-b border-white/10 dark:border-white/[0.06]" data-tauri-drag-region>
        <div className="relative flex items-center pl-[78px] pr-4 h-[40px]" data-tauri-drag-region>
          {/* Brand — left side, after traffic lights */}
          <span className="text-base font-bold text-orange-500 flex-shrink-0" data-tauri-drag-region>
            OpenWiki
          </span>

          {/* Tab navigation — absolute center in the full header width */}
          <nav className="absolute inset-0 flex items-center justify-center pointer-events-none" data-tauri-drag-region>
            <div className="inline-flex bg-gray-100/60 dark:bg-white/[0.06] rounded-md p-0.5 pointer-events-auto">
              {TAB_DEFS.map((tab) => {
                const IconComponent = tab.icon;
                return (
                  <button
                    key={tab.id}
                    onClick={() => switchTab(tab.id)}
                    className={`
                      flex items-center gap-1 px-3 py-1 text-[13px] font-medium
                      rounded transition-all duration-200
                      ${
                        activeTab === tab.id
                          ? "bg-white dark:bg-white/[0.15] text-orange-500 dark:text-orange-400 shadow-sm"
                          : "text-gray-500 dark:text-slate-400 hover:text-gray-700 dark:hover:text-slate-300"
                      }
                    `}
                  >
                    <IconComponent className="w-3.5 h-3.5" />
                    <span>{t(tab.labelKey)}</span>
                  </button>
                );
              })}
            </div>
          </nav>

          {/* Spacer to push search to right */}
          <div className="flex-1" data-tauri-drag-region />

          <button
            onClick={() => setSearchOpen(true)}
            className="flex-shrink-0 p-1.5 text-gray-400 dark:text-slate-500 hover:text-orange-500 dark:hover:text-orange-400
                       hover:bg-white/50 dark:hover:bg-white/[0.08] rounded-lg transition-all"
            title={t("action.search")}
          >
            <Search className="w-4 h-4" />
          </button>
        </div>
      </header>

      {/* Update available — shown when backend emits `update-available` on startup */}
      <UpdateBanner />

      {/* One-time card after an update that brings a new feature */}
      <WhatsNewDialog />

      {/* Automation permission denial banner + grant/dismiss toasts */}
      <AutomationNotices />

      {/* Tab content — relative z-index above orbs.
          All tabs stay mounted (toggled via CSS `display`) so their state
          — open chat sessions, scroll positions, form input, filter
          selections, etc. — persists across tab switches. Originally
          conditional-rendered, which wiped e.g. the WikiAskSidebar chat
          every time the user glanced at the Content tab. Scanned for
          persistent intervals / polling / global keyboard handlers
          before the switch; none exist on these tabs, so the cost of
          keeping all five mounted is just React reconciliation overhead
          (negligible at ~150 wiki pages). */}
      <main className="relative z-[1]">
        <div style={{ display: activeTab === "content" ? "block" : "none" }}>
          <ContentList />
        </div>
        {KNOWLEDGE_AND_INSIGHTS && (
          <>
            <div style={{ display: activeTab === "wiki" ? "block" : "none" }}>
              <WikiView active={activeTab === "wiki"} />
            </div>
            <div style={{ display: activeTab === "digest" ? "block" : "none" }}>
              <RadarView active={activeTab === "digest"} />
            </div>
          </>
        )}
        <div style={{ display: activeTab === "settings" ? "block" : "none" }}>
          <SettingsView />
        </div>
      </main>

      {/* Wiki page detail overlay — shown when user clicks a knowledge tag
          on a content card. Lets them peek the linked wiki page without
          leaving the current tab. */}
      {previewWikiPage && (
        <WikiPageDetail
          page={previewWikiPage}
          onClose={() => setPreviewWikiPage(null)}
          onDelete={async (id) => {
            await deleteWikiPageInStore(id);
            setPreviewWikiPage(null);
          }}
          onNavigateToContent={(contentId) => {
            setPreviewWikiPage(null);
            switchTab("content", [contentId]);
          }}
        />
      )}

      {searchOpen && (
        <QuickSearch hideSensitive={sensitiveFilterEnabled} onClose={closeSearch} onOpenItem={openSearchResult} />
      )}

      {/* First-launch Automation permission modal — fullscreen overlay */}
      <PreAuthModal />

      {/* Floating bubble is now a separate always-on-top window (BubbleView) */}
    </div>
  );
}

export default App;
