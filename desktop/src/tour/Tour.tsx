import { AnimatePresence, motion } from "motion/react";
import { useEffect, useRef, useState, type ReactNode } from "react";
import { Switch } from "../components/Controls";
import { Icon, type IconName } from "../components/Icon";
import { IS_MAC } from "../lib/platform";
import { accountLabel, useStore } from "../lib/store";
import type { Accent } from "../lib/types";
import { Coach, MusicToggle, VoiceToggle } from "./Coach";
import { music, playSfx } from "../lib/sound";
import type { VoiceId } from "./lines";
import { hush, say as speak } from "./voice";
import { Finale, PixelStar } from "./Finale";
import { unlockAudio } from "./sfx";
import { savedProgress, useTour, type Stage, type Track } from "./state";
import { stepsFor } from "./steps";
import { Rich, useTyped, WizardSprite, type Pose } from "./Wizard";

let offered = false;

export function Tour() {
  const stage = useTour((s) => s.stage);
  const setTour = useTour((s) => s.set);
  const settings = useStore((s) => s.settings);
  const saveSettings = useStore((s) => s.saveSettings);

  // Ask on the first launch (and on every launch until finished or skipped).
  useEffect(() => {
    if (!settings || offered) return;
    offered = true;
    if (!settings.onboarding?.completed && !settings.onboarding?.skipped) setTour({ stage: "welcome" });
  }, [settings, setTour]);

  useEffect(() => {
    if (stage === "off") {
      hush();
      return;
    }
    window.addEventListener("pointerdown", unlockAudio);
    window.addEventListener("keydown", unlockAudio);
    return () => {
      window.removeEventListener("pointerdown", unlockAudio);
      window.removeEventListener("keydown", unlockAudio);
    };
  }, [stage]);

  const skip = () => {
    setTour({ stage: "off" });
    void saveSettings({ onboarding: { skipped: true } });
  };
  const finish = () => {
    setTour({ stage: "off", facts: {} });
    void saveSettings({ onboarding: { completed: true, skipped: false } });
  };

  const fullscreen = stage === "welcome" || stage === "explain" || stage === "setup" || stage === "path";

  // Music while the tour is open; a whoosh between its full-screen screens.
  const lastStage = useRef<Stage>("off");
  useEffect(() => {
    const from = lastStage.current;
    lastStage.current = stage;
    if (stage === "off") {
      music.stop();
      return;
    }
    if (stage !== "finale") music.start("wizard-theme");
    if (stage === "welcome") playSfx("appear");
    else if (from !== "off" && from !== stage && stage !== "coach" && stage !== "finale") playSfx("whoosh");
  }, [stage]);
  return (
    <>
      <AnimatePresence>
        {fullscreen && (
          <motion.div key="stage" className="tour-stage" initial={{ opacity: 0 }} animate={{ opacity: 1 }} exit={{ opacity: 0, transition: { duration: 0.45 } }}>
            <div className="ts-drag" data-tauri-drag-region />
            <RuneCircle />
            <Motes />
            <AnimatePresence mode="wait">
              <motion.div key={stage} className="ts-scene" initial={{ opacity: 0, y: 16 }} animate={{ opacity: 1, y: 0 }} exit={{ opacity: 0, y: -12 }} transition={{ duration: 0.4, ease: [0.16, 1, 0.3, 1] }}>
                {stage === "welcome" && <Welcome onSkip={skip} />}
                {stage === "explain" && <Explain />}
                {stage === "setup" && <Setup />}
                {stage === "path" && <PathChoice />}
              </motion.div>
            </AnimatePresence>
            <Progress stage={stage} />
            <div className="ts-voice"><MusicToggle className="iconbtn" /><VoiceToggle className="iconbtn" /></div>
          </motion.div>
        )}
      </AnimatePresence>
      {stage === "coach" && <Coach onFinish={() => setTour({ stage: "finale" })} onExit={skip} />}
      <AnimatePresence>{stage === "finale" && <Finale key="finale" onDone={finish} />}</AnimatePresence>
    </>
  );
}

// ---------- shared pieces ----------

function Progress({ stage }: { stage: Stage }) {
  const order: Stage[] = ["welcome", "explain", "setup", "path"];
  const at = order.indexOf(stage);
  return (
    <div className="ts-progress" aria-hidden>
      {order.map((s, i) => <span key={s} className={i < at ? "done" : i === at ? "on" : ""} />)}
    </div>
  );
}

function Speaker({ pose, text, voice, now = false, scale = 1.9, children }: {
  pose?: Pose; text: string; voice?: VoiceId; now?: boolean; scale?: number; children?: ReactNode;
}) {
  const typed = useTyped(text);
  // `now`: this screen was opened on purpose, so its line replaces the last one.
  useEffect(() => {
    if (voice) speak(voice, { now });
  }, [voice]); // eslint-disable-line react-hooks/exhaustive-deps
  const shown: Pose = !typed.done ? "talking" : pose ?? "idle";
  return (
    <div className="ts-speaker">
      <div className="ts-wizard">
        <WizardSprite pose={shown} scale={scale} />
        <div className="ts-platform" />
      </div>
      <div className="ts-bubble" onClick={typed.finish}>
        <span className="ts-name label">rove wizard</span>
        <p><Rich text={text} count={typed.count} />{!typed.done && <span className="td-caret" />}</p>
        {children}
      </div>
    </div>
  );
}

function RuneCircle() {
  const glyphs = "ᚱᛟᚹᛖ✦ᛚᚢᚨᚢ✦ᚲᛚᛁᛖᚾᛏ✦";
  return (
    <svg className="ts-runes" viewBox="0 0 600 600" aria-hidden>
      <circle cx="300" cy="300" r="290" fill="none" stroke="currentColor" strokeWidth="1" strokeDasharray="2 8" />
      <circle cx="300" cy="300" r="250" fill="none" stroke="currentColor" strokeWidth="1.2" />
      <circle cx="300" cy="300" r="214" fill="none" stroke="currentColor" strokeWidth=".8" strokeDasharray="12 6" />
      {[...glyphs].map((g, i, all) => {
        const a = (i / all.length) * Math.PI * 2;
        return <text key={i} x={300 + Math.cos(a) * 232} y={300 + Math.sin(a) * 232} fontSize="20" textAnchor="middle" dominantBaseline="central" fill="currentColor" transform={`rotate(${(a * 180) / Math.PI + 90} ${300 + Math.cos(a) * 232} ${300 + Math.sin(a) * 232})`}>{g}</text>;
      })}
      <polygon points="300,60 508,420 92,420" fill="none" stroke="currentColor" strokeWidth=".8" />
      <polygon points="300,540 92,180 508,180" fill="none" stroke="currentColor" strokeWidth=".8" />
    </svg>
  );
}

function Motes() {
  const motes = useRef(Array.from({ length: 16 }, () => ({
    left: Math.random() * 100, delay: -Math.random() * 14, dur: 9 + Math.random() * 10, size: 2 + Math.round(Math.random() * 3), drift: (Math.random() - 0.5) * 60,
  })));
  return (
    <div className="ts-motes" aria-hidden>
      {motes.current.map((m, i) => (
        <i key={i} style={{ left: `${m.left}%`, width: m.size, height: m.size, animationDelay: `${m.delay}s`, animationDuration: `${m.dur}s`, ["--drift" as string]: `${m.drift}px` }} />
      ))}
    </div>
  );
}

// ---------- welcome ----------

function Welcome({ onSkip }: { onSkip: () => void }) {
  const setTour = useTour((s) => s.set);
  const saved = savedProgress();
  const steps = saved ? stepsFor(saved.track) : [];
  return (
    <div className="ts-welcome">
      <Speaker pose="idle" scale={2.1} voice="welcome" now text={"Hi! I'm the **Rove wizard**. Rove plays Roblox without the Roblox app: each client is tiny, and you can run Luau in all of them at once.\n\nWant me to set you up? It takes about two minutes, and you'll do every step yourself."}>
        <div className="ts-actions">
          <button className="btn primary lg ts-go" onClick={() => setTour({ stage: "explain" })}>
            let's go
          </button>
          {saved && saved.step < steps.length && (
            <button className="btn lg" onClick={() => setTour({ stage: "coach", track: saved.track, step: saved.step, facts: saved.facts, minimized: false })}>
              continue from step {saved.step + 1} of {steps.length}
            </button>
          )}
          <button className="btn ghost lg" onClick={onSkip}>skip the tour</button>
        </div>
        <div className="ts-fine mono">≈ 2 min · you can replay it from Settings any time</div>
      </Speaker>
    </div>
  );
}

// ---------- how Rove works: four runes to flip ----------

const RUNES: { icon: IconName; title: string; text: string; say: string }[] = [
  { icon: "users", title: "accounts", text: "Your Roblox sign-ins, locked in an encrypted vault. Add as many alts as you like.", say: `**Accounts** hold your sign-ins. They're encrypted, and the key lives in your ${IS_MAC ? "Mac's Keychain" : "Windows Credential Manager"}.` },
  { icon: "play", title: "play", text: "Join any game with one account or twenty. Pick servers, follow friends, paste private links.", say: "**Play** sends your accounts into games, one at a time or all at once." },
  { icon: "code", title: "execute", text: "Write Luau once, run it in every client at the same time, and read the output live.", say: "**Execute** is my favourite. Write a script once and it runs in every client you pick." },
  { icon: "activity", title: "monitor", text: "Every client is its own process. See exactly how much memory and CPU each one uses.", say: "**Monitor** shows what every client costs. Spoiler: not much." },
];

function Explain() {
  const setTour = useTour((s) => s.set);
  const [open, setOpen] = useState<number[]>([]);
  const last = open[open.length - 1];
  const all = open.length === RUNES.length;
  const say = all
    ? "That's all of Rove. Now let's make it yours."
    : last === undefined ? "Here's Rove in four runes. **Click each one** to reveal it." : RUNES[last].say;
  return (
    <div className="ts-explain">
      <div className="ts-explain-head">
        <span className="label">how rove works</span>
        <h2>Four runes<span className="accent">.</span></h2>
      </div>
      <div className="ts-runes-row">
        {RUNES.map((r, i) => {
          const on = open.includes(i);
          return (
            <button key={r.title} className={`ts-rune ${on ? "on" : ""}`} onClick={() => {
              if (on) return;
              playSfx("flip");
              setOpen([...open, i]);
            }} aria-pressed={on}>
              {/* One face at a time: the back turns away to edge-on, then the
                  front turns in. No 3D back faces, so text never shows mirrored. */}
              <AnimatePresence mode="wait" initial={false}>
                {on ? (
                  <motion.div key="front" className="ts-rune-face front" initial={{ rotateY: -90 }} animate={{ rotateY: 0 }}
                    transition={{ duration: 0.22, ease: [0.16, 1, 0.3, 1] }}>
                    <span className="ts-rune-num mono">{["I", "II", "III", "IV"][i]}</span>
                    <b>{r.title}</b>
                    <p>{r.text}</p>
                  </motion.div>
                ) : (
                  <motion.div key="back" className="ts-rune-face back" exit={{ rotateY: 90 }} transition={{ duration: 0.16, ease: [0.4, 0, 1, 1] }}>
                    <span className="ts-rune-n mono">{["I", "II", "III", "IV"][i]}</span>
                    <PixelStar size={34} />
                    <span className="ts-rune-hint mono">click</span>
                  </motion.div>
                )}
              </AnimatePresence>
            </button>
          );
        })}
        <div className="ts-rune-line"><i style={{ width: `${(open.length / RUNES.length) * 100}%` }} /></div>
      </div>
      <Speaker key={say} pose={all ? "success" : last === undefined ? "pointing" : "idle"} scale={1.2} text={say}
        voice={all ? "explain.done" : last === undefined ? "explain.intro" : (`explain.${RUNES[last].title}` as VoiceId)}
        now={last === undefined}>
        <div className="ts-actions">
          <button className="btn primary" disabled={!all} onClick={() => setTour({ stage: "setup" })}>
            got it
          </button>
          {!all && <button className="link-btn" onClick={() => setOpen([0, 1, 2, 3])}>reveal all</button>}
        </div>
      </Speaker>
    </div>
  );
}

// ---------- setup: make it yours ----------

const ACCENTS: { id: Accent; color: string; say: string }[] = [
  { id: "lavender", color: "#bca0ff", say: "**Lavender.** A classic. Matches my robe." },
  { id: "teal", color: "#85d5cb", say: "**Teal.** Calm and sharp." },
  { id: "rose", color: "#f6a5c0", say: "**Rose!** Bold. I like it." },
  { id: "amber", color: "#eec98f", say: "**Amber**, warm like a torch in a dungeon." },
  { id: "ice", color: "#a9c8ff", say: "**Ice.** Very cool. Literally." },
];

function Setup() {
  const settings = useStore((s) => s.settings);
  const save = useStore((s) => s.saveSettings);
  const setTour = useTour((s) => s.set);
  const [voice, setVoice] = useState<VoiceId>("setup.intro");
  const [say, setSay] = useState("Let's make Rove yours. Pick a colour, and choose how your clients should run. You can change all of this later in **Settings**.");
  if (!settings) return null;
  const a = settings.appearance;
  const l = settings.launch;
  const feather = l.lightweight && !l.physics;
  return (
    <div className="ts-setup">
      <Speaker pose="pointing" scale={1.5} text={say} voice={voice} now={voice === "setup.intro"} />
      <div className="ts-panel">
        <div className="ts-field">
          <span className="label">colour</span>
          <div className="ts-orbs">
            {ACCENTS.map((c) => (
              <button key={c.id} className={`ts-orb ${a.accent === c.id ? "on" : ""}`} style={{ ["--orb" as string]: c.color }} title={c.id}
                onClick={() => { playSfx("select"); void save({ appearance: { accent: c.id } }); setSay(c.say); setVoice(`setup.${c.id}` as VoiceId); }}>
                <i />
              </button>
            ))}
          </div>
        </div>
        <div className="ts-field">
          <span className="label">how clients run</span>
          <div className="ts-modes">
            <button className={`ts-mode ${!feather ? "on" : ""}`} onClick={() => { playSfx("select"); void save({ launch: { physics: true, lightweight: false } }); setVoice("setup.balanced"); setSay("**Balanced** keeps physics on, so your character stands, walks and falls like normal."); }}>
              <Icon name="sparkles" size={18} />
              <b>Balanced</b>
              <span>Physics on, every property loaded. Best for playing and testing scripts.</span>
            </button>
            <button className={`ts-mode ${feather ? "on" : ""}`} onClick={() => { playSfx("select"); void save({ launch: { physics: false, lightweight: true } }); setVoice("setup.feather"); setSay("**Featherweight** skips physics and visual assets. Pick it when you run lots of alts at once."); }}>
              <Icon name="memory" size={18} />
              <b>Featherweight</b>
              <span>No physics, no visual and audio assets. The least memory per client.</span>
            </button>
          </div>
        </div>
        <div className="ts-field ts-toggles">
          <label><span>Circle cursor<small>the rove.wtf cursor ring</small></span><Switch on={a.cursor} onChange={(v) => { playSfx("select"); void save({ appearance: { cursor: v } }); setVoice(v ? "setup.cursor_on" : "setup.cursor_off"); setSay(v ? "Cursor ring **on**. Fancy." : "Plain cursor. Fair enough."); }} /></label>
          <label><span>Reduce motion<small>calmer animations</small></span><Switch on={a.reduced_motion} onChange={(v) => { playSfx("select"); void save({ appearance: { reduced_motion: v } }); setVoice(v ? "setup.calm" : "setup.motion"); setSay(v ? "Calmer it is. I'll keep my magic tidy." : "Full motion. Let's sparkle."); }} /></label>
        </div>
        <div className="ts-actions end">
          <button className="btn ghost" onClick={() => setTour({ stage: "explain" })}>back</button>
          <button className="btn primary" onClick={() => setTour({ stage: "path" })}>continue</button>
        </div>
      </div>
    </div>
  );
}

// ---------- choose a path ----------

function PathChoice() {
  const accounts = useStore((s) => s.accounts);
  const setTour = useTour((s) => s.set);
  const existing = accounts.find((a) => a.status === "valid");
  const start = (track: Track) => {
    playSfx("select");
    setTour({ stage: "coach", track, step: 0, facts: track === "existing" && existing ? { account: accountLabel(existing) } : {}, minimized: false });
  };
  return (
    <div className="ts-path">
      <Speaker pose="pointing" scale={1.5} voice="path" now text="Now the real thing. I'll ask, you click. If something goes wrong, I'll tell you what happened and how to fix it. **How do you want to start?**" />
      <div className="ts-paths">
        {existing && (
          <PathCard icon="users" title={`Use ${accountLabel(existing)}`} onClick={() => start("existing")}>
            You already have a signed-in account. We'll join a game with it, run a script, and check its memory.
          </PathCard>
        )}
        <PathCard icon="key" title="Add my Roblox account" onClick={() => start("account")}>
          Sign in with your account's cookie (I'll show you where it is), then join a real game.
        </PathCard>
        <PathCard icon="sandbox" title="Practice in a sandbox" onClick={() => start("sandbox")}>
          No account needed. An offline client with its own little world, perfect for trying scripts.
        </PathCard>
      </div>
      <button className="link-btn ts-back" onClick={() => setTour({ stage: "setup" })}>back</button>
    </div>
  );
}

function PathCard({ icon, title, onClick, children }: { icon: IconName; title: string; onClick: () => void; children: ReactNode }) {
  return (
    <motion.button className="ts-pathcard" onClick={onClick} whileTap={{ scale: 0.98 }}>
      <span className="ts-pathicon"><Icon name={icon} size={20} /></span>
      <span className="ts-pathtitle">{title}</span>
      <span className="ts-pathtext">{children}</span>
      
    </motion.button>
  );
}
