// Canvas effects for the finale: the wand charging, a purple bolt flying at
// the viewer, and the hit. Particles are drawn on a low-resolution canvas and
// scaled up without smoothing so they match the wizard's pixel art; glows are
// drawn smooth on top.
const PX = 3;
const COLORS = ["#ffffff", "#f1e8ff", "#d9c2ff", "#c092ff", "#aa72ff", "#8a55e6"];

interface Particle {
  x: number;
  y: number;
  vx: number;
  vy: number;
  age: number;
  life: number;
  size: number;
  color: string;
  gravity: number;
  // Particles drawn in towards the wand while charging.
  sx?: number;
  sy?: number;
  tx?: number;
  ty?: number;
  twinkle?: number;
}

interface Ring { x: number; y: number; r: number; v: number; a: number; delay: number }
interface Crack { pts: [number, number][]; born: number }

type Point = { x: number; y: number };

export class ShotFx {
  private canvas: HTMLCanvasElement;
  private ctx: CanvasRenderingContext2D;
  private low = document.createElement("canvas");
  private lctx: CanvasRenderingContext2D;
  private frameId = 0;
  private particles: Particle[] = [];
  private rings: Ring[] = [];
  private cracks: Crack[] = [];
  private w = 0;
  private h = 0;
  private charge: { at: Point; from: number; until: number } | null = null;
  private orb: { from: Point; to: Point; start: number; dur: number; onImpact: () => void } | null = null;
  private impactGlow: { at: Point; start: number } | null = null;
  private motes = false;

  constructor(canvas: HTMLCanvasElement) {
    this.canvas = canvas;
    this.ctx = canvas.getContext("2d")!;
    this.lctx = this.low.getContext("2d")!;
    this.resize();
    window.addEventListener("resize", this.resize);
    this.frameId = requestAnimationFrame(this.frame);
  }

  destroy() {
    cancelAnimationFrame(this.frameId);
    window.removeEventListener("resize", this.resize);
  }

  private resize = () => {
    const dpr = Math.min(2, window.devicePixelRatio || 1);
    this.w = window.innerWidth;
    this.h = window.innerHeight;
    this.canvas.width = Math.round(this.w * dpr);
    this.canvas.height = Math.round(this.h * dpr);
    this.ctx.setTransform(dpr, 0, 0, dpr, 0, 0);
    this.low.width = Math.ceil(this.w / PX);
    this.low.height = Math.ceil(this.h / PX);
  };

  startCharge(at: Point, ms: number) {
    const now = performance.now();
    this.charge = { at, from: now, until: now + ms };
  }

  fire(from: Point, to: Point, ms: number, onImpact: () => void) {
    this.charge = null;
    this.orb = { from, to, start: performance.now(), dur: ms, onImpact };
    // Recoil sparks at the wand.
    for (let i = 0; i < 26; i++) this.spark(from.x, from.y, 1 + Math.random() * 5, Math.random() * Math.PI * 2, 18 + Math.random() * 18);
  }

  ambient() {
    this.motes = true;
  }

  private spark(x: number, y: number, speed: number, angle: number, life: number, size = 1 + Math.round(Math.random() * 2), gravity = 0) {
    this.particles.push({
      x, y, vx: Math.cos(angle) * speed, vy: Math.sin(angle) * speed, age: 0, life, size,
      color: COLORS[Math.floor(Math.random() * COLORS.length)], gravity,
    });
  }

  private impact(at: Point) {
    for (let i = 0; i < 190; i++) {
      const angle = Math.random() * Math.PI * 2;
      this.spark(at.x, at.y, 3 + Math.random() * 15, angle, 50 + Math.random() * 70, 1 + Math.round(Math.random() * 2.4), 0.16);
    }
    [24, 16, 10].forEach((v, i) => this.rings.push({ x: at.x, y: at.y, r: 8, v, a: 1, delay: i * 5 }));
    const reach = Math.hypot(this.w, this.h) * 0.42;
    for (let i = 0; i < 11; i++) {
      let angle = (i / 11) * Math.PI * 2 + Math.random() * 0.4;
      let x = at.x;
      let y = at.y;
      const pts: [number, number][] = [[x, y]];
      let length = 0;
      while (length < reach * (0.45 + Math.random() * 0.55)) {
        const step = 22 + Math.random() * 46;
        angle += (Math.random() - 0.5) * 0.7;
        x += Math.cos(angle) * step;
        y += Math.sin(angle) * step;
        length += step;
        pts.push([x, y]);
      }
      this.cracks.push({ pts, born: performance.now() });
    }
    this.impactGlow = { at, start: performance.now() };
  }

  private frame = (now: number) => {
    const { ctx, lctx, w, h } = this;
    lctx.clearRect(0, 0, this.low.width, this.low.height);
    ctx.clearRect(0, 0, w, h);
    const glows: [number, number, number, number][] = [];

    // Charging: motes pulled into the wand tip, a growing glow.
    if (this.charge) {
      const { at, from, until } = this.charge;
      const p = Math.min(1, (now - from) / (until - from));
      for (let i = 0; i < 2 + p * 5; i++) {
        const angle = Math.random() * Math.PI * 2;
        const d = 60 + Math.random() * 140 * (1 - p * 0.4);
        const sx = at.x + Math.cos(angle) * d;
        const sy = at.y + Math.sin(angle) * d;
        this.particles.push({ x: sx, y: sy, vx: 0, vy: 0, age: 0, life: 20 + Math.random() * 16, size: 1 + Math.round(Math.random()), color: COLORS[1 + Math.floor(Math.random() * 4)], gravity: 0, sx, sy, tx: at.x, ty: at.y });
      }
      glows.push([at.x, at.y, 14 + p * 40 + Math.sin(now / 40) * 4, 0.55 + p * 0.4]);
      this.star(at.x, at.y, 1 + Math.round(p * 2), 1);
    }

    // The bolt: accelerates towards the viewer and swells to fill the screen.
    if (this.orb) {
      const { from, to, start, dur } = this.orb;
      const t = Math.min(1, (now - start) / dur);
      // Coming at the camera: it reaches the aim point early, then its
      // apparent size explodes as the distance to the viewer runs out.
      const e = 1 - Math.pow(1 - t, 2.4);
      const x = from.x + (to.x - from.x) * e;
      const y = from.y + (to.y - from.y) * e - Math.sin(Math.PI * e) * 60;
      const size = Math.min(Math.hypot(w, h) * 1.6, 12 / Math.pow(1 - 0.97 * t, 1.6));
      glows.push([x, y, size * 1.5, 0.95]);
      this.star(x, y, Math.max(1, Math.round(size / PX / 12)), 1);
      for (let i = 0; i < 5; i++) {
        const angle = Math.random() * Math.PI * 2;
        this.spark(x + Math.cos(angle) * size * 0.3, y + Math.sin(angle) * size * 0.3, 0.4 + Math.random() * 1.6, angle, 14 + Math.random() * 16);
      }
      if (t >= 1) {
        const done = this.orb.onImpact;
        this.orb = null;
        this.impact(to);
        done();
      }
    }

    if (this.impactGlow) {
      const k = (now - this.impactGlow.start) / 900;
      if (k >= 1) this.impactGlow = null;
      else glows.push([this.impactGlow.at.x, this.impactGlow.at.y, 120 + k * 520, (1 - k) * 0.9]);
    }

    if (this.motes && Math.random() < 0.5) {
      this.particles.push({
        x: Math.random() * w, y: h + 6, vx: (Math.random() - 0.5) * 0.25, vy: -0.35 - Math.random() * 0.8, age: 0, life: 260 + Math.random() * 260,
        size: 1 + Math.round(Math.random()), color: COLORS[1 + Math.floor(Math.random() * 5)], gravity: 0, twinkle: Math.random() * 6,
      });
    }

    // Particles.
    const keep: Particle[] = [];
    for (const p of this.particles) {
      p.age += 1;
      if (p.age > p.life) continue;
      const k = p.age / p.life;
      if (p.tx !== undefined && p.sx !== undefined && p.sy !== undefined && p.ty !== undefined) {
        const q = k * k;
        p.x = p.sx + (p.tx - p.sx) * q;
        p.y = p.sy + (p.ty - p.sy) * q;
      } else {
        p.vy += p.gravity;
        p.vx *= 0.985;
        p.vy *= 0.985;
        p.x += p.vx;
        p.y += p.vy;
      }
      let alpha = p.twinkle !== undefined ? 0.35 + 0.65 * Math.abs(Math.sin(p.age / 18 + p.twinkle)) : 1 - k * k;
      if (p.twinkle !== undefined && k > 0.8) alpha *= (1 - k) / 0.2;
      lctx.globalAlpha = Math.max(0, alpha);
      lctx.fillStyle = p.color;
      lctx.fillRect(Math.round(p.x / PX), Math.round(p.y / PX), p.size, p.size);
      keep.push(p);
    }
    this.particles = keep;
    lctx.globalAlpha = 1;

    // Shockwave rings.
    this.rings = this.rings.filter((r) => {
      if (r.delay-- > 0) return true;
      r.r += r.v;
      r.v *= 0.96;
      r.a -= 0.022;
      if (r.a <= 0) return false;
      lctx.globalAlpha = r.a;
      lctx.fillStyle = r.v > 14 ? "#ffffff" : "#c092ff";
      const n = Math.min(520, Math.ceil((2 * Math.PI * r.r) / PX));
      for (let i = 0; i < n; i++) {
        const a = (i / n) * Math.PI * 2;
        lctx.fillRect(Math.round((r.x + Math.cos(a) * r.r) / PX), Math.round((r.y + Math.sin(a) * r.r) / PX), 1, 1);
      }
      return true;
    });
    lctx.globalAlpha = 1;

    // Cracks of light from the hit.
    this.cracks = this.cracks.filter((c) => {
      const k = (now - c.born) / 1100;
      if (k >= 1) return false;
      const grow = Math.min(1, k * 5);
      lctx.globalAlpha = 1 - k;
      lctx.fillStyle = k < 0.2 ? "#ffffff" : "#d9c2ff";
      const upto = Math.max(1, Math.floor((c.pts.length - 1) * grow));
      for (let i = 0; i < upto; i++) this.line(c.pts[i], c.pts[i + 1]);
      return true;
    });
    lctx.globalAlpha = 1;

    // Composite: pixel layer scaled up crisp, glows added smooth on top.
    ctx.imageSmoothingEnabled = false;
    ctx.drawImage(this.low, 0, 0, this.low.width * PX, this.low.height * PX);
    ctx.globalCompositeOperation = "lighter";
    for (const [x, y, r, a] of glows) {
      const g = ctx.createRadialGradient(x, y, 0, x, y, Math.max(1, r));
      g.addColorStop(0, `rgba(236, 222, 255, ${a})`);
      g.addColorStop(0.22, `rgba(184, 132, 255, ${a * 0.75})`);
      g.addColorStop(0.6, `rgba(132, 72, 240, ${a * 0.28})`);
      g.addColorStop(1, "rgba(120, 60, 230, 0)");
      ctx.fillStyle = g;
      ctx.fillRect(x - r, y - r, r * 2, r * 2);
    }
    ctx.globalCompositeOperation = "source-over";
    this.frameId = requestAnimationFrame(this.frame);
  };

  /** A four-point pixel star like the one on the wizard's wand. */
  private star(x: number, y: number, u: number, alpha: number) {
    const l = this.lctx;
    const cx = Math.round(x / PX);
    const cy = Math.round(y / PX);
    l.globalAlpha = alpha;
    l.fillStyle = "#aa72ff";
    l.fillRect(cx - u * 4, cy - u / 2, u * 9, u);
    l.fillRect(cx - u / 2, cy - u * 4, u, u * 9);
    l.fillStyle = "#d9c2ff";
    l.fillRect(cx - u * 2.5, cy - u, u * 6, u * 2);
    l.fillRect(cx - u, cy - u * 2.5, u * 2, u * 6);
    l.fillStyle = "#ffffff";
    l.fillRect(cx - u, cy - u, u * 2, u * 2);
    l.globalAlpha = 1;
  }

  private line([x0, y0]: [number, number], [x1, y1]: [number, number]) {
    const steps = Math.ceil(Math.hypot(x1 - x0, y1 - y0) / PX);
    for (let i = 0; i <= steps; i++) {
      const t = i / Math.max(1, steps);
      this.lctx.fillRect(Math.round((x0 + (x1 - x0) * t) / PX), Math.round((y0 + (y1 - y0) * t) / PX), 1, 1);
    }
  }
}
