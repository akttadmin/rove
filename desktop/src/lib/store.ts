import { create } from "zustand";
import { tourEmit } from "../tour/bus";
import { call, errorText, on } from "./ipc";
import { playSfx, setEffectsEnabled } from "./sound";
import type {
  Account, AppInfo, Batch, GameDetails, GameRef, Instance, LaunchRequest, LogLine, Page, Presence, ScriptMeta, Settings,
} from "./types";

export interface Toast {
  id: number;
  kind: "ok" | "error" | "info";
  title: string;
  body?: string;
}

interface State {
  page: Page;
  info: AppInfo | null;
  settings: Settings | null;
  accounts: Account[];
  avatars: Record<string, string>;
  presence: Record<string, Presence>;
  instances: Instance[];
  logs: LogLine[];
  totals: number[];
  batch: Batch | null;
  saved: { favorites: GameRef[]; recents: GameRef[] };
  game: GameDetails | null;
  scripts: ScriptMeta[];
  targets: number[];
  toasts: Toast[];
  palette: boolean;
  consoleFilter: number | null;
  setConsoleFilter: (id: number | null) => void;
  go: (page: Page) => void;
  toast: (kind: Toast["kind"], title: string, body?: string) => void;
  dismiss: (id: number) => void;
  init: () => Promise<void>;
  saveSettings: (patch: Partial<{ [K in keyof Settings]: Partial<Settings[K]> }>) => Promise<void>;
  refreshAccounts: () => Promise<void>;
  refreshAccountInfo: () => Promise<void>;
  setAccounts: (list: Account[]) => void;
  refreshSaved: () => Promise<void>;
  openGame: (placeId: number) => Promise<GameDetails | null>;
  setGame: (game: GameDetails | null) => void;
  launch: (request: LaunchRequest) => Promise<boolean>;
  stop: (ids: number[]) => Promise<void>;
  stopAll: () => Promise<void>;
  clearEnded: () => Promise<void>;
  setTargets: (ids: number[]) => void;
  toggleTarget: (id: number) => void;
  execute: (source: string, ids?: number[]) => Promise<void>;
  clearLogs: () => void;
  refreshScripts: () => Promise<void>;
  setPalette: (open: boolean) => void;
}

let toastId = 1;
let started = false;
let soundsReady = false;

/** A chime when a client joins, a tone when one fails, a whoosh when one leaves. */
function clientSounds(prev: Instance[], next: Instance[]) {
  for (const inst of next) {
    const before = prev.find((p) => p.id === inst.id);
    if (inst.luau_ready && !inst.ended_at && !before?.luau_ready) playSfx("join");
    else if (before && inst.ended_at && !before.ended_at) playSfx(inst.failed ? "fail" : "leave");
  }
}

export const useStore = create<State>((set, get) => ({
  page: "home",
  info: null,
  settings: null,
  accounts: [],
  avatars: {},
  presence: {},
  instances: [],
  logs: [],
  totals: [],
  batch: null,
  saved: { favorites: [], recents: [] },
  game: null,
  scripts: [],
  targets: [],
  toasts: [],
  palette: false,
  consoleFilter: null,
  setConsoleFilter: (consoleFilter) => set({ consoleFilter }),

  go: (page) => set({ page, palette: false }),

  toast: (kind, title, body) => {
    const id = toastId++;
    set((s) => ({ toasts: [...s.toasts.slice(-3), { id, kind, title, body }] }));
    setTimeout(() => get().dismiss(id), kind === "error" ? 7000 : 4200);
  },
  dismiss: (id) => set((s) => ({ toasts: s.toasts.filter((t) => t.id !== id) })),

  init: async () => {
    if (started) return;
    started = true;
    await on<Instance[]>("rove://instances", (list) => {
      if (soundsReady) clientSounds(get().instances, list);
      const total = list.filter((i) => !i.ended_at).reduce((sum, i) => sum + i.rss, 0);
      set((s) => {
        const alive = new Set(list.filter((i) => !i.ended_at).map((i) => i.id));
        const targets = s.targets.filter((id) => list.some((i) => i.id === id));
        // New clients become execution targets automatically.
        for (const inst of list) if (alive.has(inst.id) && !s.instances.some((o) => o.id === inst.id)) targets.push(inst.id);
        return { instances: list, totals: [...s.totals.slice(-299), total], targets };
      });
    });
    await on<LogLine[]>("rove://logs", (lines) => {
      set((s) => {
        const logs = s.logs.length + lines.length > 4000 ? [...s.logs.slice(-3000), ...lines] : [...s.logs, ...lines];
        return { logs };
      });
    });
    await on<Batch>("rove://batch", (batch) => {
      set({ batch });
      if (batch.done) {
        setTimeout(() => {
          if (get().batch?.id === batch.id) set({ batch: null });
        }, 2600);
        if (batch.failed) get().toast("error", `${batch.failed} of ${batch.total} launches failed`, "Open the client's log for the reason.");
      }
    });
    const [info, settings, instances, logs] = await Promise.all([
      call<AppInfo>("app_info"),
      call<Settings>("settings_get"),
      call<Instance[]>("instances_list"),
      call<LogLine[]>("logs_get", { limit: 1500 }),
    ]);
    set({ info, settings, instances, logs, targets: instances.filter((i) => !i.ended_at).map((i) => i.id) });
    soundsReady = true;
    applyAppearance(settings);
    void get().refreshAccounts();
    void get().refreshSaved();
    void get().refreshScripts();
    if (info.vault_error) get().toast("error", "The account vault is locked", info.vault_error);
  },

  saveSettings: async (patch) => {
    try {
      const settings = await call<Settings>("settings_set", { patch });
      set({ settings });
      applyAppearance(settings);
    } catch (e) {
      get().toast("error", "Settings were not saved", errorText(e));
    }
  },

  refreshAccounts: async () => {
    try {
      const accounts = await call<Account[]>("accounts_list");
      set({ accounts });
      void get().refreshAccountInfo();
    } catch {
      /* the vault error is already shown */
    }
  },
  refreshAccountInfo: async () => {
    try {
      const info = await call<{ avatars: Record<string, string>; presence: Record<string, Presence> }>("accounts_info");
      set((s) => ({ avatars: { ...s.avatars, ...info.avatars }, presence: info.presence }));
    } catch {
      /* offline: keep initials */
    }
  },
  setAccounts: (accounts) => set({ accounts }),

  refreshSaved: async () => {
    try {
      set({ saved: await call("games_saved") });
    } catch {
      /* ignore */
    }
  },
  openGame: async (placeId) => {
    try {
      const game = await call<GameDetails>("game_details", { placeId });
      set({ game });
      return game;
    } catch (e) {
      get().toast("error", "Could not load that game", errorText(e));
      return null;
    }
  },
  setGame: (game) => set({ game }),

  launch: async (request) => {
    try {
      await call<string>("launch", { request });
      void get().refreshSaved();
      return true;
    } catch (e) {
      get().toast("error", "Launch failed", errorText(e));
      tourEmit({ type: "launch-error", message: errorText(e) });
      return false;
    }
  },
  stop: async (ids) => {
    await call("instances_stop", { ids });
  },
  stopAll: async () => {
    await call("instances_stop_all");
    get().toast("info", "Leaving every game", "Clients close within a few seconds.");
  },
  clearEnded: async () => {
    const ids = get().instances.filter((i) => i.ended_at && !i.rejoin_at).map((i) => i.id);
    await call("instances_clear", { ids });
    set((s) => ({ instances: s.instances.filter((i) => !ids.includes(i.id)) }));
  },

  setTargets: (targets) => set({ targets }),
  toggleTarget: (id) => set((s) => ({ targets: s.targets.includes(id) ? s.targets.filter((t) => t !== id) : [...s.targets, id] })),

  execute: async (source, ids) => {
    const targets = (ids ?? get().targets).filter((id) => get().instances.some((i) => i.id === id && !i.ended_at));
    if (!targets.length) {
      get().toast("info", "No clients selected", "Launch a client or tick one in the list.");
      tourEmit({ type: "no-targets" });
      return;
    }
    if (get().settings?.execution.clear_on_run) set({ logs: [] });
    try {
      const results = await call<{ id: number; state: string }[]>("execute", { ids: targets, source });
      const queued = results.filter((r) => r.state === "queued").length;
      const failed = results.filter((r) => !["sent", "queued"].includes(r.state)).length;
      tourEmit({ type: "execute-sent", queued, failed });
      if (results.length > failed) playSfx("cast");
      if (queued) get().toast("info", `Queued for ${queued} loading client${queued > 1 ? "s" : ""}`, "It runs as soon as Luau is ready.");
      if (failed) get().toast("error", `${failed} client${failed > 1 ? "s" : ""} could not run it`);
    } catch (e) {
      get().toast("error", "Nothing was executed", errorText(e));
      tourEmit({ type: "execute-error", message: errorText(e) });
    }
  },
  clearLogs: () => set({ logs: [] }),

  refreshScripts: async () => {
    try {
      set({ scripts: await call("scripts_list") });
    } catch {
      /* ignore */
    }
  },
  setPalette: (palette) => set({ palette }),
}));

export function applyAppearance(settings: Settings) {
  const root = document.documentElement;
  root.dataset.accent = settings.appearance.accent === "lavender" ? "" : settings.appearance.accent;
  root.dataset.motion = settings.appearance.reduced_motion ? "reduced" : "";
  root.dataset.grain = settings.appearance.grain ? "on" : "";
  setEffectsEnabled(settings.appearance.sounds !== false);
}

export function accountLabel(a: Account | undefined | null): string {
  if (!a) return "unknown";
  return a.alias || a.display_name || a.name;
}

export const live = (i: Instance) => !i.ended_at;
