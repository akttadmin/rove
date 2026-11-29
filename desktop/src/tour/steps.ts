// The in-app part of the tour. Each step watches the real app (store state
// and a few events) to notice when you've done it, or done something else.
import { mb } from "../lib/format";
import { accountLabel } from "../lib/store";
import type { Account, AppInfo, Batch, GameDetails, Instance, LogLine, Page } from "../lib/types";
import type { TourEvent } from "./bus";
import { cookieAdvice, explain, type Explained } from "./explain";
import type { VoiceId } from "./lines";
import type { Facts, Track } from "./state";
import type { Pose } from "./Wizard";

export interface Base {
  page: Page;
  maxId: number;
  seq: number;
  accounts: number;
}

export interface PlayState {
  game: boolean;
  accounts: number;
  ready: boolean;
}

export interface Ctx {
  page: Page;
  accounts: Account[];
  instances: Instance[];
  logs: LogLine[];
  game: GameDetails | null;
  palette: boolean;
  batch: Batch | null;
  info: AppInfo | null;
  modal: boolean;
  play: PlayState | null;
  base: Base;
  facts: Facts;
  track: Track;
  local: Record<string, unknown>;
  api: Api;
}

export interface Problem extends Explained {
  actions?: { label: string; run: () => void }[];
}

export interface Api {
  problem: (p: Problem | null) => void;
  fact: (f: Facts) => void;
  local: (patch: Record<string, unknown>) => void;
  advance: () => void;
  goto: (id: string, note?: string, noteVoice?: VoiceId) => void;
  track: (t: Track, step: string) => void;
}

export interface View {
  say: string;
  /** The spoken version of `say` (see lines.ts). */
  voice?: VoiceId;
  pose?: Pose;
  status?: string | null;
  checklist?: [string, boolean][];
  problem?: Problem | null;
}

export type Chapter = 0 | 1 | 2 | 3 | 4;
export const CHAPTERS = ["account", "play", "execute", "monitor", "shortcuts"];

export interface Step {
  id: string;
  chapter: Chapter;
  title: string;
  tracks?: Track[];
  /** A navigation step: done when you reach this page. */
  goal?: Page;
  /** The step happens on this page. */
  page?: Page;
  target?: string | ((c: Ctx) => string | null);
  dim?: boolean;
  /** A read-only step with a Next button. */
  next?: string;
  help?: "cookie";
  snippet?: string;
  view: (c: Ctx) => View;
  done?: (c: Ctx) => boolean;
  tick?: (c: Ctx, api: Api) => void;
  onEvent?: (e: TourEvent, c: Ctx, api: Api) => void;
  /** Shown while the wizard celebrates finishing this step. */
  celebrate?: (c: Ctx) => string;
  celebrateVoice?: (c: Ctx) => VoiceId;
}

export const PAGE_KEYS: Record<Page, string> = {
  home: "1", accounts: "2", play: "3", servers: "4", execute: "5", monitor: "6", settings: "7",
};

/** The client this tour started: the first one launched after `after`. */
export function tourClient(c: Ctx): Instance | undefined {
  const byId = c.instances.find((i) => i.id === c.facts.instanceId);
  if (byId) return byId;
  const after = c.facts.launchBase ?? Number.MAX_SAFE_INTEGER;
  return c.instances
    .filter((i) => i.id > after && i.sandbox === (c.track === "sandbox"))
    .sort((a, b) => a.id - b.id)[0];
}

function liveClients(c: Ctx): Instance[] {
  return c.instances.filter((i) => !i.ended_at);
}

function lastLine(c: Ctx, id: number, levels: string[]): LogLine | undefined {
  for (let n = c.logs.length - 1; n >= 0; n--) {
    const l = c.logs[n];
    if (l.instance === id && levels.includes(l.level)) return l;
  }
  return undefined;
}

const launchStep = (c: Ctx) => (c.track === "sandbox" ? "sb-launch" : "play-launch");

export const STEPS: Step[] = [
  // ---------- account ----------
  {
    id: "acc-tab", chapter: 0, title: "Open Accounts", tracks: ["account"], goal: "accounts",
    target: '[data-tour="nav-accounts"]', dim: true,
    view: () => ({ voice: "acc.tab", say: "First, your Roblox account. Click **accounts** in the top bar, or press [⌘2]." }),
  },
  {
    id: "acc-add", chapter: 0, title: "Add your account", tracks: ["account"], page: "accounts",
    target: '[data-tour="add-account"]', dim: true,
    view: (c) => ({
      voice: "acc.add", say: "Click **add accounts**. A window opens where you paste your sign-in.",
      problem: c.info?.vault_error ? explain(`vault ${c.info.vault_error}`) : null,
    }),
    done: (c) => c.modal,
  },
  {
    id: "acc-paste", chapter: 0, title: "Paste your cookie", tracks: ["account"], page: "accounts",
    target: ".modal", help: "cookie",
    view: (c) => {
      const draft = c.local.draft as { lines: number; problem: string | null } | undefined;
      if (c.local.checking) return { voice: "acc.checking", say: "Checking it with Roblox…", pose: "working" };
      if (draft?.lines && !draft.problem) {
        return { voice: "acc.paste_ok", say: "That looks like a cookie. Press **add account** and I'll check it with Roblox.", pose: "pointing" };
      }
      return { voice: "acc.paste", say: "Paste your **.ROBLOSECURITY** cookie into the box. Not sure where it is? Open **How do I get it?** below." };
    },
    tick: (c, api) => {
      if (c.accounts.length > c.base.accounts) {
        const added = [...c.accounts].sort((a, b) => b.added_at - a.added_at)[0];
        api.fact({ account: accountLabel(added) });
        api.advance();
      } else if (!c.modal && !c.local.checking) {
        api.goto("acc-add", "You closed the window before adding an account. Click **add accounts** to open it again.", "acc.closed");
      }
    },
    onEvent: (e, _c, api) => {
      if (e.type === "account-checking") {
        api.local({ checking: true });
        api.problem(null);
      } else if (e.type === "cookie-draft") {
        api.local({ draft: e, checking: false });
        // An empty box (it clears after adding) keeps Roblox's answer on screen.
        if (e.lines) api.problem(e.problem ? cookieAdvice(e.problem) : null);
      } else if (e.type === "account-results") {
        api.local({ checking: false });
        const ok = e.results.find((r) => r.ok);
        if (ok) {
          api.fact({ account: ok.name });
          api.advance();
        } else if (e.results.length) {
          api.problem(explain(e.results.find((r) => r.error)?.error ?? ""));
        }
      }
    },
    celebrate: (c) => `Signed in as **${c.facts.account ?? "you"}**!`,
    celebrateVoice: () => "yay.signed_in",
  },
  {
    id: "acc-close", chapter: 0, title: "Locked in the vault", tracks: ["account"], page: "accounts",
    target: '[data-tour="add-done"]',
    view: () => ({ voice: "acc.close", say: "Your cookie is encrypted in the vault now, and it only ever goes to roblox.com. Press **done** to close this window." }),
    done: (c) => !c.modal,
  },

  // ---------- play ----------
  {
    id: "play-tab", chapter: 1, title: "Open Play", tracks: ["account", "existing"], goal: "play",
    target: '[data-tour="nav-play"]', dim: true,
    view: (c) => ({
      voice: c.track === "existing" ? "play.tab_existing" : "play.tab",
      say: c.track === "existing"
        ? `You already have **${accountLabel(c.accounts.find((a) => a.status === "valid"))}** signed in, so let's join a game. Open **play**, or press [⌘3].`
        : "Now let's join a game. Open **play** in the top bar, or press [⌘3].",
    }),
  },
  {
    id: "play-find", chapter: 1, title: "Find a game", tracks: ["account", "existing"], page: "play",
    target: '[data-tour="omnibox"]',
    view: () => ({ voice: "play.find", say: "Type a game's name in the search bar, like **baseplate**, then click one of the results. A game link or place ID works too." }),
    done: (c) => !!c.game || !!c.play?.game,
    onEvent: (e, _c, api) => {
      if (e.type === "search-error") api.problem(explain(e.message));
    },
    celebrate: (c) => (c.game ? `**${c.game.name}** it is.` : "Got it."),
    celebrateVoice: () => "yay.game",
  },
  {
    id: "play-launch", chapter: 1, title: "Launch it", tracks: ["account", "existing"], page: "play",
    target: '[data-tour="launch-panel"]',
    view: (c) => {
      const noAccount = c.play && c.play.accounts === 0;
      return {
        voice: noAccount ? "play.tick" : "play.launch",
        say: noAccount
          ? "Tick your account under **accounts** on the right. That's who joins the game."
          : "Press **launch** at the bottom right, or [⌘↵]. Your account joins the game.",
        checklist: [["Game picked", !!c.play?.game || !!c.game], ["Account ticked", (c.play?.accounts ?? 0) > 0]],
      };
    },
    tick: (c, api) => {
      if (!c.facts.launchBase && c.facts.launchBase !== 0) api.fact({ launchBase: c.base.maxId });
    },
    onEvent: (e, c, api) => {
      if (e.type === "launch-error") api.problem(explain(e.message));
      if (e.type === "launched") {
        api.fact({ launchBase: c.base.maxId, instanceId: undefined });
        api.advance();
      }
    },
  },
  {
    id: "sb-tab", chapter: 1, title: "Open Play", tracks: ["sandbox"], goal: "play",
    target: '[data-tour="nav-play"]', dim: true,
    view: () => ({ voice: "sb.tab", say: "Clients start from the **play** page. Open it, or press [⌘3]." }),
  },
  {
    id: "sb-launch", chapter: 1, title: "Start a sandbox", tracks: ["sandbox"], page: "play",
    target: '[data-tour="sandbox-button"]', dim: true,
    view: () => ({ voice: "sb.launch", say: "Press **sandbox** at the bottom right. It starts an offline practice client with its own little world. No account, no Roblox servers." }),
    onEvent: (e, c, api) => {
      if (e.type === "launch-error") api.problem(explain(e.message));
      if (e.type === "launched") {
        api.fact({ launchBase: c.base.maxId, instanceId: undefined });
        api.advance();
      }
    },
  },
  {
    id: "join", chapter: 1, title: "Joining", target: '[data-tour="island"]',
    view: (c) => {
      const inst = tourClient(c);
      const sandbox = c.track === "sandbox";
      if (!inst) return { voice: sandbox ? "join.sandbox_starting" : "join.starting", say: sandbox ? "Starting your sandbox…" : "Starting your client…", pose: "working", status: "starting" };
      if (inst.ended_at) {
        const reason = inst.end_reason ?? lastLine(c, inst.id, ["error"])?.text ?? "The client stopped";
        const why = explain(reason);
        return {
          voice: "join.failed", say: "That didn't work, but nothing's broken. Here's what happened:",
          problem: {
            ...why,
            actions: [
              { label: "try again", run: () => c.api.goto(launchStep(c)) },
              ...(sandbox ? [] : [{ label: "use a sandbox instead", run: () => c.api.track("sandbox", "sb-tab") }]),
            ],
          },
        };
      }
      const notice = lastLine(c, inst.id, ["notice"])?.text ?? "";
      if (inst.rejoin_at) return { voice: "join.rejoin", say: "It got disconnected. Auto-rejoin is bringing it back.", pose: "working", status: `rejoining in ${Math.max(0, Math.round((inst.rejoin_at - Date.now()) / 1000))} s` };
      if (/queued/i.test(notice)) return { voice: "join.queued", say: "That server is full, so Roblox put you in line. I'll wait with you.", pose: "working", status: notice };
      return {
        voice: sandbox ? "join.sandbox" : "join.joining",
        say: sandbox ? "Your sandbox is waking up…" : `Your client is joining. Watch the capsule in the top bar: it shows every client and its memory.`,
        pose: "working",
        status: inst.status,
      };
    },
    tick: (c, api) => {
      const inst = tourClient(c);
      if (inst && c.facts.instanceId !== inst.id) api.fact({ instanceId: inst.id });
      if (inst && !inst.ended_at && inst.luau_ready) {
        api.fact({ game: inst.sandbox ? "the sandbox" : inst.game_name ?? c.game?.name ?? "the game" });
        api.advance();
      }
    },
    celebrateVoice: (c) => (c.track === "sandbox" ? "yay.sandbox" : "yay.joined"),
    celebrate: (c) => (c.track === "sandbox"
      ? "Your sandbox is running: the same Luau VM as a real client."
      : `You're in **${c.facts.game}**! A real Roblox client, no Roblox app.`),
  },

  // ---------- execute ----------
  {
    id: "exec-tab", chapter: 2, title: "Open Execute", goal: "execute",
    target: '[data-tour="nav-execute"]', dim: true,
    view: () => ({ voice: "exec.tab", say: "Now the fun part. Open **execute**, or press [⌘5]." }),
  },
  {
    id: "exec-editor", chapter: 2, title: "The editor", page: "execute", target: ".w-editor", dim: true, next: "Next",
    view: () => ({ voice: "exec.editor", say: "This is the **editor**, the same one VS Code uses, with autocomplete for Roblox's API. Your saved scripts are on the left." }),
  },
  {
    id: "exec-clients", chapter: 2, title: "Your clients", page: "execute", target: ".w-targets", dim: true, next: "Next",
    view: () => ({ voice: "exec.clients", say: "These are your running **clients**. A script runs in every ticked one, and yours is ticked already." }),
  },
  {
    id: "exec-run", chapter: 2, title: "Cast your first spell", page: "execute",
    target: (c) => (c.local.untick ? ".w-targets" : ".w-editor"),
    snippet: 'print("hello wizard")',
    view: (c) => {
      if (!liveClients(c).length) {
        return {
          voice: "exec.no_client", say: "Your client isn't running anymore, so there's nothing to run the script in.",
          problem: { voice: "err.no_run", title: "No client is running", fix: "Start one again, then come back here.", actions: [{ label: "launch again", run: () => c.api.goto(launchStep(c)) }] },
        };
      }
      return {
        voice: c.local.queued ? "exec.queued" : "exec.run",
        say: "Your turn. Click at the end of the script, add the line `print(\"hello wizard\")`, then press [⌘↵] to run it.",
        status: c.local.queued ? "your client is still loading; it runs as soon as it's ready" : null,
      };
    },
    tick: (c, api) => {
      const since = c.local.sentSeq as number | undefined;
      if (since == null) return;
      const lines = c.logs.filter((l) => l.seq > since);
      let lastError = 0;
      for (const l of lines) if (l.level === "error") lastError = l.seq;
      const said = lines.find((l) => (l.level === "print" || l.level === "result") && l.seq > lastError);
      if (said) {
        api.fact({ printed: said.text.trim() });
        api.advance();
      } else if (lastError && c.local.errorSeq !== lastError) {
        api.local({ errorSeq: lastError });
        api.problem(explain(lines.find((l) => l.seq === lastError)!.text));
      }
    },
    onEvent: (e, c, api) => {
      if (e.type === "no-targets") {
        api.local({ untick: true });
        api.problem({ voice: "err.untick", title: "No client is ticked", fix: "Tick your client in the clients list on the right, then press ⌘↵ again." });
      } else if (e.type === "execute-sent") {
        const seq = c.logs.length ? c.logs[c.logs.length - 1].seq : 0;
        api.local({ sentSeq: seq, queued: e.queued > 0, untick: false });
        api.problem(e.failed ? { voice: "err.cant_take", title: "Your client couldn't take it", fix: "It may have just left the game. Check the clients list, then run again." } : null);
      } else if (e.type === "execute-error") {
        api.problem(explain(e.message));
      }
    },
    celebrateVoice: (c) => (/wizard/i.test(c.facts.printed ?? "") ? "yay.heard" : "yay.ran"),
    celebrate: (c) => (/wizard/i.test(c.facts.printed ?? "")
      ? `I heard you: “${c.facts.printed}”`
      : `It ran! Your client said “${(c.facts.printed ?? "").slice(0, 60)}”.`),
  },

  // ---------- monitor ----------
  {
    id: "mon-tab", chapter: 3, title: "Open Monitor", goal: "monitor",
    target: '[data-tour="nav-monitor"]', dim: true,
    view: () => ({ voice: "mon.tab", say: "Every client is its own little process. Open **monitor**, or press [⌘6], to see what yours costs." }),
  },
  {
    id: "mon-look", chapter: 3, title: "Memory, live", page: "monitor", target: '[data-tour="ram-chart"]', dim: true, next: "Next",
    view: (c) => {
      // The reading is taken once, so the line doesn't retype every second.
      const ram = c.facts.ram;
      return {
        voice: "mon.look",
        say: ram
          ? `Your client is using **${mb(ram)} MB** right now. Each line in the chart is one client, and the table below adds CPU, ping and uptime.`
          : "Each line in the chart is one client, and the table below adds CPU, ping and uptime.",
      };
    },
    tick: (c, api) => {
      const inst = tourClient(c) ?? liveClients(c)[0];
      if (inst && inst.rss && !c.local.read) {
        api.local({ read: true });
        api.fact({ ram: inst.rss });
      }
    },
  },

  // ---------- shortcuts ----------
  {
    id: "pal-open", chapter: 4, title: "The command menu", target: '[data-tour="palette-hint"]', dim: true,
    view: () => ({ voice: "pal.open", say: "Last trick: press [⌘K]. The command menu reaches everything from the keyboard." }),
    done: (c) => c.palette,
  },
  {
    id: "pal-close", chapter: 4, title: "One more thing", target: ".palette",
    view: () => ({ voice: "pal.close", say: "Type to jump to pages, games and actions. Now press [esc] to close it… and hold still." }),
    done: (c) => !c.palette,
  },
];

export function stepsFor(track: Track): Step[] {
  return STEPS.filter((s) => !s.tracks || s.tracks.includes(track));
}
