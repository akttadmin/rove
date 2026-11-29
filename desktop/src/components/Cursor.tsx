import { useEffect, useRef } from "react";

// rove.wtf's circle cursor: a dot that tracks exactly and a ring that eases
// behind it. The native cursor stays (this is an app), the ring fades out over
// text fields and the code editor, and grows over anything clickable.
export function Cursor() {
  const dot = useRef<HTMLDivElement>(null);
  const ring = useRef<HTMLDivElement>(null);
  useEffect(() => {
    let x = -100, y = -100, rx = -100, ry = -100;
    let raf = 0;
    let running = false;
    const loop = () => {
      rx += (x - rx) * 0.2;
      ry += (y - ry) * 0.2;
      if (ring.current) ring.current.style.transform = `translate3d(${rx}px, ${ry}px, 0)`;
      if (Math.abs(x - rx) > 0.1 || Math.abs(y - ry) > 0.1) raf = requestAnimationFrame(loop);
      else running = false;
    };
    const move = (e: PointerEvent) => {
      x = e.clientX;
      y = e.clientY;
      if (dot.current) dot.current.style.transform = `translate3d(${x}px, ${y}px, 0)`;
      const target = e.target as Element | null;
      const text = target?.closest("input, textarea, .monaco-editor, [data-native-cursor]");
      const active = !text && target?.closest("button, a, [role=button], [role=tab], [role=switch], [role=checkbox], .clickable");
      dot.current?.classList.toggle("hide", !!text);
      ring.current?.classList.toggle("hide", !!text);
      ring.current?.classList.toggle("active", !!active);
      if (!running) {
        running = true;
        raf = requestAnimationFrame(loop);
      }
    };
    const down = () => ring.current?.classList.add("down");
    const up = () => ring.current?.classList.remove("down");
    const out = () => {
      dot.current?.classList.add("hide");
      ring.current?.classList.add("hide");
    };
    window.addEventListener("pointermove", move, { passive: true });
    window.addEventListener("pointerdown", down);
    window.addEventListener("pointerup", up);
    document.addEventListener("mouseleave", out);
    return () => {
      cancelAnimationFrame(raf);
      window.removeEventListener("pointermove", move);
      window.removeEventListener("pointerdown", down);
      window.removeEventListener("pointerup", up);
      document.removeEventListener("mouseleave", out);
    };
  }, []);
  return (
    <>
      <div ref={ring} className="cursor-ring hide" />
      <div ref={dot} className="cursor-dot hide" />
    </>
  );
}
