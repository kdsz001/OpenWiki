import { useCallback, useEffect, useLayoutEffect, useRef, useState } from "react";
import { invoke } from "@tauri-apps/api/core";
import { listen } from "@tauri-apps/api/event";
import { useTranslation } from "react-i18next";
import { Bookmark, Check, CircleAlert } from "lucide-react";
import "./round-bubble.css";

export type Side = "left" | "center" | "right";

export interface RoundBubbleInfo {
  side: Side;
  /** The system draws the glass behind this page. */
  native: boolean;
}

interface PendingCapture {
  content_type: string;
  preview: string;
  source_app: string;
  raw_text: string | null;
  image_path: string | null;
  pending_id?: number;
  /** Already saved from the tray menu: only confirm it. */
  saved_id?: string;
}

/** offer → saving → saved (→ note → noted, or → undone) → closing; saving can also end in failed. */
type Phase = "offer" | "saving" | "saved" | "note" | "noted" | "undone" | "failed" | "closing";

const DEFAULT_SECONDS = 4;
/** Resting on the circle opens it; just passing over it does not. */
const OPEN_DELAY = 300;
const CLOSE_DELAY = 250;
const AFTER_LOOK = 2000;
const DRAG_THRESHOLD = 4;

const errorText = (e: unknown) => (typeof e === "string" ? e : e instanceof Error ? e.message : String(e));

export default function RoundBubble({ info }: { info: RoundBubbleInfo }) {
  const { t } = useTranslation("common");
  const [capture, setCapture] = useState<PendingCapture | null>(null);
  const [phase, setPhase] = useState<Phase>("offer");
  const [side, setSide] = useState<Side>(info.side);
  const [hover, setHover] = useState(false);
  const [open, setOpen] = useState(false);
  const [savedId, setSavedId] = useState<string | null>(null);
  const [note, setNote] = useState("");
  const [error, setError] = useState("");

  const capsuleRef = useRef<HTMLDivElement>(null);
  const rowRef = useRef<HTMLDivElement>(null);
  const noteRef = useRef<HTMLInputElement>(null);
  const phaseRef = useRef<Phase>("offer");
  const captureRef = useRef<PendingCapture | null>(null);
  const settingsRef = useRef({ wait: DEFAULT_SECONDS * 1000, saveOnTimeout: false });
  const waitRef = useRef(DEFAULT_SECONDS * 1000);
  const pressRef = useRef<{ x: number; y: number } | null>(null);
  const draggedRef = useRef(false);

  const go = useCallback((next: Phase) => {
    phaseRef.current = next;
    setPhase(next);
  }, []);

  const take = useCallback((next: PendingCapture) => {
    captureRef.current = next;
    waitRef.current = settingsRef.current.wait;
    setCapture(next);
    if (next.saved_id) {
      setSavedId(next.saved_id);
      go("saved");
    }
  }, [go]);

  const close = useCallback(() => {
    if (phaseRef.current === "closing") return;
    const unsaved = phaseRef.current === "offer" || phaseRef.current === "failed";
    go("closing");
    invoke("dismiss_capture", {
      imagePath: unsaved ? captureRef.current?.image_path ?? null : null,
      pendingId: captureRef.current?.pending_id ?? null,
    }).catch((e) => console.error("Failed to close the bubble:", e));
  }, [go]);

  const save = useCallback(async () => {
    const current = captureRef.current;
    if (!current || (phaseRef.current !== "offer" && phaseRef.current !== "failed")) return;
    go("saving");
    try {
      const saved = await invoke<{ id: string }>("confirm_capture", {
        contentType: current.content_type,
        preview: current.preview,
        sourceApp: current.source_app,
        rawText: current.raw_text,
        imagePath: current.image_path,
        userNote: null,
        pendingId: current.pending_id ?? null,
      });
      setSavedId(saved.id);
      go("saved");
    } catch (e) {
      // It was saved before and just moved to the top: also fine, but there is nothing to undo.
      if (errorText(e) === "Moved to top") {
        go("saved");
      } else {
        setError(errorText(e));
        go("failed");
      }
    }
  }, [go]);

  const undo = useCallback(async () => {
    try {
      await invoke("undo_capture", { contentId: savedId });
      go("undone");
    } catch (e) {
      console.error("Undo failed:", e);
    }
  }, [go, savedId]);

  const writeNote = useCallback(() => {
    go("note");
    invoke("focus_round_bubble").catch(() => {});
  }, [go]);

  const saveNote = useCallback(async () => {
    if (!note.trim()) {
      close();
      return;
    }
    try {
      await invoke("set_capture_note", { contentId: savedId, note });
      go("noted");
    } catch (e) {
      console.error("Saving the note failed:", e);
    }
  }, [close, go, note, savedId]);

  useEffect(() => {
    document.body.style.overflow = "hidden";
    // Deferred so that a double mount in development does not take the capture twice.
    const timer = setTimeout(async () => {
      try {
        const settings = await invoke<Record<string, string>>("get_settings");
        const seconds = parseInt(settings.countdown_seconds ?? "", 10);
        settingsRef.current = {
          wait: (seconds >= 1 && seconds <= 30 ? seconds : DEFAULT_SECONDS) * 1000,
          saveOnTimeout: settings.default_action === "save",
        };
      } catch {
        // The defaults are fine.
      }
      const pending = await invoke<PendingCapture | null>("get_pending_capture").catch(() => null);
      if (pending) take(pending);
      else close();
    }, 0);
    return () => clearTimeout(timer);
  }, [close, take]);

  const loaded = capture !== null;
  useEffect(() => {
    if (loaded) invoke("round_bubble_ready").catch(() => {});
  }, [loaded]);

  useEffect(() => {
    const subscriptions = [
      listen<boolean>("bubble:hover", (event) => setHover(event.payload)),
      listen<Side>("bubble:side", (event) => setSide(event.payload)),
      listen<PendingCapture>("capture:pending", (event) => {
        // Busy with the previous one: this copy gets a bubble of its own afterwards.
        if (phaseRef.current !== "offer" || !captureRef.current) return;
        const previous = captureRef.current.image_path;
        if (previous && previous !== event.payload.image_path) {
          invoke("cleanup_pending_capture", { imagePath: previous }).catch(() => {});
        }
        take(event.payload);
      }),
    ];
    return () => subscriptions.forEach((s) => void s.then((off) => off()));
  }, [take]);

  // Open under a resting mouse, close again when it leaves.
  useEffect(() => {
    if (hover === open) return;
    const timer = setTimeout(() => {
      setOpen(hover);
      if (!hover) waitRef.current = Math.min(waitRef.current, AFTER_LOOK);
    }, hover ? OPEN_DELAY : CLOSE_DELAY);
    return () => clearTimeout(timer);
  }, [hover, open]);

  // Every phase ends by itself, so the bubble never stays around.
  useEffect(() => {
    if (!capture) return;
    let wait: number;
    switch (phase) {
      case "offer":
        if (hover || open) return;
        wait = waitRef.current;
        break;
      case "saved":
        wait = hover ? 5000 : open ? 900 : 1600;
        break;
      case "noted":
      case "undone":
        wait = 1000;
        break;
      case "failed":
        wait = hover ? 30000 : 10000;
        break;
      default:
        return;
    }
    const timer = setTimeout(() => {
      if (phase === "offer" && settingsRef.current.saveOnTimeout) void save();
      else close();
    }, wait);
    return () => clearTimeout(timer);
  }, [capture, phase, hover, open, save, close]);

  useEffect(() => {
    if (phase !== "note") return;
    // The window gets the keyboard a moment after asking for it.
    const timer = setTimeout(() => noteRef.current?.focus(), 80);
    return () => clearTimeout(timer);
  }, [phase]);

  const expanded = phase === "offer" || phase === "saving" || phase === "saved" ? open : phase !== "closing" || open;

  useLayoutEffect(() => {
    if (!loaded || phase === "closing") return;
    const next = expanded ? Math.ceil(rowRef.current?.offsetWidth ?? 48) : 48;
    if (capsuleRef.current) capsuleRef.current.style.width = `${next}px`;
    invoke("set_round_bubble_width", { width: next }).catch(() => {});
  }, [loaded, expanded, phase, side, capture, savedId]);

  if (!capture) return null;

  const isImage = capture.content_type === "image";
  const preview = isImage
    ? `${t("contentType.image")} · ${capture.source_app}`
    : (capture.raw_text ?? capture.preview).trim().replace(/^https?:\/\/(www\.)?/, "");
  const done = phase === "saved" || phase === "note" || phase === "noted";
  const Icon = phase === "failed" ? CircleAlert : done ? Check : Bookmark;

  const icon = (
    <span className="rb-icon">
      <Icon size={18} strokeWidth={done ? 2.5 : 2} aria-hidden />
    </span>
  );

  return (
    <div
      ref={capsuleRef}
      className="round-bubble"
      data-side={side}
      data-native={info.native}
      onPointerDown={(e) => {
        draggedRef.current = false;
        pressRef.current = e.target instanceof HTMLInputElement ? null : { x: e.screenX, y: e.screenY };
      }}
      onPointerMove={(e) => {
        const from = pressRef.current;
        if (!from || !(e.buttons & 1)) return;
        if (Math.hypot(e.screenX - from.x, e.screenY - from.y) < DRAG_THRESHOLD) return;
        pressRef.current = null;
        draggedRef.current = true;
        invoke("drag_round_bubble").catch(() => {});
      }}
      onPointerUp={() => { pressRef.current = null; }}
      onClickCapture={(e) => {
        // Letting go after a drag is not a click.
        if (draggedRef.current) e.stopPropagation();
      }}
    >
      <div className="rb-row" ref={rowRef}>
        {phase === "offer" || phase === "saving" ? (
          <button type="button" className="rb-main" aria-label={`${t("bubble.round.save")} ${preview}`} onClick={() => void save()}>
            {icon}
            {expanded && (
              <span className="rb-details">
                <span className="rb-strong">{t("bubble.round.save")}</span>
                <span className="rb-preview">{preview}</span>
              </span>
            )}
          </button>
        ) : (
          <>
            {icon}
            {expanded && (
              <div className="rb-details" role="status">
                {phase === "saved" && (
                  <>
                    <span className="rb-strong">{t("bubble.round.saved")}</span>
                    {savedId && (
                      <>
                        <button type="button" className="rb-action" onClick={() => void undo()}>{t("bubble.round.undo")}</button>
                        <button type="button" className="rb-action" onClick={writeNote}>{t("bubble.round.note")}</button>
                      </>
                    )}
                  </>
                )}
                {phase === "note" && (
                  <input
                    ref={noteRef}
                    className="rb-note"
                    value={note}
                    placeholder={t("bubble.round.notePlaceholder")}
                    aria-label={t("bubble.round.note")}
                    onChange={(e) => setNote(e.target.value)}
                    onKeyDown={(e) => {
                      if (e.nativeEvent.isComposing || e.keyCode === 229) return;
                      if (e.key === "Enter") void saveNote();
                      if (e.key === "Escape") close();
                    }}
                    onBlur={() => { if (phaseRef.current === "note") void saveNote(); }}
                  />
                )}
                {phase === "noted" && <span className="rb-strong">{t("bubble.round.noted")}</span>}
                {phase === "undone" && <span className="rb-strong">{t("bubble.round.undone")}</span>}
                {phase === "failed" && (
                  <>
                    <span className="rb-strong" title={error}>{t("bubble.round.failed")}</span>
                    <button type="button" className="rb-action" onClick={() => void save()}>{t("bubble.retry")}</button>
                    <button
                      type="button"
                      className="rb-action"
                      onClick={() => { invoke("write_clipboard_text", { text: `OpenWiki: ${error}` }).catch(() => {}); }}
                    >
                      {t("bubble.copyError")}
                    </button>
                  </>
                )}
              </div>
            )}
          </>
        )}
      </div>
    </div>
  );
}
