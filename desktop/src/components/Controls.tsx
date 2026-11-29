import { AnimatePresence, motion } from "motion/react";
import { useEffect, useId, type ReactNode } from "react";
import { initials, tint } from "../lib/format";
import { Icon } from "./Icon";

export function Switch({ on, onChange, label }: { on: boolean; onChange: (v: boolean) => void; label?: string }) {
  return (
    <button className="switch" role="switch" aria-checked={on} aria-label={label} onClick={() => onChange(!on)}>
      <i />
    </button>
  );
}

export function Segmented<T extends string>({ value, options, onChange }: {
  value: T;
  options: { value: T; label: ReactNode }[];
  onChange: (v: T) => void;
}) {
  const id = useId();
  return (
    <div className="seg" role="tablist">
      {options.map((o) => (
        <button key={o.value} role="tab" aria-selected={o.value === value} onClick={() => onChange(o.value)}>
          {o.value === value && (
            <motion.span layoutId={`seg-${id}`} className="seg-pill" transition={{ type: "spring", stiffness: 520, damping: 40 }} />
          )}
          {o.label}
        </button>
      ))}
    </div>
  );
}

export function Check({ on, onClick, label }: { on: boolean; onClick?: () => void; label?: string }) {
  return (
    <span className={`check ${on ? "on" : ""}`} role="checkbox" aria-checked={on} aria-label={label} onClick={onClick}>
      <svg width="11" height="11" viewBox="0 0 20 20" fill="none" stroke="currentColor" strokeWidth={3} strokeLinecap="round" strokeLinejoin="round">
        <path d="m4.5 10.5 3.5 3.5 7.5-8" />
      </svg>
    </span>
  );
}

export function Range({ value, min, max, step = 1, onChange }: { value: number; min: number; max: number; step?: number; onChange: (v: number) => void }) {
  const p = ((value - min) / (max - min)) * 100;
  return (
    <input
      className="range"
      type="range"
      min={min}
      max={max}
      step={step}
      value={value}
      style={{ ["--p" as string]: `${p}%` }}
      onChange={(e) => onChange(Number(e.target.value))}
    />
  );
}

export function Modal({ open, onClose, title, subtitle, children, footer, width }: {
  open: boolean;
  onClose: () => void;
  title: ReactNode;
  subtitle?: ReactNode;
  children: ReactNode;
  footer?: ReactNode;
  width?: number;
}) {
  useEffect(() => {
    if (!open) return;
    const onKey = (e: KeyboardEvent) => e.key === "Escape" && onClose();
    window.addEventListener("keydown", onKey);
    return () => window.removeEventListener("keydown", onKey);
  }, [open, onClose]);
  return (
    <AnimatePresence>
      {open && (
        <motion.div className="scrim" initial={{ opacity: 0 }} animate={{ opacity: 1 }} exit={{ opacity: 0 }} transition={{ duration: 0.2 }}
          onMouseDown={(e) => e.target === e.currentTarget && onClose()}>
          <motion.div className="modal" style={width ? { width: `min(${width}px, 100%)` } : undefined}
            initial={{ opacity: 0, y: 18, scale: 0.98 }} animate={{ opacity: 1, y: 0, scale: 1 }} exit={{ opacity: 0, y: 10, scale: 0.98 }}
            transition={{ type: "spring", stiffness: 420, damping: 34 }}>
            <div className="modal-head">
              <h3>{title}</h3>
              {subtitle && <p>{subtitle}</p>}
            </div>
            <div className="modal-body">{children}</div>
            {footer && <div className="modal-foot">{footer}</div>}
          </motion.div>
        </motion.div>
      )}
    </AnimatePresence>
  );
}

export function Avatar({ src, name, size = 32, square = false, ring }: { src?: string | null; name: string; size?: number; square?: boolean; ring?: string }) {
  return (
    <span className={`avatar ${square ? "sq" : ""}`} style={{
      width: size, height: size, fontSize: size * 0.36, background: src ? "var(--raised)" : tint(name),
      boxShadow: ring ? `0 0 0 2px var(--bg-2), 0 0 0 3.5px ${ring}` : undefined,
    }}>
      {src ? <img src={src} alt="" draggable={false} /> : initials(name)}
    </span>
  );
}

const STATUS: Record<string, [string, string]> = {
  starting: ["warm", "starting"],
  "signing in": ["warm", "signing in"],
  joining: ["warm", "joining"],
  connecting: ["busy", "connecting"],
  loading: ["busy", "loading"],
  "in game": ["live", "in game"],
  sandbox: ["live", "sandbox"],
  leaving: ["warm", "leaving"],
  rejoining: ["busy", "rejoining"],
  ended: ["", "ended"],
  error: ["bad", "error"],
};

export function StatusDot({ status }: { status: string }) {
  const [cls] = STATUS[status] ?? ["", status];
  const pulsing = ["starting", "signing in", "joining", "connecting", "loading", "rejoining", "leaving"].includes(status);
  return <span className={`dot ${cls} ${pulsing ? "pulse" : ""}`} />;
}

export function StatusPill({ status }: { status: string }) {
  const [cls, label] = STATUS[status] ?? ["", status];
  const tone = cls === "live" ? "ok" : cls === "bad" ? "bad" : cls === "warm" ? "warn" : cls === "busy" ? "acc" : "";
  return (
    <span className={`pill ${tone}`}>
      <StatusDot status={status} />
      {label}
    </span>
  );
}

export function Empty({ icon, title, children, action }: { icon?: Parameters<typeof Icon>[0]["name"]; title: string; children?: ReactNode; action?: ReactNode }) {
  return (
    <div className="empty">
      <div>
        {icon && (
          <div style={{ display: "grid", placeItems: "center", marginBottom: 16 }}>
            <span style={{ width: 44, height: 44, borderRadius: 12, display: "grid", placeItems: "center", background: "var(--bg-3)", border: "1px solid var(--line-strong)", color: "var(--muted)" }}>
              <Icon name={icon} size={20} />
            </span>
          </div>
        )}
        <h3>{title}</h3>
        {children && <p>{children}</p>}
        {action && <div style={{ marginTop: 18 }}>{action}</div>}
      </div>
    </div>
  );
}
