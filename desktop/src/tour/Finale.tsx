import { AnimatePresence, motion } from "motion/react";
import { useEffect, useRef, useState } from "react";
import { PixelCheck } from "./Coach";
import { mb } from "../lib/format";
import { ShotFx } from "./fx";
import { sfxCharge, sfxChime, sfxFire, sfxImpact } from "./sfx";
import { music } from "../lib/sound";
import { say as speak, sayAndWait } from "./voice";
import { useTour } from "./state";
import { Rich, reducedMotion, useTyped, WizardSprite, type Pose } from "./Wizard";

type Phase = "talk" | "charge" | "fire" | "hit" | "card";

// Where the wand's sparkle sits inside a 256×320 sprite cell.
const TIP = { working: [199 / 256, 130 / 320], pointing: [218 / 256, 134 / 320] } as const;
const SCALE = 2.2;

export function Finale({ onDone }: { onDone: () => void }) {
  const facts = useTour((s) => s.facts);
  const track = useTour((s) => s.track);
  const reduced = reducedMotion();
  const [phase, setPhase] = useState<Phase>(reduced ? "card" : "talk");
  const canvas = useRef<HTMLCanvasElement>(null);
  const wizard = useRef<HTMLDivElement>(null);
  const fx = useRef<ShotFx | null>(null);

  useEffect(() => {
    if (reduced || !canvas.current) return;
    const engine = new ShotFx(canvas.current);
    fx.current = engine;
    const tip = (pose: keyof typeof TIP) => {
      const r = wizard.current!.querySelector(".wiz-sprite")!.getBoundingClientRect();
      return { x: r.left + r.width * TIP[pose][0], y: r.top + r.height * TIP[pose][1] };
    };
    let cancelled = false;
    const sleep = (ms: number) => new Promise((r) => setTimeout(r, ms));
    // Each beat waits for the wizard to finish its line, so nothing is cut off.
    void (async () => {
      await Promise.all([sayAndWait("fin.did_it", { now: true }), sleep(2300)]);
      if (cancelled) return;
      setPhase("charge");
      music.stop(1400);
      engine.startCharge(tip("working"), 1400);
      sfxCharge(1.4);
      await Promise.all([sayAndWait("fin.spell"), sleep(1450)]);
      if (cancelled) return;
      setPhase("fire");
      sfxFire();
      engine.fire(tip("pointing"), { x: window.innerWidth / 2, y: window.innerHeight * 0.47 }, 720, () => {
        if (cancelled) return;
        setPhase("hit");
        sfxImpact();
        engine.ambient();
        window.setTimeout(() => {
          if (cancelled) return;
          setPhase("card");
          sfxChime();
        }, 650);
      });
    })();
    return () => {
      cancelled = true;
      engine.destroy();
    };
  }, [reduced]);

  useEffect(() => {
    if (phase === "card") speak("fin.card");
  }, [phase]);

  const pose: Pose = phase === "talk" ? "success" : phase === "charge" ? "working" : phase === "fire" ? "pointing" : phase === "hit" ? "pointing" : "success";
  const line = phase === "talk"
    ? "You did it! You know your way around Rove now."
    : phase === "charge" ? "One last spell. Hold still…" : "";
  const typed = useTyped(line);
  const achievements: [string, string][] = [
    track === "sandbox"
      ? ["Started a practice client", "Offline sandbox"]
      : [facts.account ? `Signed in as ${facts.account}` : "Account ready", "Locked in the vault"],
    [track === "sandbox" ? "Woke up the sandbox" : `Joined ${facts.game ?? "a game"}`, track === "sandbox" ? "Official Luau VM" : "No Roblox app needed"],
    ["Cast your first script", facts.printed ? `“${facts.printed.slice(0, 32)}”` : "Executed in your client"],
    ["Read the memory", facts.ram ? `${mb(facts.ram)} MB for a whole client` : "Live, from the OS"],
  ];

  return (
    <motion.div className={`tour-finale ${phase === "hit" ? "shake" : ""}`} initial={{ opacity: 0 }} animate={{ opacity: 1 }} exit={{ opacity: 0, transition: { duration: 0.5 } }}>
      <div className="tf-drag" data-tauri-drag-region />
      <div className={`tf-dark ${phase === "charge" || phase === "fire" ? "deep" : ""}`} />
      <canvas ref={canvas} className="tf-canvas" />
      <div className={`tf-flash ${phase === "hit" || (phase === "card" && !reduced) ? "go" : ""}`} />

      <div ref={wizard} className={`tf-wizard ${phase === "card" ? "aside" : ""} ${phase === "charge" ? "charging" : ""}`}>
        <WizardSprite pose={pose} scale={SCALE} />
        <div className="tf-platform" />
        <AnimatePresence>
          {line && (
            <motion.div key={line} className="tf-bubble" initial={{ opacity: 0, y: 8, scale: 0.96 }} animate={{ opacity: 1, y: 0, scale: 1 }} exit={{ opacity: 0, y: -6, transition: { duration: 0.12 } }}>
              <Rich text={line} count={typed.count} />
            </motion.div>
          )}
        </AnimatePresence>
      </div>

      <AnimatePresence>
        {phase === "card" && (
          <motion.div className="tf-card" initial={{ opacity: 0, scale: 0.7, y: 20 }} animate={{ opacity: 1, scale: 1, y: 0 }} transition={{ type: "spring", stiffness: 260, damping: 20 }}>
            <div className="tf-badge">
              <div className="tf-rays" />
              <PixelStar />
            </div>
            <div className="label tf-kicker">tutorial complete</div>
            <h1 className="tf-title">You're a Rove wizard now<span className="accent">.</span></h1>
            <p className="tf-sub">Everything you just did, you can do with twenty accounts at once.</p>
            <div className="tf-list">
              {achievements.map(([a, b], i) => (
                <motion.div key={a} className="tf-item" initial={{ opacity: 0, x: -10 }} animate={{ opacity: 1, x: 0 }} transition={{ delay: 0.35 + i * 0.12 }}>
                  <span className="tf-tick"><PixelCheck size={13} /></span>
                  <span className="grow">{a}</span>
                  <span className="faint ellipsis" style={{ maxWidth: 210 }}>{b}</span>
                </motion.div>
              ))}
            </div>
            <motion.button className="btn primary lg tf-go" onClick={onDone} initial={{ opacity: 0, y: 8 }} animate={{ opacity: 1, y: 0 }} transition={{ delay: 0.95 }}>
              start using rove
            </motion.button>
            <div className="faint tf-foot">You can replay this tour from Settings → About.</div>
          </motion.div>
        )}
      </AnimatePresence>
    </motion.div>
  );
}

export function PixelStar({ size = 64 }: { size?: number }) {
  return (
    <svg width={size} height={size} viewBox="0 0 16 16" shapeRendering="crispEdges" aria-hidden className="pixel-star">
      <path d="M7 0h2v4h1v2h2v1h4v2h-4v1h-2v2H9v4H7v-4H6v-2H4V9H0V7h4V6h2V4h1z" fill="#aa72ff" />
      <path d="M7 3h2v3h1v1h3v2h-3v1H9v3H7v-3H6V9H3V7h3V6h1z" fill="#d9c2ff" />
      <path d="M7 6h2v1h1v2H9v1H7V9H6V7h1z" fill="#fff" />
    </svg>
  );
}
