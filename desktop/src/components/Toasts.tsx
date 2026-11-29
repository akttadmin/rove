import { AnimatePresence, motion } from "motion/react";
import { useStore } from "../lib/store";
import { Icon } from "./Icon";

export function Toasts() {
  const toasts = useStore((s) => s.toasts);
  const dismiss = useStore((s) => s.dismiss);
  return (
    <div className="toasts">
      <AnimatePresence initial={false}>
        {toasts.map((t) => (
          <motion.div key={t.id} layout className="toast" initial={{ opacity: 0, x: 24, scale: 0.98 }} animate={{ opacity: 1, x: 0, scale: 1 }}
            exit={{ opacity: 0, x: 24 }} transition={{ type: "spring", stiffness: 420, damping: 34 }}>
            <span style={{ marginTop: 1, color: t.kind === "error" ? "var(--red)" : t.kind === "ok" ? "var(--green)" : "var(--accent)" }}>
              <Icon name={t.kind === "error" ? "x" : t.kind === "ok" ? "check" : "sparkles"} size={15} />
            </span>
            <div style={{ minWidth: 0 }}>
              <div className="t-title">{t.title}</div>
              {t.body && <div className="t-body">{t.body}</div>}
            </div>
            <button className="iconbtn" onClick={() => dismiss(t.id)} aria-label="Dismiss">
              <Icon name="x" size={13} />
            </button>
          </motion.div>
        ))}
      </AnimatePresence>
    </div>
  );
}
