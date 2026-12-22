import { useEffect, useState } from "react";
import { invoke } from "@tauri-apps/api/core";
import BubbleView from "./BubbleView";
import RoundBubble, { type RoundBubbleInfo } from "../features/bubble/RoundBubble";
import FootballBall from "../features/football/FootballBall";
import type { FootballLayout } from "../features/football/types";

type Mode =
  | { style: "loading" }
  | { style: "bar" }
  | { style: "round"; info: RoundBubbleInfo }
  | { style: "football"; layout: FootballLayout };

/** The `/bubble` window: the round bubble, the bar, or the football style's input window. */
export default function BubbleEntry() {
  const [mode, setMode] = useState<Mode>({ style: "loading" });

  useEffect(() => {
    let cancelled = false;
    Promise.all([
      invoke<FootballLayout | null>("get_football_layout"),
      invoke<RoundBubbleInfo | null>("get_round_bubble"),
    ])
      .then(([layout, info]) => {
        if (cancelled) return;
        if (layout) setMode({ style: "football", layout });
        else setMode(info ? { style: "round", info } : { style: "bar" });
      })
      .catch(() => {
        if (!cancelled) setMode({ style: "bar" });
      });
    return () => {
      cancelled = true;
    };
  }, []);

  switch (mode.style) {
    case "loading":
      return null;
    case "football":
      return <FootballBall layout={mode.layout} />;
    case "round":
      return <RoundBubble info={mode.info} />;
    default:
      return <BubbleView />;
  }
}
