import { useEffect, useRef } from "react";

// The dotted 3D R from rove.wtf's hero: sampled from the Rove mark, extruded,
// rotated toward the pointer, and drawn back to front. It renders only while
// visible and holds still with reduced motion.
const MARK = "M7 25V8h10c7 0 10 8 4 11l5 6h-7l-5-7h-1v7zm6-12v2h4c2 0 2-2 0-2z";

type Pt = [number, number, number, number, number];
let cache: Pt[] | null = null;

function sample(): Pt[] {
  if (cache) return cache;
  const S = 320;
  const k = S / 32;
  const off = document.createElement("canvas");
  off.width = off.height = S;
  const o = off.getContext("2d")!;
  o.scale(k, k);
  o.fill(new Path2D(MARK), "evenodd");
  const data = o.getImageData(0, 0, S, S).data;
  const inside = (x: number, y: number) =>
    x >= 0 && y >= 0 && x < S && y < S && data[(Math.round(y) * S + Math.round(x)) * 4 + 3] > 127;
  const step = 0.34;
  const px = step * k;
  const depth = 5.4;
  const layers = Math.round(depth / step);
  const pts: Pt[] = [];
  let seed = 7;
  const rnd = () => (seed = (seed * 16807) % 2147483647) / 2147483647;
  for (let y = 8 * k; y <= 25 * k; y += px) {
    for (let x = 7 * k; x <= 26 * k; x += px) {
      if (!inside(x, y)) continue;
      const edge = !inside(x - px, y) || !inside(x + px, y) || !inside(x, y - px) || !inside(x, y + px);
      const X = x / k - 16.5;
      const Y = y / k - 16.5;
      pts.push([X, Y, -depth / 2, 1, rnd()]);
      pts.push([X, Y, depth / 2, 0, rnd()]);
      if (edge) for (let i = 1; i < layers; i++) pts.push([X, Y, -depth / 2 + i * step, 0.55, rnd()]);
    }
  }
  cache = pts;
  return pts;
}

export function ParticleR({ size = 320, interactive = true, className }: { size?: number; interactive?: boolean; className?: string }) {
  const ref = useRef<HTMLCanvasElement>(null);
  useEffect(() => {
    const canvas = ref.current!;
    const g = canvas.getContext("2d")!;
    // 1.5x is plenty for 1-2 px dots and keeps the canvas backing store small.
    const dpr = Math.min(1.5, window.devicePixelRatio || 1);
    canvas.width = size * dpr;
    canvas.height = size * dpr;
    const pts = sample();
    const accent = getComputedStyle(document.documentElement).getPropertyValue("--accent").trim() || "#bca0ff";
    const hex = accent.replace("#", "");
    const base = [parseInt(hex.slice(0, 2), 16), parseInt(hex.slice(2, 4), 16), parseInt(hex.slice(4, 6), 16)];
    const reduced = document.documentElement.dataset.motion === "reduced" || matchMedia("(prefers-reduced-motion: reduce)").matches;
    let yaw = -0.45, pitch = 0.14, tYaw = yaw, tPitch = pitch;
    let raf = 0;
    let visible = true;
    const proj = new Float32Array(pts.length * 5);
    const order = new Uint32Array(pts.length);
    let last = 0;
    const draw = (time: number) => {
      // ~30 fps: the motion is slow, so this halves the work at no visible cost.
      if (time - last < 32 && last !== 0) {
        if (visible && !reduced) raf = requestAnimationFrame(draw);
        return;
      }
      last = time;
      const idle = reduced ? 0 : Math.sin(time / 2600) * 0.22;
      yaw += (tYaw + idle - yaw) * 0.06;
      pitch += (tPitch - pitch) * 0.06;
      const cy = Math.cos(yaw), sy = Math.sin(yaw), cp = Math.cos(pitch), sp = Math.sin(pitch);
      const cam = 46, scale = (size * dpr * 0.78) / 19, cx0 = size * dpr / 2, cy0 = size * dpr / 2;
      for (let i = 0; i < pts.length; i++) {
        const [x, y, z] = pts[i];
        const X = x * cy + z * sy;
        let Z = -x * sy + z * cy;
        const Y = y * cp - Z * sp;
        Z = y * sp + Z * cp;
        const f = cam / (cam + Z);
        const o = i * 5;
        proj[o] = cx0 + X * f * scale;
        proj[o + 1] = cy0 + Y * f * scale;
        proj[o + 2] = Z;
        proj[o + 3] = f;
        order[i] = i;
      }
      order.sort((a, b) => proj[b * 5 + 2] - proj[a * 5 + 2]);
      g.clearRect(0, 0, canvas.width, canvas.height);
      for (let n = 0; n < order.length; n++) {
        const i = order[n];
        const o = i * 5;
        const face = pts[i][3];
        const r1 = pts[i][4];
        const z = proj[o + 2];
        const near = Math.min(1, Math.max(0, (6 - z) / 12));
        const light = face === 1 ? 0.6 + 0.4 * near : face === 0 ? 0.16 + 0.2 * near : 0.3 + 0.35 * near;
        const spark = r1 > 0.988 ? 0.8 : r1 * 0.22;
        g.fillStyle = `rgba(${Math.round(base[0] + (242 - base[0]) * spark)},${Math.round(base[1] + (239 - base[1]) * spark)},${Math.round(base[2] + (247 - base[2]) * spark)},${light.toFixed(3)})`;
        const d = Math.max(1, size * dpr * 0.0072 * proj[o + 3] * (face === 1 ? 1 : 0.8));
        g.fillRect(proj[o] - d / 2, proj[o + 1] - d / 2, d, d);
      }
      if (visible && !reduced) raf = requestAnimationFrame(draw);
    };
    const onMove = (e: PointerEvent) => {
      if (!interactive) return;
      const r = canvas.getBoundingClientRect();
      const nx = (e.clientX - (r.left + r.width / 2)) / window.innerWidth;
      const ny = (e.clientY - (r.top + r.height / 2)) / window.innerHeight;
      tYaw = -0.45 + nx * 1.4;
      tPitch = 0.14 + ny * 0.7;
    };
    const io = new IntersectionObserver(([entry]) => {
      const was = visible;
      visible = entry.isIntersecting && document.visibilityState === "visible";
      if (visible && !was && !reduced) raf = requestAnimationFrame(draw);
    });
    io.observe(canvas);
    const onVis = () => {
      const was = visible;
      visible = document.visibilityState === "visible";
      if (visible && !was && !reduced) raf = requestAnimationFrame(draw);
    };
    document.addEventListener("visibilitychange", onVis);
    window.addEventListener("pointermove", onMove);
    raf = requestAnimationFrame(draw);
    return () => {
      cancelAnimationFrame(raf);
      io.disconnect();
      document.removeEventListener("visibilitychange", onVis);
      window.removeEventListener("pointermove", onMove);
    };
  }, [size, interactive]);
  return <canvas ref={ref} className={className} style={{ width: size, height: size, display: "block" }} />;
}
