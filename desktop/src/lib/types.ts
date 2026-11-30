export type Page = "home" | "accounts" | "play" | "servers" | "execute" | "monitor" | "settings";

export interface AppInfo {
  version: string;
  worker: string;
  worker_found: boolean;
  data_dir: string;
  vault_error: string | null;
  platform: string;
  arch: string;
}

export interface Account {
  id: string;
  user_id: number;
  name: string;
  display_name: string;
  alias: string;
  note: string;
  group: string;
  color: string;
  favorite: boolean;
  order: number;
  added_at: number;
  checked_at: number;
  status: "valid" | "expired" | "unchecked" | string;
  robux: number | null;
  /** host:port of the account's SOCKS5 proxy (never the password), or "". */
  proxy: string;
  proxy_auth: boolean;
}

export interface Presence {
  user_id: number;
  kind: number;
  location: string;
  place_id: number | null;
  job_id: string | null;
}

export interface Instance {
  id: number;
  account_id: string | null;
  label: string;
  sandbox: boolean;
  user_name: string | null;
  display_name: string | null;
  user_id: number | null;
  place_id: number | null;
  job_id: string | null;
  private: boolean;
  game_name: string | null;
  phase: string;
  status: string;
  luau_ready: boolean;
  rss: number;
  peak: number;
  cpu: number;
  rtt_ms: number | null;
  active_jobs: number;
  started_at: number;
  connected_at: number | null;
  ended_at: number | null;
  end_reason: string | null;
  failed: boolean;
  rejoin_at: number | null;
  /** host:port of the SOCKS5 proxy this client uses, if any. */
  proxy: string | null;
  generation: number;
  pending: number;
  ram: number[];
}

export interface LogLine {
  seq: number;
  instance: number;
  ts: number;
  level: "print" | "warn" | "error" | "result" | "input" | "notice" | "debug" | "job" | string;
  text: string;
}

export interface GameCard {
  place_id: number;
  universe_id: number | null;
  name: string;
  creator: string;
  verified: boolean;
  players: number | null;
  approval: number | null;
  icon: string | null;
}

export interface GameDetails {
  place_id: number;
  universe_id: number;
  name: string;
  description: string;
  creator: string;
  verified: boolean;
  playing: number;
  visits: number;
  max_players: number;
  favorites: number;
  approval: number | null;
  genre: string;
  updated: string;
  icon: string | null;
  thumbnail: string | null;
}

export interface GameRef {
  place_id: number;
  universe_id: number | null;
  name: string;
  creator: string;
  icon: string | null;
  last_played: number;
}

export interface Server {
  id: string;
  playing: number;
  max_players: number;
  fps: number | null;
  ping: number | null;
}

export interface ScriptMeta {
  id: string;
  name: string;
  autoexec: boolean;
  created: number;
  updated: number;
}

export interface Batch {
  id: string;
  total: number;
  launched: number;
  failed: number;
  done: boolean;
  cancelled: boolean;
  current: string;
  note: string;
}

export interface Settings {
  launch: {
    lightweight: boolean;
    physics: boolean;
    lua_memory_mib: number;
    minutes: number;
    stagger_seconds: number;
    auto_rejoin: boolean;
    endless: boolean;
    server_mode: ServerMode;
  };
  execution: { autoexec: boolean; clear_on_run: boolean };
  appearance: { accent: Accent; cursor: boolean; grain: boolean; reduced_motion: boolean; sounds: boolean };
  onboarding: { completed: boolean; skipped: boolean };
}

export type ServerMode = "any" | "same" | "spread" | "job";
export type Accent = "lavender" | "teal" | "rose" | "amber" | "ice";

export interface LaunchRequest {
  accounts: string[];
  sandbox: number;
  target: {
    place_id?: number | null;
    universe_id?: number | null;
    job_id?: string | null;
    private_link?: string | null;
    game_name?: string | null;
    creator?: string | null;
    icon?: string | null;
  };
  server_mode: ServerMode;
  options: { lightweight: boolean; physics: boolean; lua_memory_mib: number; minutes: number; auto_rejoin: boolean; endless?: boolean };
  stagger_seconds: number;
}
