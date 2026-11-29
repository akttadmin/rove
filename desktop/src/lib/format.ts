// RAM is shown in decimal MB, like Rove's terminal and activity monitors.
export function mb(bytes: number, digits = 1): string {
  if (!bytes) return "0";
  const v = bytes / 1e6;
  return v >= 100 ? v.toFixed(0) : v.toFixed(digits);
}

export function bytes(b: number): string {
  if (b >= 1e9) return `${(b / 1e9).toFixed(2)} GB`;
  return `${mb(b)} MB`;
}

export function compact(n: number | null | undefined): string {
  if (n == null) return "—";
  if (n >= 1e9) return `${(n / 1e9).toFixed(n >= 1e10 ? 0 : 1)}B`;
  if (n >= 1e6) return `${(n / 1e6).toFixed(n >= 1e7 ? 0 : 1)}M`;
  if (n >= 1e3) return `${(n / 1e3).toFixed(n >= 1e4 ? 0 : 1)}K`;
  return String(Math.round(n));
}

export function duration(ms: number): string {
  const s = Math.max(0, Math.floor(ms / 1000));
  const h = Math.floor(s / 3600);
  const m = Math.floor((s % 3600) / 60);
  const sec = s % 60;
  if (h) return `${h}h ${String(m).padStart(2, "0")}m`;
  if (m) return `${m}m ${String(sec).padStart(2, "0")}s`;
  return `${sec}s`;
}

export function ago(ts: number): string {
  if (!ts) return "never";
  const s = Math.floor((Date.now() - ts) / 1000);
  if (s < 45) return "just now";
  if (s < 3600) return `${Math.round(s / 60)}m ago`;
  if (s < 86400) return `${Math.round(s / 3600)}h ago`;
  return `${Math.round(s / 86400)}d ago`;
}

export function clock(ts: number): string {
  const d = new Date(ts);
  return `${String(d.getHours()).padStart(2, "0")}:${String(d.getMinutes()).padStart(2, "0")}:${String(d.getSeconds()).padStart(2, "0")}`;
}

export function shortJob(job: string | null | undefined): string {
  return job ? job.slice(0, 8) : "—";
}

// Stable per-client colours for console tags and chart lines.
const TAG_COLORS = ["#bca0ff", "#85d5cb", "#e8c391", "#f394a8", "#a3d7b0", "#9ec5ff", "#d7b4f3", "#f0a77c"];
export function tagColor(id: number): string {
  return TAG_COLORS[(id - 1) % TAG_COLORS.length];
}

export const ACCOUNT_COLORS = ["", "#bca0ff", "#85d5cb", "#a3d7b0", "#e8c391", "#f394a8", "#9ec5ff"];

export function initials(name: string): string {
  const clean = name.replace(/[^A-Za-z0-9 _]/g, "").trim();
  if (!clean) return "?";
  const parts = clean.split(/[ _]+/).filter(Boolean);
  return (parts.length > 1 ? parts[0][0] + parts[1][0] : clean.slice(0, 2)).toUpperCase();
}

// A pleasant, deterministic avatar tint for accounts without an image yet.
export function tint(seed: string | number): string {
  let h = 0;
  const s = String(seed);
  for (let i = 0; i < s.length; i++) h = (h * 31 + s.charCodeAt(i)) >>> 0;
  return `hsl(${255 + (h % 70) - 35} 60% 76%)`;
}
