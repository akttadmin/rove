import { AnimatePresence, motion } from "motion/react";
import { useEffect } from "react";
import { Cursor } from "./components/Cursor";
import { Palette } from "./components/Palette";
import { Toasts } from "./components/Toasts";
import { NAV, TopBar } from "./components/TopBar";
import { modKey } from "./lib/platform";
import { useStore } from "./lib/store";
import { Accounts } from "./pages/Accounts";
import { Execute } from "./pages/Execute";
import { Home } from "./pages/Home";
import { Monitor } from "./pages/Monitor";
import { Play } from "./pages/Play";
import { Servers } from "./pages/Servers";
import { Settings } from "./pages/Settings";
import { Tour } from "./tour/Tour";

const PAGES = { home: Home, accounts: Accounts, play: Play, servers: Servers, execute: Execute, monitor: Monitor, settings: Settings };

export function App() {
  const page = useStore((s) => s.page);
  const settings = useStore((s) => s.settings);
  const init = useStore((s) => s.init);
  const go = useStore((s) => s.go);
  const setPalette = useStore((s) => s.setPalette);

  useEffect(() => {
    void init();
  }, [init]);

  useEffect(() => {
    const onKey = (e: KeyboardEvent) => {
      if (!modKey(e)) return;
      if (e.key.toLowerCase() === "k") {
        e.preventDefault();
        setPalette(!useStore.getState().palette);
        return;
      }
      const nav = NAV.find((n) => n.key === e.key);
      if (nav) {
        e.preventDefault();
        go(nav.page);
      }
    };
    window.addEventListener("keydown", onKey);
    return () => window.removeEventListener("keydown", onKey);
  }, [go, setPalette]);

  const Page = PAGES[page];
  const reduced = settings?.appearance.reduced_motion;
  return (
    <div className="app">
      <TopBar />
      <main className="page-scroll">
        <AnimatePresence mode="wait" initial={false}>
          <motion.div
            key={page}
            style={{ height: page === "execute" ? "100%" : undefined }}
            // No filter here: a lingering `filter` keeps the whole page in its
            // own GPU layer. Transforms are cleared once the entrance ends.
            initial={reduced ? { opacity: 0 } : { opacity: 0, y: 10 }}
            animate={{ opacity: 1, y: 0, transitionEnd: { transform: "none" } }}
            exit={reduced ? { opacity: 0 } : { opacity: 0, y: -6 }}
            transition={{ duration: 0.26, ease: [0.16, 1, 0.3, 1] }}
          >
            {settings ? <Page /> : <Boot />}
          </motion.div>
        </AnimatePresence>
      </main>
      <Palette />
      <Toasts />
      <Tour />
      {settings?.appearance.cursor !== false && <Cursor />}
    </div>
  );
}

function Boot() {
  return (
    <div className="page" style={{ display: "grid", placeItems: "center", minHeight: "70vh" }}>
      <span className="label">starting rove…</span>
    </div>
  );
}
