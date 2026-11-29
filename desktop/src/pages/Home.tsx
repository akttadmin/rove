import { AnimatePresence, motion } from "motion/react";
import { AreaChart, Sparkline } from "../components/Charts";
import { Avatar, StatusPill } from "../components/Controls";
import { Icon } from "../components/Icon";
import { Odometer } from "../components/Odometer";
import { ParticleR } from "../components/ParticleR";
import { duration, mb, shortJob, tagColor } from "../lib/format";
import { ramSeries, useNow } from "../lib/hooks";
import { accountLabel, live, useStore } from "../lib/store";
import type { Instance } from "../lib/types";

export function Home() {
  const instances = useStore((s) => s.instances);
  const accounts = useStore((s) => s.accounts);
  const info = useStore((s) => s.info);
  const running = instances.filter(live);
  useNow(1000);
  if (!instances.length) return <HomeEmpty />;
  const total = running.reduce((sum, i) => sum + i.rss, 0);
  const peak = running.reduce((sum, i) => sum + i.peak, 0);
  const inGame = running.filter((i) => i.luau_ready).length;
  const avg = running.length ? total / running.length : 0;
  const pings = running.map((i) => i.rtt_ms).filter((p): p is number => p != null);
  const label = (i: Instance) => (i.sandbox ? i.label : i.display_name ?? i.label);
  const ordered = [...instances].sort((a, b) => Number(!!a.ended_at) - Number(!!b.ended_at) || a.id - b.id);
  return (
    <div className="page">
      <div className="page-head">
        <div>
          <h1 className="page-title">
            {running.length} {running.length === 1 ? "client" : "clients"} running<span className="accent">.</span>
          </h1>
          <div className="page-sub">
            {inGame} ready for scripts · {accounts.length} {accounts.length === 1 ? "account" : "accounts"} in the vault
            {!info?.worker_found && <span style={{ color: "var(--red)" }}> · the Rove client worker is missing</span>}
          </div>
        </div>
        <HomeActions />
      </div>

      <div className="stats">
        <div className="stat">
          <div className="label">clients</div>
          <div className="value"><Odometer value={String(running.length)} /></div>
          <div className="foot">{instances.length - running.length} ended · {instances.filter((i) => i.rejoin_at).length} rejoining</div>
        </div>
        <div className="stat">
          <div className="label">memory</div>
          <div className="value"><Odometer value={mb(total)} /><small>MB</small></div>
          <div className="foot">peak {mb(peak)} MB · process RSS</div>
        </div>
        <div className="stat">
          <div className="label">per client</div>
          <div className="value"><Odometer value={mb(avg)} /><small>MB</small></div>
          <div className="foot">average across running clients</div>
        </div>
        <div className="stat">
          <div className="label">ping</div>
          <div className="value">
            {pings.length ? <><Odometer value={String(Math.round(pings.reduce((a, b) => a + b, 0) / pings.length))} /><small>ms</small></> : <span className="faint">—</span>}
          </div>
          <div className="foot">{pings.length ? `${pings.length} connected` : "no live connections"}</div>
        </div>
      </div>

      <div className="card chart-card">
        <div className="chart-head">
          <span className="label">memory · last 90 seconds</span>
          <div className="legend">
            {running.map((i) => (
              <span key={i.id}><i style={{ background: tagColor(i.id) }} />{label(i)}</span>
            ))}
          </div>
        </div>
        <AreaChart series={ramSeries(running, label)} height={190} windowMs={90_000} stacked />
      </div>

      <div className="section-head">
        <span className="label">clients</span>
        {instances.some((i) => i.ended_at && !i.rejoin_at) && (
          <button className="btn ghost sm" onClick={() => useStore.getState().clearEnded()}>clear ended</button>
        )}
      </div>
      <motion.div layout className="client-grid">
        <AnimatePresence initial={false}>
          {ordered.map((i) => <ClientCard key={i.id} inst={i} account={accounts.find((a) => a.id === i.account_id)} />)}
        </AnimatePresence>
      </motion.div>
    </div>
  );
}

function HomeActions() {
  const go = useStore((s) => s.go);
  const launchSandbox = useSandbox();
  return (
    <div className="row">
      <button className="btn" onClick={launchSandbox}><Icon name="sandbox" size={15} /> sandbox</button>
      <button className="btn primary" onClick={() => go("play")}><Icon name="play" size={13} /> launch</button>
    </div>
  );
}

export function useSandbox() {
  const settings = useStore((s) => s.settings);
  const launch = useStore((s) => s.launch);
  return () => {
    if (!settings) return;
    const l = settings.launch;
    void launch({
      accounts: [], sandbox: 1, target: {}, server_mode: "any", stagger_seconds: 0,
      options: { lightweight: l.lightweight, physics: l.physics, lua_memory_mib: l.lua_memory_mib, minutes: l.minutes, endless: l.endless, auto_rejoin: false },
    });
  };
}

function ClientCard({ inst, account }: { inst: Instance; account?: ReturnType<typeof useStore.getState>["accounts"][number] }) {
  const avatars = useStore((s) => s.avatars);
  const saved = useStore((s) => s.saved);
  const go = useStore((s) => s.go);
  const stop = useStore((s) => s.stop);
  const setTargets = useStore((s) => s.setTargets);
  const icon = [...saved.favorites, ...saved.recents].find((g) => g.place_id === inst.place_id)?.icon;
  const name = inst.sandbox ? "Local sandbox" : inst.display_name ?? inst.label;
  const ended = !!inst.ended_at;
  const uptime = (inst.ended_at ?? Date.now()) - (inst.connected_at ?? inst.started_at);
  return (
    <motion.article layout className={`card client ${ended ? "ended" : ""}`} initial={{ opacity: 0, y: 14 }} animate={{ opacity: 1, y: 0 }}
      exit={{ opacity: 0, scale: 0.97 }} transition={{ type: "spring", stiffness: 380, damping: 34 }}>
      <div className="client-top">
        <Avatar src={account ? avatars[account.user_id] : null} name={inst.sandbox ? "Sandbox" : accountLabel(account) || inst.label} size={38} ring={tagColor(inst.id)} />
        <div className="grow">
          <div className="client-name ellipsis">{name}</div>
          <div className="client-sub mono ellipsis">
            {inst.sandbox ? "official Luau VM · fixture world" : `@${inst.user_name ?? account?.name ?? "…"}${inst.job_id ? ` · ${shortJob(inst.job_id)}` : ""}`}
          </div>
        </div>
        <StatusPill status={inst.status} />
      </div>
      <div className="client-game">
        <span className="game-icon">{icon ? <img src={icon} alt="" /> : <Icon name={inst.sandbox ? "sandbox" : "play"} size={14} />}</span>
        <span className="ellipsis">{inst.game_name ?? (inst.place_id ? `Place ${inst.place_id}` : inst.private ? "Private server" : "—")}</span>
        {inst.place_id && <span className="mono faint" style={{ fontSize: 11 }}>{inst.place_id}</span>}
      </div>
      <div className="client-metrics">
        <div className="metric"><span className="label">memory</span><span className="metric-v"><b className="num">{ended ? "—" : mb(inst.rss)}</b>{!ended && <small>MB</small>}</span></div>
        <div className="metric"><span className="label">ping</span><span className="metric-v"><b className="num">{inst.rtt_ms != null && !ended ? Math.round(inst.rtt_ms) : "—"}</b>{inst.rtt_ms != null && !ended && <small>ms</small>}</span></div>
        <div className="metric"><span className="label">{ended ? "ran" : "uptime"}</span><span className="metric-v"><b className="num">{duration(uptime)}</b></span></div>
        <div className="spark"><Sparkline values={inst.ram.slice(-60)} width={112} height={34} color={tagColor(inst.id)} /></div>
      </div>
      {ended && inst.end_reason && <div className={`client-reason ${inst.failed ? "bad" : ""}`}>{inst.end_reason}</div>}
      {inst.rejoin_at && <div className="client-reason">Rejoining in {Math.max(0, Math.ceil((inst.rejoin_at - Date.now()) / 1000))} s</div>}
      <div className="client-actions">
        <button className="btn sm" disabled={ended} onClick={() => { setTargets([inst.id]); go("execute"); }}>
          <Icon name="code" size={14} /> run script
        </button>
        <button className="btn sm ghost" onClick={() => { useStore.getState().setConsoleFilter(inst.id); go("execute"); }}>
          <Icon name="terminal" size={14} /> output
        </button>
        <span className="grow" />
        {!ended ? (
          <button className="btn sm ghost danger" onClick={() => stop([inst.id])}><Icon name="logout" size={14} /> leave</button>
        ) : (
          <span className="mono faint" style={{ fontSize: 11 }}>#{inst.id}</span>
        )}
      </div>
    </motion.article>
  );
}

function HomeEmpty() {
  const go = useStore((s) => s.go);
  const accounts = useStore((s) => s.accounts);
  const saved = useStore((s) => s.saved);
  const info = useStore((s) => s.info);
  const launchSandbox = useSandbox();
  return (
    <div className="page home-empty">
      <div className="hero">
        <ParticleR size={340} />
        <h1 className="hero-title">
          no clients running<span className="accent">.</span>
        </h1>
        <p className="hero-sub">
          Launch any of your {accounts.length || ""} accounts into a game, or open a local sandbox to try scripts on the official Luau VM, no Roblox connection needed.
        </p>
        <div className="row" style={{ justifyContent: "center", marginTop: 26 }}>
          <button className="btn primary lg" onClick={() => go("play")}><Icon name="play" size={14} /> launch a client</button>
          <button className="btn lg" onClick={launchSandbox}><Icon name="sandbox" size={16} /> open a sandbox</button>
        </div>
        {!info?.worker_found && info && (
          <p className="mono" style={{ color: "var(--red)", fontSize: 12, marginTop: 18 }}>The Rove client worker was not found at {info.worker}</p>
        )}
      </div>
      {saved.recents.length > 0 && (
        <div className="hero-foot">
          <span className="label">recent</span>
          {saved.recents.slice(0, 4).map((g) => (
            <button key={g.place_id} className="hero-recent" onClick={() => { void useStore.getState().openGame(g.place_id); go("play"); }}>
              <span className="game-icon">{g.icon ? <img src={g.icon} alt="" /> : <Icon name="play" size={12} />}</span>
              <span className="ellipsis">{g.name}</span>
            </button>
          ))}
        </div>
      )}
    </div>
  );
}
