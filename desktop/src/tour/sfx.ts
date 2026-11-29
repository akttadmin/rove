// Small synthesized sounds for the tour's finale. No audio files; quiet on
// purpose. The context is created on a user gesture, as WebKit requires.
import { playSfx } from "../lib/sound";

let ctx: AudioContext | null = null;

export function unlockAudio() {
  try {
    ctx ??= new AudioContext();
    if (ctx.state === "suspended") void ctx.resume();
  } catch {
    ctx = null;
  }
}

function out(gain: number): GainNode | null {
  if (!ctx) return null;
  const g = ctx.createGain();
  g.gain.value = gain;
  g.connect(ctx.destination);
  return g;
}

function noise(seconds: number): AudioBuffer | null {
  if (!ctx) return null;
  const buffer = ctx.createBuffer(1, Math.ceil(ctx.sampleRate * seconds), ctx.sampleRate);
  const data = buffer.getChannelData(0);
  for (let i = 0; i < data.length; i++) data[i] = Math.random() * 2 - 1;
  return buffer;
}

/** A rising shimmer while the wand charges. */
export function sfxCharge(seconds: number) {
  if (playSfx("charge")) return;
  const g = out(0);
  if (!ctx || !g) return;
  const t = ctx.currentTime;
  g.gain.linearRampToValueAtTime(0.05, t + seconds * 0.8);
  g.gain.linearRampToValueAtTime(0, t + seconds + 0.05);
  for (const [from, to, type] of [[220, 880, "triangle"], [331, 1320, "sine"]] as const) {
    const o = ctx.createOscillator();
    o.type = type;
    o.frequency.setValueAtTime(from, t);
    o.frequency.exponentialRampToValueAtTime(to, t + seconds);
    const lfo = ctx.createOscillator();
    const depth = ctx.createGain();
    lfo.frequency.setValueAtTime(6, t);
    lfo.frequency.linearRampToValueAtTime(22, t + seconds);
    depth.gain.value = 18;
    lfo.connect(depth).connect(o.frequency);
    o.connect(g);
    o.start(t);
    lfo.start(t);
    o.stop(t + seconds + 0.1);
    lfo.stop(t + seconds + 0.1);
  }
}

/** The bolt leaving the wand. */
export function sfxFire() {
  if (playSfx("fire")) return;
  const g = out(0.09);
  if (!ctx || !g) return;
  const t = ctx.currentTime;
  const o = ctx.createOscillator();
  o.type = "square";
  o.frequency.setValueAtTime(1400, t);
  o.frequency.exponentialRampToValueAtTime(120, t + 0.42);
  g.gain.setValueAtTime(0.07, t);
  g.gain.exponentialRampToValueAtTime(0.001, t + 0.45);
  o.connect(g);
  o.start(t);
  o.stop(t + 0.5);
}

/** The hit: a low thump and a burst of hiss. */
export function sfxImpact() {
  if (playSfx("impact")) return;
  if (!ctx) return;
  const t = ctx.currentTime;
  const thump = out(0.22)!;
  const o = ctx.createOscillator();
  o.type = "sine";
  o.frequency.setValueAtTime(140, t);
  o.frequency.exponentialRampToValueAtTime(38, t + 0.5);
  thump.gain.setValueAtTime(0.22, t);
  thump.gain.exponentialRampToValueAtTime(0.001, t + 0.7);
  o.connect(thump);
  o.start(t);
  o.stop(t + 0.75);
  const hiss = out(0.08)!;
  const src = ctx.createBufferSource();
  src.buffer = noise(0.6);
  const filter = ctx.createBiquadFilter();
  filter.type = "bandpass";
  filter.frequency.setValueAtTime(3200, t);
  filter.frequency.exponentialRampToValueAtTime(500, t + 0.5);
  hiss.gain.setValueAtTime(0.08, t);
  hiss.gain.exponentialRampToValueAtTime(0.001, t + 0.6);
  src.connect(filter).connect(hiss);
  src.start(t);
}

/** A bright little chord for the end card. */
export function sfxChime() {
  if (playSfx("fanfare")) return;
  if (!ctx) return;
  const t = ctx.currentTime;
  [523.25, 659.25, 783.99, 1046.5].forEach((f, i) => {
    const g = out(0)!;
    const o = ctx!.createOscillator();
    o.type = "triangle";
    o.frequency.value = f;
    const at = t + i * 0.07;
    g.gain.setValueAtTime(0, at);
    g.gain.linearRampToValueAtTime(0.045, at + 0.02);
    g.gain.exponentialRampToValueAtTime(0.001, at + 1.2);
    o.connect(g);
    o.start(at);
    o.stop(at + 1.25);
  });
}
