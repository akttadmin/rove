import { AnimatePresence, motion } from "motion/react";
import { useEffect, useRef, useState } from "react";
import mark from "../assets/mark.svg";
import { bytes, mb } from "../lib/format";
import { keys } from "../lib/platform";
import { accountLabel, live, useStore } from "../lib/store";
import type { Page } from "../lib/types";
import { Avatar, StatusDot } from "./Controls";
import { Icon } from "./Icon";
import { startTour } from "../tour/state";
import { WizardSprite } from "../tour/Wizard";

export const NAV: { page: Page; label: string; key: string }[] = [
  { page: "home", label: "home", key: "1" },
  { page: "accounts", label: "accounts", key: "2" },
  { page: "play", label: "play", key: "3" },
  { page: "servers", label: "servers", key: "4" },
  { page: "execute", label: "execute", key: "5" },
  { page: "monitor", label: "monitor", key: "6" },
  { page: "settings", label: "settings", key: "7" },
];

export function TopBar() {
  const page = useStore((s) => s.page);
  const go = useStore((s) => s.go);
  const instances = useStore((s) => s.instances);
  const stopAll = useStore((s) => s.stopAll);
  const setPalette = useStore((s) => s.setPalette);
  const running = instances.filter(live);
  return (
    <header className="topbar" data-tauri-drag-region>
      <div className="brand" data-tauri-drag-region>
        <img src={mark} alt="" draggable={false} />
        <span data-tauri-drag-region>rove</span>
      </div>
      <Island />
      <nav className="topnav">
        {NAV.map((n) => (
          <button key={n.page} data-tour={`nav-${n.page}`} aria-current={page === n.page ? "page" : undefined} onClick={() => go(n.page)} title={keys(`⌘${n.key}`)}>
            {n.label}
            {page === n.page && <motion.span layoutId="nav-underline" className="underline" transition={{ type: "spring", stiffness: 480, damping: 38 }} />}
          </button>
        ))}
      </nav>
      <div className="top-actions">
        <button className="wizard-btn" onClick={startTour} title="Replay the setup wizard" aria-label="Replay the setup wizard">
          <WizardSprite pose="idle" scale={0.5} />
        </button>
        <button className="kbd-hint" data-tour="palette-hint" onClick={() => setPalette(true)} title="Command menu">
          {keys("⌘K")}
        </button>
        {running.length > 0 ? (
          <button className="topbar-cta danger" onClick={stopAll}>
            <Icon name="stop" size={13} /> stop all
          </button>
        ) : (
          <button className="topbar-cta" onClick={() => go("play")}>
            launch <Icon name="arrowUpRight" size={13} />
          </button>
        )}
      </div>
    </header>
  );
}

function Island() {
  const instances = useStore((s) => s.instances);
  const batch = useStore((s) => s.batch);
  const accounts = useStore((s) => s.accounts);
  const avatars = useStore((s) => s.avatars);
  const go = useStore((s) => s.go);
  const [open, setOpen] = useState(false);
  const timer = useRef<number | undefined>(undefined);
  const running = instances.filter(live);
  const total = running.reduce((sum, i) => sum + i.rss, 0);
  const inGame = running.filter((i) => i.status === "in game" || i.status === "sandbox").length;
  useEffect(() => () => window.clearTimeout(timer.current), []);
  const enter = () => {
    window.clearTimeout(timer.current);
    if (running.length) setOpen(true);
  };
  const leave = () => {
    timer.current = window.setTimeout(() => setOpen(false), 180);
  };
  return (
    <div className="island-wrap" data-tour="island" onMouseEnter={enter} onMouseLeave={leave}>
      <motion.div layout className="island" transition={{ type: "spring", stiffness: 420, damping: 36 }} onClick={() => go("home")} role="button">
        <AnimatePresence mode="popLayout" initial={false}>
          {batch && !batch.done ? (
            <motion.span key="batch" className="island-batch" initial={{ opacity: 0, y: 6 }} animate={{ opacity: 1, y: 0 }} exit={{ opacity: 0, y: -6 }}>
              <span className="dot busy pulse" />
              <span>
                launching <b>{batch.launched}</b>/{batch.total}
              </span>
              <span className="island-bar">
                <i style={{ width: `${(batch.launched / Math.max(1, batch.total)) * 100}%` }} />
              </span>
              {batch.current && <span className="faint ellipsis" style={{ maxWidth: 110 }}>{batch.current}</span>}
            </motion.span>
          ) : running.length ? (
            <motion.span key="live" className="row" style={{ gap: 10 }} initial={{ opacity: 0, y: 6 }} animate={{ opacity: 1, y: 0 }} exit={{ opacity: 0, y: -6 }}>
              <span className={`dot ${inGame ? "live" : "busy pulse"}`} />
              <span>
                <b>{running.length}</b> {running.length === 1 ? "client" : "clients"}
              </span>
              <span className="sep" />
              <span className="island-mem">
                <b className="num">{mb(total)}</b> MB
              </span>
            </motion.span>
          ) : (
            <motion.span key="idle" className="row" style={{ gap: 9 }} initial={{ opacity: 0, y: 6 }} animate={{ opacity: 1, y: 0 }} exit={{ opacity: 0, y: -6 }}>
              <span className="dot" />
              <span>no clients running</span>
            </motion.span>
          )}
        </AnimatePresence>
      </motion.div>
      <AnimatePresence>
        {open && running.length > 0 && (
          <motion.div className="island-panel" initial={{ opacity: 0, y: -6, scale: 0.98 }} animate={{ opacity: 1, y: 0, scale: 1 }} exit={{ opacity: 0, y: -6, scale: 0.98 }}
            transition={{ duration: 0.18 }}>
            <div className="row" style={{ padding: "6px 8px 8px", justifyContent: "space-between" }}>
              <span className="label">running</span>
              <span className="label">{bytes(total)}</span>
            </div>
            {running.slice(0, 8).map((i) => {
              const acc = accounts.find((a) => a.id === i.account_id);
              return (
                <div key={i.id} className="island-row">
                  <Avatar src={acc ? avatars[acc.user_id] : null} name={i.sandbox ? "sb" : accountLabel(acc) || i.label} size={26} />
                  <div style={{ minWidth: 0 }}>
                    <div className="name">{i.sandbox ? "Local sandbox" : i.display_name ?? i.label}</div>
                    <div className="meta">{i.game_name ?? (i.place_id ? `place ${i.place_id}` : "")}</div>
                  </div>
                  <div className="row" style={{ gap: 8 }}>
                    <span className="mono faint" style={{ fontSize: 11.5 }}>{mb(i.rss)} MB</span>
                    <StatusDot status={i.status} />
                  </div>
                </div>
              );
            })}
          </motion.div>
        )}
      </AnimatePresence>
    </div>
  );
}
