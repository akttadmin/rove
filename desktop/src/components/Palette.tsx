import { AnimatePresence, motion } from "motion/react";
import { useEffect, useMemo, useRef, useState } from "react";
import { keys } from "../lib/platform";
import { accountLabel, live, useStore } from "../lib/store";
import type { Page } from "../lib/types";
import { Icon, type IconName } from "./Icon";
import { NAV } from "./TopBar";
import { startTour } from "../tour/state";

interface Item {
  id: string;
  group: string;
  label: string;
  hint?: string;
  icon: IconName;
  run: () => void;
}

const PAGE_ICONS: Record<Page, IconName> = {
  home: "home", accounts: "users", play: "play", servers: "servers", execute: "code", monitor: "activity", settings: "settings",
};

export function Palette() {
  const open = useStore((s) => s.palette);
  const setPalette = useStore((s) => s.setPalette);
  const go = useStore((s) => s.go);
  const instances = useStore((s) => s.instances);
  const accounts = useStore((s) => s.accounts);
  const saved = useStore((s) => s.saved);
  const stopAll = useStore((s) => s.stopAll);
  const openGame = useStore((s) => s.openGame);
  const launch = useStore((s) => s.launch);
  const settings = useStore((s) => s.settings);
  const [query, setQuery] = useState("");
  const [active, setActive] = useState(0);
  const input = useRef<HTMLInputElement>(null);

  useEffect(() => {
    if (open) {
      setQuery("");
      setActive(0);
      setTimeout(() => input.current?.focus(), 20);
    }
  }, [open]);

  const items = useMemo<Item[]>(() => {
    const list: Item[] = [
      ...NAV.map((n) => ({ id: `go-${n.page}`, group: "Go to", label: n.label, hint: keys(`⌘${n.key}`), icon: PAGE_ICONS[n.page], run: () => go(n.page) })),
      {
        id: "sandbox", group: "Actions", label: "Open a local sandbox client", icon: "sandbox", run: () => {
          if (!settings) return;
          const l = settings.launch;
          void launch({ accounts: [], sandbox: 1, target: {}, server_mode: "any", stagger_seconds: 0,
            options: { lightweight: l.lightweight, physics: l.physics, lua_memory_mib: l.lua_memory_mib, minutes: l.minutes, endless: l.endless, auto_rejoin: false } });
          go("execute");
        },
      },
      { id: "add-account", group: "Actions", label: "Add accounts", icon: "plus", run: () => { go("accounts"); window.dispatchEvent(new CustomEvent("rove:add-account")); } },
      { id: "tour", group: "Actions", label: "Start the setup tour", icon: "sparkles", run: () => startTour() },
      { id: "new-script", group: "Actions", label: "New script", icon: "file", run: () => { go("execute"); window.dispatchEvent(new CustomEvent("rove:new-script")); } },
    ];
    if (instances.some(live)) list.push({ id: "stop-all", group: "Actions", label: "Stop every client", icon: "stop", run: () => void stopAll() });
    const games = [...saved.favorites, ...saved.recents].filter((g, i, all) => all.findIndex((o) => o.place_id === g.place_id) === i);
    for (const g of games.slice(0, 8)) {
      list.push({ id: `game-${g.place_id}`, group: "Games", label: g.name, hint: String(g.place_id), icon: "play", run: () => { void openGame(g.place_id); go("play"); } });
    }
    for (const a of accounts.slice(0, 12)) {
      list.push({ id: `acc-${a.id}`, group: "Accounts", label: accountLabel(a), hint: `@${a.name}`, icon: "users", run: () => go("accounts") });
    }
    return list;
  }, [instances, accounts, saved, settings, go, launch, stopAll, openGame]);

  const shown = items.filter((i) => !query || `${i.label} ${i.hint ?? ""} ${i.group}`.toLowerCase().includes(query.toLowerCase()));
  const pick = (i: Item) => {
    setPalette(false);
    i.run();
  };

  return (
    <AnimatePresence>
      {open && (
        <motion.div className="scrim" initial={{ opacity: 0 }} animate={{ opacity: 1 }} exit={{ opacity: 0 }} transition={{ duration: 0.15 }}
          onMouseDown={(e) => e.target === e.currentTarget && setPalette(false)}>
          <motion.div className="palette" initial={{ opacity: 0, y: -10, scale: 0.98 }} animate={{ opacity: 1, y: 0, scale: 1 }} exit={{ opacity: 0, y: -6 }}
            transition={{ type: "spring", stiffness: 460, damping: 36 }}>
            <input
              ref={input}
              value={query}
              placeholder="Jump to a page, game, account or action…"
              onChange={(e) => { setQuery(e.target.value); setActive(0); }}
              onKeyDown={(e) => {
                if (e.key === "Escape") setPalette(false);
                if (e.key === "ArrowDown") { e.preventDefault(); setActive((a) => Math.min(shown.length - 1, a + 1)); }
                if (e.key === "ArrowUp") { e.preventDefault(); setActive((a) => Math.max(0, a - 1)); }
                if (e.key === "Enter" && shown[active]) pick(shown[active]);
              }}
            />
            <div className="palette-list">
              {shown.length === 0 && <div className="faint" style={{ padding: 16 }}>Nothing matches “{query}”.</div>}
              {shown.map((item, index) => (
                <div key={item.id}>
                  {(index === 0 || shown[index - 1].group !== item.group) && <div className="palette-group label">{item.group}</div>}
                  <button className={`palette-item ${index === active ? "active" : ""}`} onMouseEnter={() => setActive(index)} onClick={() => pick(item)}>
                    <Icon name={item.icon} size={16} />
                    <span className="ellipsis">{item.label}</span>
                    {item.hint && <span className="hint">{item.hint}</span>}
                  </button>
                </div>
              ))}
            </div>
          </motion.div>
        </motion.div>
      )}
    </AnimatePresence>
  );
}
