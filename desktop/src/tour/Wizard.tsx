import { useEffect, useState } from "react";
import { keys } from "../lib/platform";
import sheet from "../assets/wizard/sprites@2x.png";
import still from "../assets/wizard/still@2x.png";

// The Rove wizard sprite sheet: 4 columns × 3 rows of 256×320 cells, two
// frames per pose with the kit's own timings (atlas.json).
const POSES = {
  idle: { frames: [0, 1], ms: [2200, 140] },
  talking: { frames: [2, 3], ms: [180, 220] },
  pointing: { frames: [4, 5], ms: [650, 650] },
  working: { frames: [6, 7], ms: [350, 350] },
  success: { frames: [8, 9], ms: [1100, 180] },
  error: { frames: [10, 11], ms: [1200, 180] },
} as const;

export type Pose = keyof typeof POSES;

export function reducedMotion(): boolean {
  return document.documentElement.dataset.motion === "reduced" || matchMedia("(prefers-reduced-motion: reduce)").matches;
}

export function WizardSprite({ pose, scale = 1, className, flip = false }: { pose: Pose; scale?: number; className?: string; flip?: boolean }) {
  const [index, setIndex] = useState(0);
  const reduced = reducedMotion();
  useEffect(() => {
    setIndex(0);
    if (reduced) return;
    let n = 0;
    let timer = 0;
    const tick = () => {
      timer = window.setTimeout(() => {
        n += 1;
        setIndex(n % 2);
        tick();
      }, POSES[pose].ms[n % 2]);
    };
    tick();
    return () => window.clearTimeout(timer);
  }, [pose, reduced]);
  const w = Math.round(128 * scale);
  const h = Math.round(160 * scale);
  const frame = POSES[pose].frames[index];
  const style: React.CSSProperties = reduced && pose === "idle"
    ? { width: w, height: h, backgroundImage: `url(${still})`, backgroundSize: "contain" }
    : {
        width: w,
        height: h,
        backgroundImage: `url(${sheet})`,
        backgroundSize: `${w * 4}px ${h * 3}px`,
        backgroundPosition: `-${(frame % 4) * w}px -${Math.floor(frame / 4) * h}px`,
      };
  return <div className={`wiz-sprite ${flip ? "flip" : ""} ${className ?? ""}`} style={style} role="img" aria-label="The Rove wizard" />;
}

// Tiny markup for the wizard's lines: **bold**, `code`, [⌘K] keys.
type Seg = { t: string; k: "text" | "b" | "code" | "kbd" };
export function parseRich(text: string): Seg[] {
  const out: Seg[] = [];
  for (const part of text.split(/(\*\*[^*]+\*\*|`[^`]+`|\[[^\]\s][^\]]{0,8}\])/)) {
    if (!part) continue;
    if (part.startsWith("**")) out.push({ t: keys(part.slice(2, -2)), k: "b" });
    else if (part.startsWith("`")) out.push({ t: part.slice(1, -1), k: "code" });
    // keys after splitting: [Ctrl+Shift+I] is longer than a kbd chip's pattern allows.
    else if (part.startsWith("[")) out.push({ t: keys(part.slice(1, -1)), k: "kbd" });
    else out.push({ t: keys(part), k: "text" });
  }
  return out;
}
export function plainLength(text: string): number {
  return parseRich(text).reduce((n, s) => n + s.t.length, 0);
}

/** Renders `text` with the first `count` characters visible (typewriter). */
export function Rich({ text, count = Infinity }: { text: string; count?: number }) {
  let left = count;
  return (
    <>
      {parseRich(text).map((s, i) => {
        const shown = s.t.slice(0, Math.max(0, left));
        left -= s.t.length;
        if (!shown) return null;
        if (s.k === "b") return <b key={i}>{shown}</b>;
        if (s.k === "code") return <code key={i}>{shown}</code>;
        if (s.k === "kbd") return <kbd key={i}>{shown}</kbd>;
        return <span key={i}>{shown}</span>;
      })}
    </>
  );
}

/** Typewriter over rich text: returns how many characters to show. */
export function useTyped(text: string, speed = 15): { count: number; done: boolean; finish: () => void } {
  const total = plainLength(text);
  const [count, setCount] = useState(total);
  useEffect(() => {
    if (reducedMotion()) {
      setCount(total);
      return;
    }
    setCount(0);
    let n = 0;
    const timer = window.setInterval(() => {
      n += 2;
      setCount(n);
      if (n >= total) window.clearInterval(timer);
    }, speed * 2);
    return () => window.clearInterval(timer);
  }, [text, total, speed]);
  return { count, done: count >= total, finish: () => setCount(total) };
}
