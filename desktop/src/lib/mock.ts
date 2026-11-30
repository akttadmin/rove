// Design-preview backend for running the UI in a plain browser (never used
// inside the app). It simulates clients, logs and Roblox data so layouts can
// be reviewed and screenshotted without accounts or a network.
import type { Account, GameCard, GameDetails, Instance, LogLine, ScriptMeta } from "./types";

type Listener = (payload: unknown) => void;
const listeners = new Map<string, Set<Listener>>();
const emit = (event: string, payload: unknown) => listeners.get(event)?.forEach((cb) => cb(payload));
const params = new URLSearchParams(location.search);
const empty = params.get("state") === "empty";

const GAMES: GameCard[] = [
  { place_id: 189707, universe_id: 65241, name: "Natural Disaster Survival", creator: "Stickmasterluke", verified: true, players: 9721, approval: 91.2, icon: null },
  { place_id: 192800, universe_id: 47545, name: "Work at a Pizza Place", creator: "Dued1", verified: true, players: 11034, approval: 93.4, icon: null },
  { place_id: 6516141723, universe_id: 2440500124, name: "DOORS", creator: "LSPLASH", verified: true, players: 38211, approval: 94.1, icon: null },
  { place_id: 286090429, universe_id: 111958650, name: "Arsenal", creator: "ROLVe Community", verified: true, players: 14802, approval: 89.6, icon: null },
  { place_id: 2753915549, universe_id: 994732206, name: "Blox Fruits", creator: "Gamer Robot Inc", verified: true, players: 402113, approval: 92.8, icon: null },
  { place_id: 4924922222, universe_id: 1686885941, name: "Brookhaven RP", creator: "Wolfpaq Games", verified: true, players: 512990, approval: 88.3, icon: null },
  { place_id: 920587237, universe_id: 383310974, name: "Adopt Me!", creator: "Uplift Games", verified: true, players: 151240, approval: 90.5, icon: null },
  { place_id: 142823291, universe_id: 66654135, name: "Murder Mystery 2", creator: "Nikilis", verified: true, players: 98110, approval: 87.9, icon: null },
];

let accounts: Account[] = [
  ["Orbit", "orbitfox", "main", "#bca0ff", true, 1284],
  ["Lumen", "lumen_alt01", "alts", "", false, 0],
  ["Quill", "quillstack", "alts", "#85d5cb", false, 45],
  ["Nova Byte", "novabyte_dev", "testing", "#e8c391", false, 0],
  ["Ash", "ashgrove22", "alts", "", false, 12],
  ["Kite", "kite_runner07", "", "", false, null],
].slice(0, empty ? 0 : 6).map(([display, name, group, color, fav, robux], i) => ({
  id: `acc${i + 1}`, user_id: 1_000_000 + i * 7919, name: name as string, display_name: display as string, alias: "", note: "",
  group: group as string, color: color as string, favorite: fav as boolean, order: i, added_at: Date.now() - (i + 2) * 86400e3,
  checked_at: Date.now() - (i + 1) * 3600e3, status: i === 5 ? "expired" : "valid", robux: robux as number | null,
  proxy: i === 1 || i === 2 ? `203.0.113.${10 + i}:1080` : "", proxy_auth: i === 1,
}));

let scripts: ScriptMeta[] = [
  { id: "s1", name: "hello world", autoexec: false, created: Date.now(), updated: Date.now() },
  { id: "s2", name: "esp boxes", autoexec: true, created: Date.now(), updated: Date.now() },
  { id: "s3", name: "server info", autoexec: false, created: Date.now(), updated: Date.now() },
];
const sources: Record<string, string> = {
  s1: `-- Welcome to Rove.\n-- Pick clients on the right, then press ⌘↵ to run this in every one of them.\n\nlocal Players = game:GetService("Players")\nlocal me = Players.LocalPlayer\n\nprint(("hello from %s in %s"):format(me.Name, tostring(game.PlaceId)))\n\nlocal parts = 0\nfor _, item in workspace:GetDescendants() do\n    if item:IsA("BasePart") then\n        parts += 1\n    end\nend\n\nreturn parts, "parts in workspace"\n`,
  s2: `local Players = game:GetService("Players")\nlocal RunService = game:GetService("RunService")\n\nfor _, player in Players:GetPlayers() do\n    print(player.DisplayName, player.UserId)\nend\n`,
  s3: `print(game.JobId, #game:GetService("Players"):GetPlayers(), "players")\nreturn workspace:GetServerTimeNow()\n`,
};

let nextId = 1;
let seq = 1;
const instances: (Instance & { _t0: number; _target: number })[] = [];
const logs: LogLine[] = [];
function log(instance: number, level: string, text: string) {
  const line = { seq: seq++, instance, ts: Date.now(), level, text };
  logs.push(line);
  pendingLogs.push(line);
}
let pendingLogs: LogLine[] = [];

function makeInstance(label: string, accountId: string | null, game: GameCard | null, sandbox = false, age = 0): Instance & { _t0: number; _target: number } {
  const id = nextId++;
  const acc = accounts.find((a) => a.id === accountId);
  return {
    id, account_id: accountId, label, sandbox, user_name: acc?.name ?? null, display_name: acc?.display_name ?? null,
    user_id: acc?.user_id ?? null, place_id: game?.place_id ?? null, job_id: null, private: false,
    game_name: sandbox ? "Local sandbox" : game?.name ?? null, phase: "", status: "starting", luau_ready: false,
    rss: 0, peak: 0, cpu: 0, rtt_ms: null, active_jobs: 0, started_at: Date.now() - age, connected_at: null,
    ended_at: null, end_reason: null, failed: false, rejoin_at: null, proxy: acc?.proxy || null, generation: 1, pending: 0, ram: [],
    _t0: Date.now() - age, _target: 26e6 + Math.random() * 30e6,
  };
}

if (!empty) {
  const seeds: [string, string, GameCard][] = [
    ["Orbit", "acc1", GAMES[0]], ["Lumen", "acc2", GAMES[0]], ["Quill", "acc3", GAMES[2]],
  ];
  for (const [label, acc, game] of seeds) {
    const inst = makeInstance(label, acc, game, false, 60_000 + Math.random() * 900_000);
    instances.push(inst);
    for (let i = 0; i < 90; i++) inst.ram.push(inst._target * (0.8 + 0.2 * Math.min(1, i / 30)) + Math.sin(i / 5) * 1.2e6);
  }
  const sb = makeInstance("sandbox", null, null, true, 40_000);
  instances.push(sb);
  log(1, "notice", "Joined Natural Disaster Survival as Orbit · server 3f2a9c1e");
  log(1, "input", 'print(("hello from %s in %s"):format(me.Name, … (14 lines)');
  log(1, "print", "hello from orbitfox in 189707");
  log(1, "result", '412, "parts in workspace"');
  log(2, "notice", "Joined Natural Disaster Survival as Lumen · server 3f2a9c1e");
  log(3, "notice", "Joined DOORS as Quill · server 8b91de04");
  log(3, "warn", "Infinite yield possible on 'Workspace.CurrentRooms:WaitForChild(\"0\")'");
  log(4, "notice", "Local sandbox ready. Official Luau VM; fixture world; no Roblox connection.");
}

function step() {
  const now = Date.now();
  for (const inst of instances) {
    if (inst.ended_at) continue;
    const t = now - inst._t0;
    if (params.get("fail") === "join" && !inst.sandbox && t > 1600) {
      inst.ended_at = now; inst.failed = true; inst.status = "ended"; inst.luau_ready = false;
      inst.end_reason = "That server is full";
      log(inst.id, "error", inst.end_reason);
      continue;
    }
    const phase = inst.sandbox ? "sandbox" : t < 700 ? "authenticating" : t < 1700 ? "allocating" : t < 2700 ? "connecting" : "connected";
    if (phase !== inst.phase) {
      inst.phase = phase;
      if (phase === "connected" && !inst.connected_at) {
        inst.connected_at = now;
        inst.job_id = [...crypto.getRandomValues(new Uint8Array(16))].map((b) => b.toString(16).padStart(2, "0")).join("").replace(/(.{8})(.{4})(.{4})(.{4})(.{12})/, "$1-$2-$3-$4-$5");
      }
    }
    inst.luau_ready = inst.sandbox || t > 3400;
    inst.status = inst.sandbox ? "sandbox" : !inst.luau_ready ? ({ authenticating: "signing in", allocating: "joining", connecting: "connecting", connected: "loading" } as Record<string, string>)[phase] ?? "starting" : "in game";
    const base = Math.min(inst._target, 14e6 + t * 9000);
    inst.rss = Math.max(1, base + Math.sin(now / 2300 + inst.id) * 1.4e6 + (Math.random() - 0.5) * 6e5);
    inst.peak = Math.max(inst.peak, inst.rss);
    inst.cpu = inst.luau_ready ? 2 + Math.random() * 6 : 12 + Math.random() * 20;
    inst.rtt_ms = inst.sandbox || phase !== "connected" ? null : 38 + Math.random() * 18;
    inst.ram.push(inst.rss);
    if (inst.ram.length > 90) inst.ram.shift();
  }
  emit("rove://instances", instances.map(strip));
  if (pendingLogs.length) {
    emit("rove://logs", pendingLogs);
    pendingLogs = [];
  }
}
setInterval(step, 1000);
setTimeout(step, 50);

function strip(i: Instance & { _t0?: number; _target?: number }): Instance {
  const { _t0, _target, ...rest } = i;
  void _t0; void _target;
  return { ...rest, ram: [...rest.ram] };
}

/** The host:port the real backend would show for a pasted proxy line. */
function mockProxy(raw: string | null | undefined): string {
  const text = (raw ?? "").trim().replace(/^socks5h?:\/\//i, "");
  if (!text) return "";
  const host = text.includes("@") ? text.slice(text.lastIndexOf("@") + 1) : text.split(":").slice(0, 2).join(":");
  return host.replace(/\/$/, "");
}

function details(placeId: number): GameDetails {
  const g = GAMES.find((x) => x.place_id === placeId) ?? { ...GAMES[0], place_id: placeId, name: `Place ${placeId}` };
  return {
    place_id: g.place_id, universe_id: g.universe_id ?? 1, name: g.name,
    description: "Survive a series of natural disasters on a small island. Earthquakes, floods, tornadoes and more. The last ones standing win.",
    creator: g.creator, verified: g.verified, playing: g.players ?? 0, visits: 2_812_000_000, max_players: 30,
    favorites: 3_120_000, approval: g.approval, genre: "Survival", updated: new Date().toISOString(), icon: null, thumbnail: null,
  };
}

export function mockListen(event: string, cb: Listener): () => void {
  if (!listeners.has(event)) listeners.set(event, new Set());
  listeners.get(event)!.add(cb);
  return () => listeners.get(event)?.delete(cb);
}

export async function mockCall(cmd: string, a: Record<string, any>): Promise<unknown> {
  await new Promise((r) => setTimeout(r, 120));
  switch (cmd) {
    case "app_info":
      return { version: "0.1.0", worker: "~/Applications/Rove.app/Contents/MacOS/rove-session-worker", worker_found: true, data_dir: "~/Library/Application Support/wtf.rove.desktop", vault_error: null, platform: "macos", arch: "aarch64" };
    case "settings_get":
    case "settings_set":
      return mockSettings(a.patch);
    case "accounts_list":
      return accounts;
    case "accounts_info":
      return { avatars: {}, presence: Object.fromEntries(accounts.slice(0, 3).map((x, i) => [x.user_id, { user_id: x.user_id, kind: 2, location: i === 2 ? "DOORS" : "Natural Disaster Survival", place_id: null, job_id: null }])) };
    case "accounts_check":
      return accounts.map((x) => ({ ...x, checked_at: Date.now() }));
    case "accounts_add": {
      await new Promise((r) => setTimeout(r, 900));
      return (a.cookies as string[]).map((raw, i) => {
        const text = raw.trim();
        if (text.length < 100 || /\s/.test(text)) return { index: i, ok: false, error: "That doesn't look like a .ROBLOSECURITY cookie" };
        if (/EXPIRED/.test(text)) return { index: i, ok: false, error: "Roblox says this sign-in has expired" };
        const n = accounts.length + 1;
        const acc: Account = { id: `acc${Date.now()}${i}`, user_id: 2_000_000 + n, name: `wizard_apprentice${n}`, display_name: `Apprentice ${n}`, alias: "", note: "", group: a.group ?? "", color: "", favorite: false, order: n, added_at: Date.now(), checked_at: Date.now(), status: "valid", robux: 0, proxy: mockProxy(a.proxy as string | null), proxy_auth: /@/.test(String(a.proxy ?? "")) };
        accounts = [...accounts, acc];
        return { index: i, ok: true, name: acc.name, display_name: acc.display_name, user_id: acc.user_id, updated: false };
      });
    }
    case "accounts_update":
      accounts = accounts.map((x) => ((a.ids as string[]).includes(x.id) ? { ...x, ...a.patch } : x));
      return accounts;
    case "accounts_set_proxy": {
      const lines = (a.proxies as string[]).map((l) => l.trim()).filter(Boolean);
      const ids = a.ids as string[];
      accounts = accounts.map((x) => {
        const i = ids.indexOf(x.id);
        if (i < 0) return x;
        const line = lines.length ? lines[i % lines.length] : "";
        return { ...x, proxy: mockProxy(line), proxy_auth: /@|:.*:.*:/.test(line) };
      });
      return accounts;
    }
    case "proxy_check": {
      await new Promise((r) => setTimeout(r, 700));
      const proxy = a.proxy ? mockProxy(a.proxy as string) : accounts.find((x) => x.id === a.id)?.proxy ?? "";
      const udp = !proxy.startsWith("203.0.113.12");
      return { ok: true, proxy, ms: 140 + Math.round(Math.random() * 90), udp, error: udp ? null : "This proxy doesn't relay UDP, so it can sign in but can't carry a game session" };
    }
    case "accounts_remove":
      accounts = accounts.filter((x) => !(a.ids as string[]).includes(x.id));
      return accounts;
    case "accounts_reorder":
      accounts = (a.ids as string[]).map((id, i) => ({ ...accounts.find((x) => x.id === id)!, order: i }));
      return accounts;
    case "games_search":
      return GAMES.filter((g) => g.name.toLowerCase().includes(String(a.query).toLowerCase()) || String(a.query).length < 3);
    case "game_details":
      return details(a.placeId);
    case "games_saved":
      return { favorites: GAMES.slice(1, 3).map(ref), recents: [GAMES[0], GAMES[2], GAMES[3], GAMES[4]].map(ref) };
    case "game_favorite":
      return true;
    case "servers_list":
      return {
        servers: Array.from({ length: 18 }, (_, i) => ({
          id: crypto.randomUUID(), playing: Math.max(1, 30 - i * 2 + Math.floor(Math.random() * 3)), max_players: 30,
          fps: 59 + Math.random(), ping: 40 + Math.random() * 120,
        })),
        next: null,
      };
    case "user_lookup":
      return { user_id: 42, name: a.name, display_name: a.name, avatar: null };
    case "launch": {
      const req = a.request;
      const game = GAMES.find((g) => g.place_id === req.target.place_id) ?? GAMES[0];
      const id = Math.random().toString(16).slice(2, 10);
      const list: (string | null)[] = req.sandbox ? Array(req.sandbox).fill(null) : req.accounts;
      let launched = 0;
      list.forEach((acc: string | null, i: number) =>
        setTimeout(() => {
          const account = accounts.find((x) => x.id === acc);
          const inst = makeInstance(account?.display_name ?? "sandbox", acc, req.sandbox ? null : game, !!req.sandbox);
          instances.push(inst);
          log(inst.id, "notice", req.sandbox ? "Starting a local sandbox (official Luau VM, fixture world, no Roblox connection)" : `Starting a client for ${game.name}`);
          launched++;
          emit("rove://batch", { id, total: list.length, launched, failed: 0, done: launched === list.length, cancelled: false, current: account?.display_name ?? "sandbox", note: "" });
        }, i * 900),
      );
      return id;
    }
    case "batch_cancel":
      return null;
    case "instances_list":
      return instances.map(strip);
    case "instances_stop":
    case "instances_stop_all": {
      const ids: number[] = cmd === "instances_stop_all" ? instances.map((i) => i.id) : a.ids;
      for (const inst of instances.filter((i) => ids.includes(i.id) && !i.ended_at)) {
        inst.ended_at = Date.now(); inst.status = "ended"; inst.luau_ready = false; inst.end_reason = "Left the game";
        log(inst.id, "notice", "Left the game");
      }
      return null;
    }
    case "instances_clear":
      for (const id of a.ids as number[]) {
        const index = instances.findIndex((i) => i.id === id && i.ended_at);
        if (index >= 0) instances.splice(index, 1);
      }
      return null;
    case "instance_history": {
      const inst = instances.find((i) => i.id === a.id);
      return (inst?.ram ?? []).map((v, i) => [Date.now() - (inst!.ram.length - i) * 1000, v]);
    }
    case "logs_get":
      return logs.slice(-1500);
    case "execute": {
      const src: string = a.source;
      return (a.ids as number[]).map((id) => {
        const inst = instances.find((i) => i.id === id);
        if (!inst || inst.ended_at) return { id, state: "ended" };
        log(id, "input", src.split("\n").find((l) => l.trim()) ?? "");
        setTimeout(() => {
          const prints = [...src.matchAll(/print\(([^\n]*)\)/g)].slice(0, 3);
          for (const p of prints) log(id, "print", p[1].replace(/["']/g, "").slice(0, 80) || "(empty)");
          if (/error\(/.test(src)) log(id, "error", `persistent-source:1: ${src.match(/error\(["'](.*?)["']/)?.[1] ?? "error"}`);
          if (/return /.test(src)) log(id, "result", String(Math.floor(200 + Math.random() * 400)));
        }, 300 + Math.random() * 400);
        return { id, state: "sent" };
      });
    }
    case "scripts_list":
      return scripts;
    case "script_read":
      return sources[a.id] ?? "";
    case "script_create": {
      const meta = { id: `s${Date.now()}`, name: a.name, autoexec: false, created: Date.now(), updated: Date.now() };
      scripts = [...scripts, meta];
      sources[meta.id] = a.source ?? "";
      return meta;
    }
    case "script_save":
      sources[a.id] = a.source;
      return null;
    case "script_rename":
      scripts = scripts.map((s) => (s.id === a.id ? { ...s, name: a.name } : s));
      return null;
    case "script_autoexec":
      scripts = scripts.map((s) => (s.id === a.id ? { ...s, autoexec: a.on } : s));
      return null;
    case "script_delete":
      scripts = scripts.filter((s) => s.id !== a.id);
      return null;
    default:
      return null;
  }
}

function ref(g: GameCard) {
  return { place_id: g.place_id, universe_id: g.universe_id, name: g.name, creator: g.creator, icon: g.icon, last_played: Date.now() - 3600e3 };
}

let settings: any = {
  launch: { lightweight: false, physics: true, lua_memory_mib: 64, minutes: 60, stagger_seconds: 6, auto_rejoin: true, endless: true, server_mode: "same" },
  execution: { autoexec: true, clear_on_run: false },
  appearance: { accent: params.get("accent") ?? "lavender", cursor: true, grain: true, reduced_motion: false, sounds: true },
  onboarding: { completed: params.get("tour") !== "on", skipped: false },
};
function mockSettings(patch?: any) {
  if (patch) {
    for (const k of Object.keys(patch)) settings[k] = { ...settings[k], ...patch[k] };
  }
  return JSON.parse(JSON.stringify(settings));
}
