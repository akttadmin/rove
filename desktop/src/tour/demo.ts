// ROVE_DEMO only: plays the setup wizard start to finish like a person would,
// for screen recordings. It drives the real interface (real account, real
// join, real script output) with a moving cursor and a keystroke overlay,
// then puts back the settings and script text it changed.
import { demoEditor, dropModel } from "../components/Editor";
import { call } from "../lib/ipc";
import { IS_MAC, keys, modKey } from "../lib/platform";
import { useStore } from "../lib/store";
import type { Instance, ScriptMeta, Settings } from "../lib/types";
import { startTour, useTour } from "./state";
import { stepsFor } from "./steps";

const wait = (ms: number) => new Promise((r) => setTimeout(r, ms));
const log: string[] = [];
const note = (s: string) => {
  log.push(`${new Date().toISOString().slice(11, 19)} ${s}`);
  void call("demo_report", { report: { log } }).catch(() => {});
};

let px = window.innerWidth * 0.62;
let py = window.innerHeight * 0.7;

async function until<T>(what: string, check: () => T | null | undefined | false, ms = 30000): Promise<T> {
  const start = Date.now();
  for (;;) {
    const v = check();
    if (v) return v;
    if (Date.now() - start > ms) throw new Error(`timed out waiting for ${what}`);
    await wait(120);
  }
}

function byText(selector: string, text: RegExp): HTMLElement | null {
  return [...document.querySelectorAll<HTMLElement>(selector)].find((el) => text.test(el.textContent ?? "")) ?? null;
}

function pointer(type: string, x: number, y: number) {
  const target = document.elementFromPoint(x, y) ?? document.body;
  target.dispatchEvent(new PointerEvent(type, { clientX: x, clientY: y, bubbles: true, pointerType: "mouse", isPrimary: true }));
}

/** Glide the cursor to an element along a gentle curve, like a hand would. */
async function moveTo(el: Element, ax = 0.5, ay = 0.5) {
  const r = el.getBoundingClientRect();
  const tx = r.left + r.width * ax + (Math.random() - 0.5) * Math.min(10, r.width * 0.15);
  const ty = r.top + r.height * ay + (Math.random() - 0.5) * Math.min(6, r.height * 0.15);
  const dist = Math.hypot(tx - px, ty - py);
  const ms = Math.min(1100, 320 + dist * 0.55);
  // Control point off to one side of the straight line.
  const bend = (Math.random() < 0.5 ? -1 : 1) * Math.min(90, dist * 0.18);
  const nx = -(ty - py) / (dist || 1);
  const ny = (tx - px) / (dist || 1);
  const cx = (px + tx) / 2 + nx * bend;
  const cy = (py + ty) / 2 + ny * bend;
  const sx = px;
  const sy = py;
  const start = performance.now();
  for (;;) {
    const t = Math.min(1, (performance.now() - start) / ms);
    const e = t < 0.5 ? 4 * t * t * t : 1 - Math.pow(-2 * t + 2, 3) / 2;
    const x = (1 - e) * (1 - e) * sx + 2 * (1 - e) * e * cx + e * e * tx;
    const y = (1 - e) * (1 - e) * sy + 2 * (1 - e) * e * cy + e * e * ty;
    pointer("pointermove", x, y);
    px = x;
    py = y;
    if (t >= 1) break;
    // Timers, not animation frames: frames pause when the window is covered.
    await wait(16);
  }
}

async function click(el: HTMLElement, ax = 0.5, ay = 0.5) {
  el.scrollIntoView?.({ block: "nearest" });
  await moveTo(el, ax, ay);
  await wait(140 + Math.random() * 120);
  pointer("pointerdown", px, py);
  await wait(90);
  pointer("pointerup", px, py);
  el.click();
  await wait(260);
}

/** Type into a React-controlled input one key at a time. */
async function typeInto(input: HTMLInputElement | HTMLTextAreaElement, text: string) {
  input.focus();
  const proto = input instanceof HTMLTextAreaElement ? HTMLTextAreaElement.prototype : HTMLInputElement.prototype;
  const setter = Object.getOwnPropertyDescriptor(proto, "value")!.set!;
  for (const ch of text) {
    setter.call(input, input.value + ch);
    input.dispatchEvent(new Event("input", { bubbles: true }));
    await wait(70 + Math.random() * 70);
  }
}

// A small overlay that shows key presses, so viewers can see the shortcut.
function showKeys(label: string) {
  let hud = document.getElementById("demo-keys");
  if (!hud) {
    hud = document.createElement("div");
    hud.id = "demo-keys";
    document.body.appendChild(hud);
  }
  const chip = document.createElement("span");
  chip.textContent = label;
  hud.appendChild(chip);
  setTimeout(() => chip.classList.add("out"), 1100);
  setTimeout(() => chip.remove(), 1500);
}

async function press(key: string, label: string, opts: KeyboardEventInit = {}, target: EventTarget = window) {
  showKeys(label);
  await wait(180);
  target.dispatchEvent(new KeyboardEvent("keydown", { key, bubbles: true, ...opts }));
  await wait(400);
}

/** Let the wizard finish typing, then give a viewer time to read the line. */
async function read(scope = ".td-say, .ts-bubble p, .tf-bubble", min = 1100, max = 3400) {
  await wait(250);
  await until("the wizard to finish talking", () => !document.querySelector(".td-caret"), 15000).catch(() => {});
  const text = document.querySelector(scope)?.textContent ?? "";
  await wait(Math.max(min, Math.min(max, text.length * 32)));
}

const stepId = () => {
  const t = useTour.getState();
  return t.stage === "coach" ? t.step : -1;
};

async function nextStep(from: number, ms = 20000) {
  await until("the next step", () => stepId() !== from || useTour.getState().stage !== "coach", ms);
}

export async function runDemo() {
  const settings = (await call<Settings>("settings_get")) as Settings;
  const accounts = await call<{ status: string }[]>("accounts_check", { ids: [] }).catch(() => []);
  useStore.getState().setAccounts(accounts as never);
  // The demo writes in a script of its own and deletes it afterwards; it
  // never edits the user's scripts.
  let spell: ScriptMeta | null = null;
  let quiet = 0;
  let savedTabs: string | null = null;
  let launched: number | null = null;
  const firstId = Math.max(0, ...useStore.getState().instances.map((i) => i.id));
  let recording = false;
  const stopRecording = async () => {
    if (!recording) return;
    recording = false;
    const saved = await call<string>("demo_record", { on: false }).catch((e) => `not saved: ${e}`);
    note(`video ${saved}`);
  };
  document.body.classList.add("demo");
  try {
    if (!accounts.some((a) => a.status === "valid")) throw new Error("no signed-in account in the vault");
    useStore.getState().go("home");
    try {
      localStorage.removeItem("rove:tour");
      savedTabs = localStorage.getItem("rove:tabs");
    } catch { /* storage unavailable */ }
    await wait(800);
    recording = (await call<string>("demo_record", { on: true }).catch((e) => { note(`recorder: ${e}`); return ""; })) === "recording";
    note(recording ? "started, recording" : "started");
    await wait(1400);

    // Welcome.
    startTour();
    await until("the welcome screen", () => byText(".ts-welcome button", /let's go/i));
    await read();
    await click(byText(".ts-welcome button", /let's go/i)!);
    note("welcome");

    // How Rove works: flip the four runes.
    await until("the runes", () => document.querySelectorAll(".ts-rune").length === 4);
    await read(".ts-bubble p", 900, 2000);
    for (const rune of document.querySelectorAll<HTMLElement>(".ts-rune")) {
      await click(rune);
      await read(".ts-bubble p", 1000, 2200);
    }
    await click(await until("got it", () => byText(".ts-explain button", /got it/i)));
    note("explain");

    // Setup: show the colour picker live, then leave it as it was.
    await until("the setup panel", () => document.querySelector(".ts-orb"));
    await read(".ts-bubble p", 1000, 2400);
    const orb = (id: string) => document.querySelector<HTMLElement>(`.ts-orb[title="${id}"]`);
    const original = settings.appearance.accent;
    for (const id of ["teal", "rose"].filter((x) => x !== original)) {
      await click(orb(id)!);
      await read(".ts-bubble p", 900, 1600);
    }
    await click(orb(original)!);
    await wait(700);
    const mode = document.querySelector<HTMLElement>(".ts-mode.on");
    if (mode) {
      await click(mode);
      await read(".ts-bubble p", 1000, 2200);
    }
    await click(byText(".ts-setup button", /continue/i)!);
    note("setup");

    // Path: the account that's already signed in.
    const card = await until("the account path", () => byText(".ts-pathcard", /Use /));
    await read(".ts-bubble p", 1200, 2600);
    await click(card);
    note("path");

    // Coach: open Play.
    await until("the coach", () => document.querySelector(".tour-dock"));
    await read();
    let at = stepId();
    await click(document.querySelector<HTMLElement>('[data-tour="nav-play"]')!);
    await nextStep(at);

    // Search for a game and pick the first result.
    const box = await until("the search bar", () => document.querySelector<HTMLInputElement>('[data-tour="omnibox"] input'));
    await read();
    at = stepId();
    await click(box, 0.25);
    await typeInto(box, "baseplate");
    // Search results, not the saved-games rows that show while the box is empty.
    const tile = await until("search results", () => {
      const label = document.querySelector('[data-tour="omnibox"] .detect')?.textContent ?? "";
      return !/searching/i.test(label) && document.querySelector('[data-tour="omnibox"] ~ .tiles .tile, .play-main > .tiles .tile') as HTMLElement | null;
    }, 20000);
    await wait(900);
    await click(tile);
    await nextStep(at);
    note("game picked");

    // Launch with the ticked account.
    await read();
    at = stepId();
    if (!document.querySelector(".lp-acc.on")) await click(document.querySelector<HTMLElement>(".lp-acc")!);
    await click(document.querySelector<HTMLElement>(".launch-btn")!);
    await nextStep(at);
    note("launched");

    // Wait for the real join.
    const inst = await until<Instance>("the client to join", () => {
      const list = useStore.getState().instances.filter((i) => i.id > firstId && !i.sandbox);
      const failed = list.find((i) => i.ended_at && i.failed);
      if (failed) throw new Error(`join failed: ${failed.end_reason}`);
      return list.find((i) => i.luau_ready && !i.ended_at);
    }, 150000);
    launched = inst.id;
    note(`joined ${inst.game_name}`);
    at = stepId();
    await nextStep(at, 8000).catch(() => {});

    // Execute: a fresh script of the demo's own, opened when the page opens.
    spell = await call<ScriptMeta>("script_create", { name: "first spell", source: "-- my first spell\n\n" });
    await useStore.getState().refreshScripts();
    try {
      localStorage.setItem("rove:tabs", JSON.stringify({ open: [spell.id], active: spell.id }));
    } catch { /* storage unavailable */ }
    await read();
    at = stepId();
    // The game's own scripts log a burst of errors a few seconds after
    // joining; keep that noise out of the output until the spell runs.
    useStore.getState().clearLogs();
    quiet = window.setInterval(() => useStore.getState().clearLogs(), 250);
    await click(document.querySelector<HTMLElement>('[data-tour="nav-execute"]')!);
    await nextStep(at);
    for (let i = 0; i < 2; i++) {
      await read();
      at = stepId();
      await click(await until("next", () => byText(".td-foot .btn", /next/i)));
      await nextStep(at);
    }

    // Write the line at the end of the demo's own script, then run it.
    await read();
    const spellId = spell.id;
    const ed = await until("the spell script in the editor", () => {
      const editor = demoEditor();
      return editor?.getModel()?.uri.path.includes(spellId) ? editor : null;
    });
    await click(document.querySelector<HTMLElement>(".w-editor .monaco-editor")!, 0.3, 0.14);
    ed.focus();
    const lines = ed.getModel()!.getLineCount();
    ed.setPosition({ lineNumber: lines, column: ed.getModel()!.getLineMaxColumn(lines) });
    // No completion pop-ups while typing, so each key lands as typed.
    ed.updateOptions({ quickSuggestions: false, suggestOnTriggerCharacters: false, acceptSuggestionOnCommitCharacter: false });
    for (const ch of 'print("hello wizard")') {
      ed.trigger("demo", "type", { text: ch });
      await wait(ch === "\n" ? 300 : 75 + Math.random() * 60);
    }
    ed.updateOptions({ quickSuggestions: { other: true, comments: false, strings: true }, suggestOnTriggerCharacters: true, acceptSuggestionOnCommitCharacter: true });
    await wait(700);
    window.clearInterval(quiet);
    useStore.getState().clearLogs();
    at = stepId();
    await click(document.querySelector<HTMLElement>(".run-btn")!);
    await nextStep(at, 30000);
    note("ran script");

    // Monitor.
    await read();
    at = stepId();
    await click(document.querySelector<HTMLElement>('[data-tour="nav-monitor"]')!);
    await nextStep(at);
    await read(".td-say", 2200, 3600);
    at = stepId();
    await click(await until("next", () => byText(".td-foot .btn", /next/i)));
    await nextStep(at);

    // Command menu: open it, filter, close it.
    await read();
    await moveTo(document.querySelector('[data-tour="palette-hint"]')!);
    at = stepId();
    await press("k", keys("⌘ K"), IS_MAC ? { metaKey: true } : { ctrlKey: true });
    await nextStep(at);
    const search = await until("the command menu", () => document.querySelector<HTMLInputElement>(".palette input"));
    await read();
    await typeInto(search, "mon");
    await wait(1200);
    await press("Escape", "esc", {}, search);
    note("palette");

    // The finale plays itself; press the button once the card is up.
    const go = await until("the end card", () => document.querySelector<HTMLElement>(".tf-go"), 20000);
    await wait(3200);
    await click(go);
    note("finished");
    await wait(2200);
    await stopRecording();
  } catch (e) {
    const t = useTour.getState();
    const step = stepsFor(t.track)[t.step];
    note(`stopped: ${e instanceof Error ? e.message : String(e)}`);
    note(`at stage=${t.stage} step=${step?.id} page=${useStore.getState().page} game=${useStore.getState().game?.name ?? "-"}`);
    note(`dock: ${document.querySelector(".td-title")?.textContent} | ${document.querySelector(".td-say")?.textContent?.slice(0, 120)}`);
    note(`problem: ${document.querySelector(".td-problem")?.textContent?.slice(0, 160) ?? "-"}`);
    const mine = useStore.getState().instances.filter((i) => i.id > firstId);
    for (const i of mine) {
      note(`client #${i.id} ${i.status} ended=${!!i.ended_at} reason=${i.end_reason ?? "-"}`);
      const errors = useStore.getState().logs.filter((l) => l.instance === i.id && (l.level === "error" || l.level === "warn")).slice(-6);
      for (const l of errors) note(`  ${l.level}: ${l.text.slice(0, 300)}`);
    }
  } finally {
    window.clearInterval(quiet);
    await stopRecording();
    // Put things back the way they were.
    await wait(4000);
    if (spell) {
      await call("script_delete", { id: spell.id }).catch(() => {});
      dropModel(spell.id);
      await useStore.getState().refreshScripts();
    }
    try {
      if (savedTabs != null) localStorage.setItem("rove:tabs", savedTabs);
    } catch { /* storage unavailable */ }
    await useStore.getState().saveSettings(settings);
    if (launched != null) await call("instances_stop", { ids: [launched] }).catch(() => {});
    document.body.classList.remove("demo");
    await call("demo_report", { report: { log } }).catch(() => {});
  }
}

export function installDemo(auto: boolean) {
  let running = false;
  const start = () => {
    if (running) return;
    running = true;
    void runDemo().finally(() => (running = false));
  };
  window.addEventListener("keydown", (e) => {
    if (modKey(e) && e.altKey && e.code === "KeyD") {
      e.preventDefault();
      start();
    }
  });
  if (auto) setTimeout(start, 3000);
}
