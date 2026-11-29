import { AnimatePresence, motion } from "motion/react";
import { useState } from "react";
import { Icon } from "../components/Icon";
import { Rich } from "./Wizard";

const BROWSERS = {
  chrome: {
    label: "Chrome · Edge · Brave",
    steps: [
      "Open **roblox.com** and log in to the account.",
      "Press [⌥⌘I] to open the developer tools.",
      "Go to **Application**, then **Cookies** → **https://www.roblox.com**.",
      "Click **.ROBLOSECURITY** and copy everything in **Cookie Value**.",
    ],
  },
  firefox: {
    label: "Firefox",
    steps: [
      "Open **roblox.com** and log in to the account.",
      "Press [⌥⌘I] to open the developer tools.",
      "Go to **Storage**, then **Cookies** → **https://www.roblox.com**.",
      "Double-click the **Value** of **.ROBLOSECURITY**, then press [⌘A] and [⌘C].",
    ],
  },
  safari: {
    label: "Safari",
    steps: [
      "In Safari's **Settings → Advanced**, turn on **Show features for web developers**.",
      "Open **roblox.com**, log in, and press [⌥⌘I].",
      "Go to **Storage**, then **Cookies**.",
      "Find **.ROBLOSECURITY** and copy its **Value**.",
    ],
  },
} as const;

export function CookieHelp() {
  const [open, setOpen] = useState(false);
  const [browser, setBrowser] = useState<keyof typeof BROWSERS>("chrome");
  return (
    <div className={`td-help ${open ? "open" : ""}`} onClick={(e) => e.stopPropagation()}>
      <button className="td-help-toggle" onClick={() => setOpen(!open)}>
        <Icon name="chevronRight" size={13} /> How do I get it?
      </button>
      <AnimatePresence initial={false}>
        {open && (
          <motion.div initial={{ height: 0, opacity: 0 }} animate={{ height: "auto", opacity: 1 }} exit={{ height: 0, opacity: 0 }} style={{ overflow: "hidden" }}>
            <div className="td-help-tabs">
              {(Object.keys(BROWSERS) as (keyof typeof BROWSERS)[]).map((b) => (
                <button key={b} className={browser === b ? "on" : ""} onClick={() => setBrowser(b)}>{BROWSERS[b].label}</button>
              ))}
            </div>
            <ol className="td-help-steps">
              {BROWSERS[browser].steps.map((s) => <li key={s}><Rich text={s} /></li>)}
            </ol>
            <div className="td-help-warn">
              <Icon name="shield" size={13} />
              <span>This cookie is the key to your account. Only paste it into Rove, and never send it to anyone, even someone who says they're from Rove. Close that browser tab when you're done, but don't press <b>Log out</b>: logging out retires the cookie.</span>
            </div>
          </motion.div>
        )}
      </AnimatePresence>
    </div>
  );
}
