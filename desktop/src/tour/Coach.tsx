import { AnimatePresence, motion } from "motion/react";
import { useCallback, useEffect, useLayoutEffect, useMemo, useRef, useState } from "react";
import { Icon } from "../components/Icon";
import { keys } from "../lib/platform";
import { useStore } from "../lib/store";
import type { Page } from "../lib/types";
import { tourBus, type TourEvent } from "./bus";
import { CookieHelp } from "./CookieHelp";
import { useTour, type Track } from "./state";
import { CHAPTERS, PAGE_KEYS, stepsFor, type Api, type Base, type Ctx, type PlayState, type Problem, type Step } from "./steps";
import type { VoiceId } from "./lines";
import { playSfx, setMusicEnabled, useMusicEnabled } from "../lib/sound";
import { hush, say as speak, setVoiceEnabled, useVoiceEnabled, whenQuiet } from "./voice";
import { Rich, useTyped, WizardSprite, type Pose } from "./Wizard";

const NAV_ORDER: Page[] = ["home", "accounts", "play", "servers", "execute", "monitor", "settings"];

function useSelectorPresent(selector: string): boolean {
  const [present, setPresent] = useState(() => !!document.querySelector(selector));
  useEffect(() => {
    const check = () => setPresent(!!document.querySelector(selector));
    check();
    const observer = new MutationObserver(check);
    observer.observe(document.body, { childList: true, subtree: true });
    return () => observer.disconnect();
  }, [selector]);
  return present;
}

/** Wrong-page help: where the page is and how to get there. */
function wrongPage(now: Page, want: Page, go: (p: Page) => void, leaving: boolean): Problem {
  const a = NAV_ORDER.indexOf(now);
  const b = NAV_ORDER.indexOf(want);
  const where = b === a + 1 ? "the tab just right of it" : b === a - 1 ? "the tab just left of it" : b > a ? `${b - a} tabs to the right` : `${a - b} tabs to the left`;
  return leaving
    ? { voice: `left.${want}` as VoiceId, title: `This step happens on ${want}`, fix: `You're on ${now} right now. Come back to ${want} (⌘${PAGE_KEYS[want]}) to carry on.`, actions: [{ label: `back to ${want}`, run: () => go(want) }] }
    : { voice: `wrong.${now}` as VoiceId, title: `That's the ${now} tab`, fix: `${want[0].toUpperCase() + want.slice(1)} is ${where} in the top bar, or press ⌘${PAGE_KEYS[want]}.`, actions: [{ label: `take me to ${want}`, run: () => go(want) }] };
}

export function Coach({ onFinish, onExit }: { onFinish: () => void; onExit: () => void }) {
  const track = useTour((s) => s.track);
  const index = useTour((s) => s.step);
  const facts = useTour((s) => s.facts);
  const minimized = useTour((s) => s.minimized);
  const setTour = useTour((s) => s.set);
  const fact = useTour((s) => s.fact);

  const page = useStore((s) => s.page);
  const accounts = useStore((s) => s.accounts);
  const instances = useStore((s) => s.instances);
  const logs = useStore((s) => s.logs);
  const game = useStore((s) => s.game);
  const palette = useStore((s) => s.palette);
  const batch = useStore((s) => s.batch);
  const info = useStore((s) => s.info);
  const go = useStore((s) => s.go);
  const modal = useSelectorPresent('[data-tour="cookie-input"]');

  const steps = useMemo(() => stepsFor(track), [track]);
  const step: Step | undefined = steps[index];

  const [local, setLocal] = useState<Record<string, unknown>>({});
  const [eventProblem, setEventProblem] = useState<Problem | null>(null);
  const [note, setNote] = useState<{ text: string; voice?: VoiceId } | null>(null);
  const [beat, setBeat] = useState<string | null>(null);
  const [beatVoice, setBeatVoice] = useState<VoiceId | undefined>(undefined);
  const [play, setPlay] = useState<PlayState | null>(null);
  const [bursts, setBursts] = useState(0);
  const beatTimer = useRef<number | undefined>(undefined);

  // Snapshot what the app looked like when this step began.
  const baseRef = useRef<{ id: string; base: Base } | null>(null);
  if (step && baseRef.current?.id !== step.id) {
    const s = useStore.getState();
    baseRef.current = {
      id: step.id,
      base: {
        page: s.page,
        maxId: s.instances.reduce((m, i) => Math.max(m, i.id), 0),
        seq: s.logs.length ? s.logs[s.logs.length - 1].seq : 0,
        accounts: s.accounts.length,
      },
    };
  }
  const base = baseRef.current?.base ?? { page, maxId: 0, seq: 0, accounts: 0 };

  useLayoutEffect(() => {
    setLocal({});
    setEventProblem(null);
  }, [step?.id]);

  const moveTo = useCallback((next: number, line: string | null = null, lineVoice?: VoiceId) => {
    window.clearTimeout(beatTimer.current);
    beatTimer.current = undefined;
    setBeat(null);
    setNote(line ? { text: line, voice: lineVoice } : null);
    if (next >= stepsFor(useTour.getState().track).length) onFinish();
    else setTour({ step: Math.max(0, next) });
  }, [onFinish, setTour]);

  const api: Api = useMemo(() => ({
    problem: (p) => setEventProblem(p),
    fact: (f) => fact(f),
    local: (patch) => setLocal((l) => ({ ...l, ...patch })),
    advance: () => {
      if (beatTimer.current !== undefined) return;
      const s = stepsFor(useTour.getState().track)[useTour.getState().step];
      const text = s?.celebrate ? s.celebrate({ ...ctxRef.current!, facts: useTour.getState().facts }) : null;
      const nice: VoiceId[] = ["yay.nice1", "yay.nice2", "yay.nice3"];
      setBeatVoice(s?.celebrateVoice?.({ ...ctxRef.current!, facts: useTour.getState().facts }) ?? nice[Math.floor(Math.random() * nice.length)]);
      setBeat(text ?? "");
      setBursts((b) => b + 1);
      playSfx("step");
      // Show the cheer for a moment, then let the wizard finish talking
      // before the next step starts.
      const timer = window.setTimeout(() => {
        void whenQuiet().then(() => {
          if (beatTimer.current !== timer) return;
          beatTimer.current = undefined;
          moveTo(useTour.getState().step + 1);
        });
      }, text ? 2300 : 850);
      beatTimer.current = timer;
    },
    goto: (id, line, lineVoice) => {
      const at = stepsFor(useTour.getState().track).findIndex((s) => s.id === id);
      if (at >= 0) moveTo(at, line ?? null, lineVoice);
    },
    track: (t: Track, id: string) => {
      setTour({ track: t });
      const at = stepsFor(t).findIndex((s) => s.id === id);
      window.clearTimeout(beatTimer.current);
      beatTimer.current = undefined;
      setBeat(null);
      setNote(null);
      setTour({ step: Math.max(0, at) });
    },
  }), [fact, moveTo, setTour]);

  const ctx: Ctx = { page, accounts, instances, logs, game, palette, batch, info, modal, play, base, facts, track, local, api };
  const ctxRef = useRef<Ctx | null>(null);
  ctxRef.current = ctx;

  // Step logic runs whenever the app changes.
  useEffect(() => {
    if (!step || beat !== null) return;
    step.tick?.(ctx, api);
    if (step.goal && page === step.goal) api.advance();
    else if (step.done?.(ctx)) api.advance();
  }); // eslint-disable-line react-hooks/exhaustive-deps

  useEffect(() => {
    const onEvent = (e: Event) => {
      const event = (e as CustomEvent<TourEvent>).detail;
      if (event.type === "play-state") setPlay({ game: event.game, accounts: event.accounts, ready: event.ready });
      const s = stepsFor(useTour.getState().track)[useTour.getState().step];
      if (s && ctxRef.current) s.onEvent?.(event, ctxRef.current, api);
    };
    tourBus.addEventListener("tour", onEvent);
    return () => tourBus.removeEventListener("tour", onEvent);
  }, [api]);

  useEffect(() => () => window.clearTimeout(beatTimer.current), []);
  useEffect(() => () => hush(), []);

  // Speak when the line changes. The line is chosen further down, during
  // render; effects run after it, so a ref carries it here.
  const spokenRef = useRef<{ key: string | null; id?: VoiceId; problem?: string | null }>({ key: null });
  const lastSpoken = useRef<string | null>(null);
  const lastProblem = useRef<string | null>(null);
  useEffect(() => {
    const { key, id, problem } = spokenRef.current;
    if (problem !== lastProblem.current) {
      if (problem) playSfx("oops");
      lastProblem.current = problem ?? null;
    }
    if (key === lastSpoken.current) return;
    // A step that was just completed is about to cheer; don't start its line.
    if (key && !key.includes("|true|") && beatTimer.current !== undefined) return;
    lastSpoken.current = key;
    if (key === null) hush();
    else speak(id);
  });

  if (!step) return null;

  // Doing something other than what was asked.
  const launching = !!batch && !batch.done;
  let pageProblem: Problem | null = null;
  if (step.goal && page !== step.goal && page !== base.page) pageProblem = wrongPage(page, step.goal, go, false);
  else if (step.page && page !== step.page && !launching) pageProblem = wrongPage(page, step.page, go, true);

  const view = step.view(ctx);
  const problem = beat !== null ? null : pageProblem ?? view.problem ?? eventProblem;
  const say = beat || (note && !problem ? note.text : view.say);
  const voiceId: VoiceId | undefined = beat !== null
    ? beatVoice
    : problem ? problem.voice ?? "err.generic" : note ? note.voice : view.voice;
  const pose: Pose = beat !== null ? "success" : problem ? "error" : view.pose ?? (step.target ? "pointing" : "talking");
  const target = typeof step.target === "function" ? step.target(ctx) : step.target ?? null;
  spokenRef.current = { key: minimized ? null : `${step.id}|${beat !== null}|${voiceId ?? ""}`, id: voiceId, problem: problem?.title ?? null };
  const spotlight = problem?.actions?.length && pageProblem ? `[data-tour="nav-${step.goal ?? step.page}"]` : target;

  return (
    <>
      {!minimized && <Spotlight selector={spotlight} dim={!!step.dim && !problem && beat === null} />}
      <Dock
        step={step}
        index={index}
        total={steps.length}
        say={say}
        pose={pose}
        problem={problem}
        status={beat === null ? view.status ?? (launching ? "launching" : null) : null}
        checklist={beat === null ? view.checklist : undefined}
        celebrating={beat !== null}
        bursts={bursts}
        targetSelector={target}
        minimized={minimized}
        onMinimize={(m) => setTour({ minimized: m })}
        onNext={() => api.advance()}
        onBack={() => moveTo(index - 1)}
        onSkip={() => moveTo(index + 1)}
        onExit={onExit}
      />
    </>
  );
}

// ---------- spotlight ----------

function Spotlight({ selector, dim }: { selector: string | null; dim: boolean }) {
  const [rect, setRect] = useState<DOMRect | null>(null);
  useEffect(() => {
    if (!selector) {
      setRect(null);
      return;
    }
    let frame = 0;
    let last = "";
    const loop = () => {
      const el = document.querySelector(selector);
      const r = el?.getBoundingClientRect() ?? null;
      const key = r ? `${r.x | 0},${r.y | 0},${r.width | 0},${r.height | 0}` : "";
      if (key !== last) {
        last = key;
        setRect(r && r.width > 0 ? r : null);
      }
      frame = requestAnimationFrame(loop);
    };
    loop();
    return () => cancelAnimationFrame(frame);
  }, [selector]);
  const pad = 6;
  return (
    <AnimatePresence>
      {rect && (
        <motion.div
          key="ring"
          className={`tour-ring ${dim ? "dim" : ""}`}
          initial={{ opacity: 0, scale: 1.08 }}
          animate={{ opacity: 1, scale: 1, left: rect.left - pad, top: rect.top - pad, width: rect.width + pad * 2, height: rect.height + pad * 2 }}
          exit={{ opacity: 0 }}
          transition={{ type: "spring", stiffness: 260, damping: 30 }}
        >
          <i className="tour-ring-pulse" />
        </motion.div>
      )}
    </AnimatePresence>
  );
}

// ---------- the dock ----------

function Dock(props: {
  step: Step;
  index: number;
  total: number;
  say: string;
  pose: Pose;
  problem: Problem | null;
  status: string | null | undefined;
  checklist?: [string, boolean][];
  celebrating: boolean;
  bursts: number;
  targetSelector: string | null;
  minimized: boolean;
  onMinimize: (m: boolean) => void;
  onNext: () => void;
  onBack: () => void;
  onSkip: () => void;
  onExit: () => void;
}) {
  const { step, say, pose, problem, minimized } = props;
  const typed = useTyped(say);
  const [side, setSide] = useState<"left" | "right">("right");
  const [room, setRoom] = useState(9999);
  const [dragged, setDragged] = useState(false);
  const [copied, setCopied] = useState(false);
  const [confirmExit, setConfirmExit] = useState(false);

  // Stand on the side away from what we're pointing at.
  useEffect(() => {
    if (dragged || !props.targetSelector) return;
    const r = document.querySelector(props.targetSelector)?.getBoundingClientRect();
    if (!r) return;
    const left = r.left;
    const right = window.innerWidth - r.right;
    setSide(left > right ? "left" : "right");
    setRoom(Math.max(left, right));
  }, [props.targetSelector, step.id, dragged]);
  // Not enough room beside the target: a narrower dock, wizard on top.
  const compact = room < 520;
  const panelWidth = compact ? Math.max(300, Math.min(372, room - 28)) : 372;

  useEffect(() => {
    document.body.classList.toggle("tour-dock-right", side === "right" && !minimized);
    return () => document.body.classList.remove("tour-dock-right");
  }, [side, minimized]);

  const talking = !typed.done && pose !== "error" && pose !== "success";
  const shownPose: Pose = talking ? "talking" : pose;

  if (minimized) {
    return (
      <motion.button className={`tour-mini ${side}`} onClick={() => props.onMinimize(false)} initial={{ scale: 0.6, opacity: 0 }} animate={{ scale: 1, opacity: 1 }} title="Show the wizard">
        <WizardSprite pose={problem ? "error" : "idle"} scale={0.62} flip={side === "right"} />
        {problem && <span className="tour-mini-alert" />}
      </motion.button>
    );
  }

  return (
    <motion.div
      className={`tour-dock ${side} ${compact ? "compact" : ""}`}
      drag
      dragMomentum={false}
      onDragStart={() => setDragged(true)}
      initial={{ opacity: 0, y: 24 }}
      animate={{ opacity: 1, y: 0 }}
      transition={{ type: "spring", stiffness: 300, damping: 30 }}
    >
      <div className={`td-wizard ${props.celebrating ? "cheer" : ""} ${problem ? "oops" : ""}`}>
        <WizardSprite pose={shownPose} scale={compact ? 0.62 : 1} flip={side === "right"} />
        <div className="td-platform" />
        <Burst key={props.bursts} on={props.bursts > 0} side={side} />
      </div>
      <motion.div layout style={{ width: panelWidth }} className={`td-panel ${problem ? "has-problem" : ""} ${props.celebrating ? "cheer" : ""}`} transition={{ type: "spring", stiffness: 400, damping: 36 }}>
        <div className="td-head">
          <div className="td-pips" aria-label={`Chapter ${step.chapter + 1} of ${CHAPTERS.length}`}>
            {CHAPTERS.map((c, i) => (
              <span key={c} className={i < step.chapter ? "done" : i === step.chapter ? "on" : ""} title={c} />
            ))}
            <span className="td-chapter">{CHAPTERS[step.chapter]}</span>
          </div>
          <span className="td-count mono">{props.index + 1}/{props.total}</span>
          <MusicToggle />
          <VoiceToggle />
          <button className="iconbtn tiny" title="Hide the wizard" onClick={() => props.onMinimize(true)}><Icon name="minus" size={13} /></button>
          <button className="iconbtn tiny" title="End the tour" onClick={() => setConfirmExit(true)}><Icon name="x" size={13} /></button>
        </div>
        <div className="td-body" onClick={typed.finish}>
          <div className="td-title">{props.celebrating ? "Nice!" : step.title}</div>
          <p className="td-say"><Rich text={say} count={typed.count} />{!typed.done && <span className="td-caret" />}</p>

          {props.status && (
            <div className="td-status mono"><PixelSpinner /> {props.status}</div>
          )}
          {props.checklist && (
            <div className="td-checks">
              {props.checklist.map(([label, ok]) => (
                <span key={label} className={ok ? "ok" : ""}>{ok ? <PixelCheck /> : <i className="td-box" />}{label}</span>
              ))}
            </div>
          )}
          {step.snippet && !props.celebrating && (
            <div className="td-snippet">
              <code>{step.snippet}</code>
              <button className="btn sm" onClick={(e) => { e.stopPropagation(); void navigator.clipboard.writeText(step.snippet!); setCopied(true); setTimeout(() => setCopied(false), 1400); }}>
                <Icon name={copied ? "check" : "copy"} size={12} /> {copied ? "copied" : "copy"}
              </button>
            </div>
          )}
          <AnimatePresence initial={false}>
            {problem && (
              <motion.div key={problem.title} className="td-problem" initial={{ opacity: 0, height: 0 }} animate={{ opacity: 1, height: "auto" }} exit={{ opacity: 0, height: 0 }}>
                <div className="td-problem-in">
                  <div className="td-problem-title"><PixelWarn /> {problem.title}</div>
                  <div className="td-problem-fix"><span className="label">how to fix it</span>{keys(problem.fix)}</div>
                  {problem.actions && (
                    <div className="row" style={{ gap: 6, flexWrap: "wrap" }}>
                      {problem.actions.map((a) => <button key={a.label} className="btn sm" onClick={(e) => { e.stopPropagation(); a.run(); }}>{a.label}</button>)}
                    </div>
                  )}
                </div>
              </motion.div>
            )}
          </AnimatePresence>
          {step.help === "cookie" && !props.celebrating && <CookieHelp />}
        </div>
        <div className="td-foot">
          {confirmExit ? (
            <>
              <span className="muted grow" style={{ fontSize: 12.5 }}>End the tour? You can replay it from Settings.</span>
              <button className="btn sm ghost" onClick={() => setConfirmExit(false)}>keep going</button>
              <button className="btn sm danger" onClick={props.onExit}>end tour</button>
            </>
          ) : (
            <>
              <button className="link-btn" disabled={props.index === 0 || props.celebrating} onClick={props.onBack}>back</button>
              <button className="link-btn" disabled={props.celebrating} onClick={props.onSkip}>skip step</button>
              <span className="grow" />
              {step.next && !props.celebrating && (
                <button className="btn sm primary" onClick={props.onNext}>{step.next.toLowerCase()}</button>
              )}
            </>
          )}
        </div>
      </motion.div>
    </motion.div>
  );
}

export function PixelCheck({ size = 12 }: { size?: number }) {
  return (
    <svg width={size} height={size} viewBox="0 0 16 16" shapeRendering="crispEdges" aria-hidden>
      <path d="M2 8h3v3h3v-3h3V5h3v4h-3v3H8v3H5v-3H2z" fill="currentColor" />
    </svg>
  );
}

function PixelSpinner() {
  return (
    <svg className="td-spinner" width="12" height="12" viewBox="0 0 16 16" shapeRendering="crispEdges" aria-hidden>
      <path d="M6 1h4v3H6zM11 3h3v3h-3zM12 7h3v4h-3zM10 12h3v3h-3zM5 12h4v3H5zM2 10h3v4H2zM1 5h3v4H1zM4 2h3v3H4z" fill="currentColor" />
    </svg>
  );
}

function PixelWarn() {
  return (
    <svg width="14" height="14" viewBox="0 0 16 16" shapeRendering="crispEdges" aria-hidden>
      <path d="M7 1h3v2h2v3h2v4h-2v3h-2v2H6v-2H4v-3H2V6h2V3h3z" fill="currentColor" />
      <path d="M7 4h3v5H7zM7 10h3v2H7z" fill="#24101B" />
    </svg>
  );
}

/** A little spray of pixel sparks from the wand when a step is done. */
function Burst({ on, side }: { on: boolean; side: "left" | "right" }) {
  if (!on) return null;
  const sparks = Array.from({ length: 14 }, (_, i) => {
    const a = (i / 14) * Math.PI * 2 + Math.random() * 0.4;
    const d = 26 + Math.random() * 34;
    return { x: Math.cos(a) * d, y: Math.sin(a) * d - 10, s: 3 + Math.round(Math.random() * 3), delay: Math.random() * 0.08, hue: i % 3 };
  });
  return (
    <div className={`td-burst ${side}`} aria-hidden>
      {sparks.map((p, i) => (
        <motion.i key={i} className={`h${p.hue}`} style={{ width: p.s, height: p.s }}
          initial={{ x: 0, y: 0, opacity: 1, scale: 1 }}
          animate={{ x: p.x, y: p.y, opacity: 0, scale: 0.4 }}
          transition={{ duration: 0.75, delay: p.delay, ease: [0.16, 1, 0.3, 1] }} />
      ))}
    </div>
  );
}

export function VoiceToggle({ className = "iconbtn tiny" }: { className?: string }) {
  const on = useVoiceEnabled();
  return (
    <button className={className} title={on ? "Mute the wizard" : "Let the wizard talk"} aria-pressed={on} onClick={() => setVoiceEnabled(!on)}>
      <Icon name={on ? "volume" : "mute"} size={13} />
    </button>
  );
}

export function MusicToggle({ className = "iconbtn tiny" }: { className?: string }) {
  const on = useMusicEnabled();
  return (
    <button className={className} title={on ? "Turn the music off" : "Turn the music on"} aria-pressed={on} onClick={() => setMusicEnabled(!on)}>
      <Icon name={on ? "music" : "musicOff"} size={13} />
    </button>
  );
}
