// Things the tour must react to that aren't visible in app state alone.
// Nothing secret goes through here: the cookie box reports only counts.
export type TourEvent =
  | { type: "cookie-draft"; lines: number; problem: string | null }
  | { type: "account-checking" }
  | { type: "launched"; sandbox: boolean }
  | { type: "account-results"; results: { ok: boolean; name?: string; error?: string }[] }
  | { type: "search-error"; message: string }
  | { type: "play-state"; game: boolean; accounts: number; ready: boolean }
  | { type: "launch-error"; message: string }
  | { type: "no-targets" }
  | { type: "execute-sent"; queued: number; failed: number }
  | { type: "execute-error"; message: string };

export const tourBus = new EventTarget();

export function tourEmit(event: TourEvent) {
  tourBus.dispatchEvent(new CustomEvent<TourEvent>("tour", { detail: event }));
}

/** What's wrong with a pasted cookie line, or null when it looks right.
 *  Mirrors the vault's own check (vault::clean_cookie). */
export function cookieProblem(raw: string): string | null {
  let text = raw.trim().replace(/^["']+|["']+$/g, "").trim();
  const at = text.indexOf(".ROBLOSECURITY=");
  if (at >= 0) {
    text = text.slice(at + ".ROBLOSECURITY=".length);
    const end = text.indexOf(";");
    if (end >= 0) text = text.slice(0, end);
  }
  text = text.trim();
  if (!text.startsWith("_|WARNING") && text.length < 100) return "not-cookie";
  if (/\s/.test(text)) return "spaces";
  if (text.length < 100) return "short";
  if (text.length > 4096) return "long";
  return null;
}
