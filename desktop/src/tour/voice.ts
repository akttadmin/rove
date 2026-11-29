// The wizard's voice: pre-rendered lines (scripts/voice.mjs) played as the
// wizard talks. A line is never cut off by the next one: new lines wait for
// the current one to finish (only the newest waiting line is kept). Moving to
// a new screen on purpose (`now`) is the one thing that interrupts. If WebKit
// won't play before the first click or key press, the line waits for it.
import { useSyncExternalStore } from "react";
import { music } from "../lib/sound";
import type { VoiceId } from "./lines";

const files = import.meta.glob("../assets/voice/*.mp3", { eager: true, query: "?url", import: "default" }) as Record<string, string>;
const urls = new Map(Object.entries(files).map(([path, url]) => [path.split("/").pop()!.replace(/\.mp3$/, ""), url]));

const KEY = "rove:wizard-voice";
let enabled = (() => {
  try {
    return localStorage.getItem(KEY) !== "off";
  } catch {
    return true;
  }
})();
const listeners = new Set<() => void>();
let current: { id: VoiceId; audio: HTMLAudioElement } | null = null;
let queued: VoiceId | null = null;
let blocked: VoiceId | null = null;
let quietWaiters: (() => void)[] = [];

export function voiceEnabled(): boolean {
  return enabled;
}

export function setVoiceEnabled(on: boolean) {
  enabled = on;
  try {
    localStorage.setItem(KEY, on ? "on" : "off");
  } catch {
    /* storage unavailable */
  }
  if (!on) hush();
  listeners.forEach((l) => l());
}

export function useVoiceEnabled(): boolean {
  return useSyncExternalStore(
    (l) => {
      listeners.add(l);
      return () => listeners.delete(l);
    },
    () => enabled,
  );
}

function settle() {
  if (current || queued || blocked) return;
  music.duck(false);
  const waiters = quietWaiters;
  quietWaiters = [];
  waiters.forEach((w) => w());
}

/** Stop talking and forget anything waiting. */
export function hush() {
  queued = null;
  blocked = null;
  if (current) {
    current.audio.pause();
    current = null;
  }
  settle();
}

function finished(audio: HTMLAudioElement) {
  if (current?.audio !== audio) return;
  current = null;
  const next = queued;
  queued = null;
  if (next) start(next);
  else settle();
}

function waitForGesture(id: VoiceId) {
  if (blocked == null) {
    const go = () => {
      window.removeEventListener("pointerdown", go, true);
      window.removeEventListener("keydown", go, true);
      const id = blocked;
      blocked = null;
      if (id) start(id);
      else settle();
    };
    window.addEventListener("pointerdown", go, true);
    window.addEventListener("keydown", go, true);
  }
  blocked = id;
}

function start(id: VoiceId) {
  const url = urls.get(id);
  if (!url || !enabled) {
    settle();
    return;
  }
  const audio = new Audio(url);
  audio.volume = 0.9;
  current = { id, audio };
  music.duck(true);
  audio.addEventListener("ended", () => finished(audio));
  audio.addEventListener("error", () => finished(audio));
  audio.play().catch((e: unknown) => {
    if (current?.audio !== audio) return;
    current = null;
    if (e instanceof DOMException && e.name === "NotAllowedError") waitForGesture(id);
    else finished(audio);
  });
}

/**
 * Speak a line. It waits for the current line to finish unless `now` is set
 * (a deliberate move to a new screen). Unknown or missing lines are skipped.
 */
export function say(id: VoiceId | null | undefined, opts: { now?: boolean } = {}) {
  if (!id || !enabled || !urls.has(id)) return;
  if (opts.now) {
    queued = null;
    blocked = null;
    if (current) {
      const old = current.audio;
      current = null;
      old.pause();
    }
    start(id);
    return;
  }
  if (blocked) {
    blocked = id;
    return;
  }
  if (current) {
    if (current.id !== id) queued = id;
    return;
  }
  start(id);
}

/** Resolves once the wizard has finished everything it was saying (or after `maxMs`). */
export function whenQuiet(maxMs = 9000): Promise<void> {
  if (!current && !queued && !blocked) return Promise.resolve();
  return new Promise((resolve) => {
    const timer = window.setTimeout(done, maxMs);
    function done() {
      window.clearTimeout(timer);
      quietWaiters = quietWaiters.filter((w) => w !== done);
      resolve();
    }
    quietWaiters.push(done);
  });
}

/** Speak a line and resolve when it (and anything queued before it) is done. */
export function sayAndWait(id: VoiceId, opts: { now?: boolean; maxMs?: number } = {}): Promise<void> {
  say(id, opts);
  return whenQuiet(opts.maxMs);
}
