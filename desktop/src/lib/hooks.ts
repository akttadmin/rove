import { useEffect, useState } from "react";
import type { Series } from "../components/Charts";
import { tagColor } from "./format";
import type { Instance } from "./types";

/** Re-render every `ms` (for uptime counters). */
export function useNow(ms = 1000): number {
  const [now, setNow] = useState(Date.now());
  useEffect(() => {
    const t = setInterval(() => setNow(Date.now()), ms);
    return () => clearInterval(t);
  }, [ms]);
  return now;
}

/** Per-client RAM series from the 1 Hz samples carried by instance updates. */
export function ramSeries(instances: Instance[], label: (i: Instance) => string): Series[] {
  const now = Date.now();
  return instances
    .filter((i) => !i.ended_at && i.ram.length > 1)
    .map((i) => ({
      label: label(i),
      color: tagColor(i.id),
      points: i.ram.map((v, n) => [now - (i.ram.length - 1 - n) * 1000, v] as [number, number]),
    }));
}

export function useDebounced<T>(value: T, ms: number): T {
  const [v, setV] = useState(value);
  useEffect(() => {
    const t = setTimeout(() => setV(value), ms);
    return () => clearTimeout(t);
  }, [value, ms]);
  return v;
}
