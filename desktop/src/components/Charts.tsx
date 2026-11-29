import { useEffect, useMemo, useRef, useState } from "react";
import { mb } from "../lib/format";

// Small inline trend line for cards.
export function Sparkline({ values, width = 120, height = 32, color = "var(--accent)", fill = true }: {
  values: number[];
  width?: number;
  height?: number;
  color?: string;
  fill?: boolean;
}) {
  const id = useMemo(() => `sg${Math.random().toString(36).slice(2, 8)}`, []);
  if (values.length < 2) return <svg width={width} height={height} />;
  const min = Math.min(...values) * 0.96;
  const max = Math.max(...values) * 1.02;
  const span = max - min || 1;
  const pts = values.map((v, i) => [(i / (values.length - 1)) * width, height - 2 - ((v - min) / span) * (height - 4)]);
  const line = pts.map(([x, y], i) => `${i ? "L" : "M"}${x.toFixed(1)},${y.toFixed(1)}`).join("");
  return (
    <svg width={width} height={height} style={{ display: "block", overflow: "visible" }}>
      <defs>
        <linearGradient id={id} x1="0" x2="0" y1="0" y2="1">
          <stop offset="0" stopColor={color} stopOpacity=".22" />
          <stop offset="1" stopColor={color} stopOpacity="0" />
        </linearGradient>
      </defs>
      {fill && <path d={`${line}L${width},${height}L0,${height}Z`} fill={`url(#${id})`} />}
      <path d={line} fill="none" stroke={color} strokeWidth={1.5} strokeLinejoin="round" />
      <circle cx={pts[pts.length - 1][0]} cy={pts[pts.length - 1][1]} r={2.4} fill={color} />
    </svg>
  );
}

export interface Series {
  label: string;
  color: string;
  points: [number, number][]; // [ms, bytes]
}

// Canvas area chart with a time axis, gridlines and a hover readout.
export function AreaChart({ series, height = 220, windowMs = 120_000, stacked = false }: {
  series: Series[];
  height?: number;
  windowMs?: number;
  stacked?: boolean;
}) {
  const wrap = useRef<HTMLDivElement>(null);
  const canvas = useRef<HTMLCanvasElement>(null);
  const [width, setWidth] = useState(600);
  const [hover, setHover] = useState<number | null>(null);
  useEffect(() => {
    const ro = new ResizeObserver(([e]) => setWidth(Math.max(200, Math.floor(e.contentRect.width))));
    ro.observe(wrap.current!);
    return () => ro.disconnect();
  }, []);
  const now = Date.now();
  const start = now - windowMs;
  const visible = series.map((s) => ({ ...s, points: s.points.filter(([t]) => t >= start - 2000) }));
  let max = 0;
  if (stacked) {
    const buckets = new Map<number, number>();
    for (const s of visible) for (const [t, v] of s.points) buckets.set(Math.round(t / 1000), (buckets.get(Math.round(t / 1000)) ?? 0) + v);
    max = Math.max(0, ...buckets.values());
  } else {
    for (const s of visible) for (const [, v] of s.points) max = Math.max(max, v);
  }
  const top = niceMax(max);
  useEffect(() => {
    const c = canvas.current!;
    const dpr = Math.min(2, devicePixelRatio || 1);
    c.width = width * dpr;
    c.height = height * dpr;
    const g = c.getContext("2d")!;
    g.scale(dpr, dpr);
    const padL = 0, padR = 52, padT = 10, padB = 22;
    const w = width - padL - padR;
    const h = height - padT - padB;
    g.clearRect(0, 0, width, height);
    g.font = "11px RoveCode, ui-monospace, monospace";
    g.textBaseline = "middle";
    for (let i = 0; i <= 4; i++) {
      const y = padT + (h * i) / 4;
      g.strokeStyle = "rgba(242,239,247,0.06)";
      g.lineWidth = 1;
      g.beginPath();
      g.moveTo(padL, Math.round(y) + 0.5);
      g.lineTo(padL + w, Math.round(y) + 0.5);
      g.stroke();
      g.fillStyle = "#6c687d";
      g.textAlign = "left";
      g.fillText(`${mb(top * (1 - i / 4), 0)} MB`, padL + w + 10, y);
    }
    for (let i = 0; i <= 4; i++) {
      const t = (windowMs * (4 - i)) / 4;
      g.fillStyle = "#6c687d";
      g.textAlign = i === 0 ? "left" : i === 4 ? "right" : "center";
      const text = t === 0 ? "now" : t >= 120_000 ? `-${Math.round(t / 60_000)} min` : `-${Math.round(t / 1000)} s`;
      g.fillText(text, padL + (w * i) / 4, height - 9);
    }
    const x = (t: number) => padL + ((t - start) / windowMs) * w;
    const y = (v: number) => padT + h - (v / (top || 1)) * h;
    const base = new Map<number, number>();
    for (const s of visible) {
      if (s.points.length < 2) continue;
      const pts = s.points.map(([t, v]) => {
        const k = Math.round(t / 1000);
        const b = stacked ? base.get(k) ?? 0 : 0;
        if (stacked) base.set(k, b + v);
        return [x(t), y(b + v), y(b)] as const;
      });
      const grad = g.createLinearGradient(0, padT, 0, padT + h);
      grad.addColorStop(0, hexA(s.color, stacked ? 0.28 : 0.2));
      grad.addColorStop(1, hexA(s.color, 0));
      g.beginPath();
      pts.forEach(([px, py], i) => (i ? g.lineTo(px, py) : g.moveTo(px, py)));
      for (let i = pts.length - 1; i >= 0; i--) g.lineTo(pts[i][0], stacked ? pts[i][2] : padT + h);
      g.closePath();
      g.fillStyle = grad;
      g.fill();
      g.beginPath();
      pts.forEach(([px, py], i) => (i ? g.lineTo(px, py) : g.moveTo(px, py)));
      g.strokeStyle = s.color;
      g.lineWidth = 1.6;
      g.lineJoin = "round";
      g.stroke();
    }
    if (hover != null && hover >= padL && hover <= padL + w) {
      g.strokeStyle = "rgba(242,239,247,0.25)";
      g.setLineDash([3, 4]);
      g.beginPath();
      g.moveTo(hover + 0.5, padT);
      g.lineTo(hover + 0.5, padT + h);
      g.stroke();
      g.setLineDash([]);
    }
  });
  const readout = hover != null ? valuesAt(visible, start + ((hover) / (width - 52)) * windowMs) : null;
  return (
    <div ref={wrap} style={{ position: "relative" }} onPointerMove={(e) => setHover(e.nativeEvent.offsetX)} onPointerLeave={() => setHover(null)}>
      <canvas ref={canvas} style={{ width: "100%", height, display: "block" }} />
      {readout && readout.length > 0 && (
        <div className="chart-tip" style={{ left: Math.min(hover! + 12, width - 200) }}>
          {readout.map((r) => (
            <div key={r.label} className="row" style={{ gap: 8 }}>
              <i style={{ width: 8, height: 8, borderRadius: 2, background: r.color }} />
              <span className="grow ellipsis">{r.label}</span>
              <b className="num">{mb(r.value)} MB</b>
            </div>
          ))}
        </div>
      )}
    </div>
  );
}

function valuesAt(series: Series[], t: number) {
  return series
    .map((s) => {
      let best: [number, number] | null = null;
      for (const p of s.points) if (!best || Math.abs(p[0] - t) < Math.abs(best[0] - t)) best = p;
      return best && Math.abs(best[0] - t) < 3000 ? { label: s.label, color: s.color, value: best[1] } : null;
    })
    .filter((x): x is { label: string; color: string; value: number } => !!x);
}

function niceMax(v: number) {
  if (v <= 0) return 50e6;
  const steps = [10e6, 20e6, 25e6, 40e6, 50e6, 75e6, 100e6, 150e6, 200e6, 250e6, 400e6, 500e6, 750e6, 1e9, 1.5e9, 2e9, 4e9, 8e9];
  return steps.find((s) => s >= v * 1.08) ?? v * 1.2;
}

function hexA(color: string, a: number) {
  if (!color.startsWith("#")) return color;
  const n = parseInt(color.slice(1), 16);
  return `rgba(${(n >> 16) & 255},${(n >> 8) & 255},${n & 255},${a})`;
}
