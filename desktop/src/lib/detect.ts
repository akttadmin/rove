// What did the user type into Play? Mirrors RoALT's smart box: place IDs,
// game links, roblox:// links, server (job) IDs, private share links,
// @usernames, or free text to search.
export type Detected =
  | { kind: "empty" }
  | { kind: "place"; placeId: number; jobId?: string; label: string }
  | { kind: "private"; link: string; label: string }
  | { kind: "job"; jobId: string; label: string }
  | { kind: "user"; name: string; label: string }
  | { kind: "search"; query: string; label: string };

const UUID = /^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$/i;
const MAX_ID = 9_007_199_254_740_991;

function placeFrom(text: string): number | null {
  const n = Number(text);
  return Number.isSafeInteger(n) && n > 0 && n <= MAX_ID ? n : null;
}

export function detect(raw: string): Detected {
  const text = raw.trim();
  if (!text) return { kind: "empty" };
  if (/^\d{1,16}$/.test(text)) {
    const id = placeFrom(text);
    if (id) return { kind: "place", placeId: id, label: "place ID" };
  }
  if (UUID.test(text)) return { kind: "job", jobId: text.toLowerCase(), label: "server ID" };
  if (/^@[A-Za-z0-9_]{3,20}$/.test(text)) return { kind: "user", name: text.slice(1), label: "follow user" };
  if (text.startsWith("roblox://")) {
    const params = new URLSearchParams(text.replace(/^roblox:\/\/[^?]*\??/, ""));
    const id = placeFrom(params.get("placeId") ?? params.get("placeid") ?? "");
    if (id) {
      const job = params.get("gameInstanceId") ?? params.get("gameinstanceid") ?? undefined;
      return { kind: "place", placeId: id, jobId: job && UUID.test(job) ? job.toLowerCase() : undefined, label: "roblox link" };
    }
  }
  let url: URL | null = null;
  try {
    url = new URL(/^https?:\/\//i.test(text) ? text : `https://${text}`);
  } catch {
    url = null;
  }
  if (url && /(^|\.)roblox\.com$/i.test(url.hostname) && url.hostname.split(".").length <= 3) {
    if (url.pathname.startsWith("/share") && url.searchParams.get("code")) {
      return { kind: "private", link: url.toString(), label: "share link" };
    }
    if (url.searchParams.get("privateServerLinkCode")) {
      return { kind: "private", link: url.toString(), label: "private server" };
    }
    const game = url.pathname.match(/^\/games\/(\d+)/);
    const start = url.pathname.startsWith("/games/start") ? url.searchParams.get("placeId") : null;
    const id = placeFrom(game?.[1] ?? start ?? "");
    if (id) {
      const job = url.searchParams.get("gameInstanceId") ?? undefined;
      return { kind: "place", placeId: id, jobId: job && UUID.test(job) ? job.toLowerCase() : undefined, label: "game link" };
    }
  }
  return { kind: "search", query: text, label: "search" };
}
