import { useEffect, useState } from "react";
import { AreaChart, Sparkline, type Series } from "../components/Charts";
import { Empty, Segmented, StatusPill } from "../components/Controls";
import { Icon } from "../components/Icon";
import { duration, mb, tagColor } from "../lib/format";
import { ramSeries, useNow } from "../lib/hooks";
import { call } from "../lib/ipc";
import { live, useStore } from "../lib/store";
import type { Instance } from "../lib/types";

type Range = "90" | "300" | "900";

export function Monitor() {
  const instances = useStore((s) => s.instances);
  const stop = useStore((s) => s.stop);
  const go = useStore((s) => s.go);
  const [range, setRange] = useState<Range>("90");
  const [history, setHistory] = useState<Record<number, [number, number][]>>({});
  const running = instances.filter(live);
  useNow(1000);
  const ids = running.map((i) => i.id).join(",");

  useEffect(() => {
    if (range === "90") return;
    let stop = false;
    const pull = async () => {
      const entries = await Promise.all(running.map(async (i) => [i.id, await call<[number, number][]>("instance_history", { id: i.id })] as const));
      if (!stop) setHistory(Object.fromEntries(entries));
    };
    void pull();
    const t = setInterval(pull, 3000);
    return () => { stop = true; clearInterval(t); };
  }, [range, ids]); // eslint-disable-line react-hooks/exhaustive-deps

  const label = (i: Instance) => (i.sandbox ? i.label : i.display_name ?? i.label);
  const series: Series[] = range === "90"
    ? ramSeries(running, label)
    : running.map((i) => ({ label: label(i), color: tagColor(i.id), points: history[i.id] ?? [] }));
  const total = running.reduce((n, i) => n + i.rss, 0);
  const cpu = running.reduce((n, i) => n + i.cpu, 0);

  return (
    <div className="page">
      <div className="page-head">
        <div>
          <h1 className="page-title">monitor<span className="accent">.</span></h1>
          <div className="page-sub">Memory and CPU for every client, measured from the OS once a second.</div>
        </div>
        <Segmented<Range> value={range} onChange={setRange} options={[{ value: "90", label: "90 s" }, { value: "300", label: "5 min" }, { value: "900", label: "15 min" }]} />
      </div>
      {running.length === 0 ? (
        <div className="card" style={{ padding: 50 }}>
          <Empty icon="activity" title="Nothing to measure yet" action={<button className="btn primary" onClick={() => go("play")}>launch a client</button>}>
            Each Rove client is its own process, so its memory here is exactly what macOS reports for it.
          </Empty>
        </div>
      ) : (
        <>
          <div className="card chart-card" data-tour="ram-chart">
            <div className="chart-head">
              <div className="row" style={{ gap: 26 }}>
                <div className="big-read"><span className="label">total memory</span><b className="num">{mb(total)}<small>MB</small></b></div>
                <div className="big-read"><span className="label">cpu</span><b className="num">{cpu.toFixed(1)}<small>%</small></b></div>
                <div className="big-read"><span className="label">clients</span><b className="num">{running.length}</b></div>
              </div>
              <div className="legend">
                {running.map((i) => <span key={i.id}><i style={{ background: tagColor(i.id) }} />{label(i)}</span>)}
              </div>
            </div>
            <AreaChart series={series} height={260} windowMs={Number(range) * 1000} stacked />
          </div>
          <div className="card table" style={{ marginTop: 18 }}>
            <div className="thead mon-grid">
              <span /><span>client</span><span>status</span><span>memory</span><span>peak</span><span>cpu</span><span>ping</span><span>uptime</span><span>trend</span><span />
            </div>
            {running.map((i) => (
              <div key={i.id} className="trow mon-grid">
                <span className="target-color" style={{ background: tagColor(i.id) }} />
                <span style={{ minWidth: 0 }}>
                  <div className="ellipsis" style={{ fontWeight: 500 }}>{label(i)}</div>
                  <div className="mono faint ellipsis" style={{ fontSize: 11.5 }}>{i.game_name ?? "—"} · client #{i.id}</div>
                </span>
                <span><StatusPill status={i.status} /></span>
                <span className="num">{mb(i.rss)} <span className="faint">MB</span></span>
                <span className="num muted">{mb(i.peak)} MB</span>
                <span className="num muted">{i.cpu.toFixed(1)}%</span>
                <span className="num muted">{i.rtt_ms != null ? `${Math.round(i.rtt_ms)} ms` : "—"}</span>
                <span className="num muted">{duration(Date.now() - (i.connected_at ?? i.started_at))}</span>
                <span><Sparkline values={i.ram.slice(-60)} width={110} height={28} color={tagColor(i.id)} /></span>
                <span style={{ textAlign: "right" }}>
                  <button className="iconbtn" title="Leave" onClick={() => stop([i.id])}><Icon name="logout" size={15} /></button>
                </span>
              </div>
            ))}
          </div>
        </>
      )}
    </div>
  );
}
