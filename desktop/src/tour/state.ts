import { create } from "zustand";

// welcome → explain → setup → path → coach (in-app steps) → finale
export type Stage = "off" | "welcome" | "explain" | "setup" | "path" | "coach" | "finale";
export type Track = "account" | "sandbox" | "existing";

export interface Facts {
  account?: string;
  game?: string;
  instanceId?: number;
  launchBase?: number;
  printed?: string;
  ram?: number;
}

interface TourState {
  stage: Stage;
  track: Track;
  step: number;
  minimized: boolean;
  facts: Facts;
  set: (patch: Partial<Omit<TourState, "set" | "fact">>) => void;
  fact: (patch: Facts) => void;
}

const KEY = "rove:tour";

export const useTour = create<TourState>((set) => ({
  stage: "off",
  track: "account",
  step: 0,
  minimized: false,
  facts: {},
  set: (patch) => set(patch),
  fact: (patch) => set((s) => ({ facts: { ...s.facts, ...patch } })),
}));

// Remember coach progress so quitting mid-tour can pick up again.
useTour.subscribe((s) => {
  try {
    if (s.stage === "coach") localStorage.setItem(KEY, JSON.stringify({ track: s.track, step: s.step, facts: s.facts }));
    else if (s.stage === "off" || s.stage === "finale") localStorage.removeItem(KEY);
  } catch {
    /* storage may be unavailable */
  }
});

export function savedProgress(): { track: Track; step: number; facts: Facts } | null {
  try {
    const saved = JSON.parse(localStorage.getItem(KEY) ?? "null");
    return saved && typeof saved.step === "number" ? saved : null;
  } catch {
    return null;
  }
}

// Lets design previews jump straight to a stage; not present in the app build.
if (import.meta.env.DEV) (window as unknown as { __tour: typeof useTour }).__tour = useTour;

export function startTour() {
  useTour.setState({ stage: "welcome", step: 0, minimized: false, facts: {} });
}
