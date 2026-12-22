import type { CapturedContent } from "../../types/content";

const FAILED_FETCH = "[读取失败]";
const SNIPPET_LEAD = 24;
const SNIPPET_LENGTH = 160;

/** One line without Markdown marks, for a list row. */
function plainLine(text: string): string {
  return text.replace(/!?\[([^\]]*)\]\([^)]*\)/g, "$1").replace(/[#*`>]+/g, "").replace(/\s+/g, " ").trim();
}

function parseTags(tags: unknown): string[] {
  if (Array.isArray(tags)) return tags.map(String);
  if (typeof tags !== "string" || !tags) return [];
  try {
    const parsed: unknown = JSON.parse(tags);
    return Array.isArray(parsed) ? parsed.map(String) : [];
  } catch {
    return tags.split(",").map((tag) => tag.trim()).filter(Boolean);
  }
}

/** What a result row says: its first line, and the place where the words were found. */
export function describeResult(item: CapturedContent, query: string): { title: string; detail: string } {
  const text = item.raw_text?.startsWith(FAILED_FETCH) ? "" : item.raw_text ?? "";
  const summary = plainLine(item.summary ?? "");
  const firstLine = text.split("\n").map(plainLine).find(Boolean) ?? "";
  const title = (firstLine || item.source_url || summary).slice(0, 120);
  const words = query.toLowerCase();
  if (!words || title.toLowerCase().includes(words)) return { title, detail: summary === title ? "" : summary };

  const tags = parseTags(item.tags);
  const places = [summary, item.user_note ?? "", tags.map((tag) => `#${tag}`).join(" "), plainLine(text), item.source_url ?? ""];
  for (const place of places) {
    const at = place.toLowerCase().indexOf(words);
    if (at < 0) continue;
    const from = Math.max(0, at - SNIPPET_LEAD);
    return { title, detail: (from > 0 ? "…" : "") + place.slice(from, from + SNIPPET_LENGTH) };
  }
  return { title, detail: summary };
}

export function splitMatches(text: string, query: string): { text: string; match: boolean }[] {
  const words = query.toLowerCase();
  if (!words) return [{ text, match: false }];
  const parts: { text: string; match: boolean }[] = [];
  const lower = text.toLowerCase();
  let from = 0;
  for (let at = lower.indexOf(words); at >= 0; at = lower.indexOf(words, from)) {
    if (at > from) parts.push({ text: text.slice(from, at), match: false });
    parts.push({ text: text.slice(at, at + words.length), match: true });
    from = at + words.length;
  }
  if (from < text.length) parts.push({ text: text.slice(from), match: false });
  return parts;
}
