import { AnimatePresence, motion } from "motion/react";
import { useCallback, useEffect, useState } from "react";
import { Avatar, Check, Empty, Segmented } from "../components/Controls";
import { Icon } from "../components/Icon";
import { compact, tagColor } from "../lib/format";
import { call, errorText } from "../lib/ipc";
import { accountLabel, live, useStore } from "../lib/store";
import type { Server } from "../lib/types";

type Sort = "full" | "empty" | "ping";

export function Servers() {
  const game = useStore((s) => s.game);
  const saved = useStore((s) => s.saved);
  const openGame = useStore((s) => s.openGame);
  const instances = useStore((s) => s.instances);
  const toast = useStore((s) => s.toast);
  const go = useStore((s) => s.go);
  const [servers, setServers] = useState<Server[]>([]);
  const [next, setNext] = useState<string | null>(null);
  const [loading, setLoading] = useState(false);
  const [sort, setSort] = useState<Sort>("full");
  const [joining, setJoining] = useState<Server | null>(null);

  const load = useCallback(async (cursor?: string | null) => {
    if (!game) return;
    setLoading(true);
    try {
      const page = await call<{ servers: Server[]; next: string | null }>("servers_list", { placeId: game.place_id, cursor: cursor ?? null });
      setServers((s) => (cursor ? [...s, ...page.servers] : page.servers));
      setNext(page.next);
    } catch (e) {
      toast("error", "Could not list servers", errorText(e));
    } finally {
      setLoading(false);
    }
  }, [game, toast]);

  useEffect(() => { void load(); }, [load]);

  if (!game) {
    return (
      <div className="page">
        <div className="page-head"><div><h1 className="page-title">servers<span className="accent">.</span></h1><div className="page-sub">Pick a game to browse its public servers.</div></div></div>
        {saved.recents.length + saved.favorites.length > 0 ? (
          <div className="tiles">
            {[...saved.favorites, ...saved.recents.filter((r) => !saved.favorites.some((f) => f.place_id === r.place_id))].slice(0, 12).map((g) => (
              <button key={g.place_id} className="tile" onClick={() => openGame(g.place_id)}>
                <span className="tile-art">{g.icon ? <img src={g.icon} alt="" /> : <span className="tile-fallback">{g.name.slice(0, 1)}</span>}</span>
                <span className="tile-name ellipsis">{g.name}</span>
                <span className="tile-meta mono"><span>{g.place_id}</span></span>
              </button>
            ))}
          </div>
        ) : (
          <div className="card" style={{ padding: 40 }}>
            <Empty icon="servers" title="No game selected" action={<button className="btn primary" onClick={() => go("play")}>find a game</button>}>Search for a game on the Play page first.</Empty>
          </div>
        )}
      </div>
    );
  }

  const mine = instances.filter((i) => live(i) && i.job_id);
  const sorted = [...servers].sort((a, b) =>
    sort === "full" ? b.playing - a.playing : sort === "empty" ? a.playing - b.playing : (a.ping ?? 9999) - (b.ping ?? 9999),
  );
  const best = servers.reduce<Server | null>((m, s) => (s.ping != null && s.playing < s.max_players && (!m || (m.ping ?? 9e9) > s.ping) ? s : m), null);
  const players = servers.reduce((n, s) => n + s.playing, 0);

  return (
    <div className="page">
      <div className="page-head">
        <div className="row" style={{ gap: 16, alignItems: "center" }}>
          <span className="game-icon xl">{game.icon ? <img src={game.icon} alt="" /> : <Icon name="play" size={18} />}</span>
          <div>
            <h1 className="page-title" style={{ fontSize: 36 }}>{game.name}</h1>
            <div className="page-sub">{servers.length} servers loaded · {compact(players)} players · {game.max_players} per server</div>
          </div>
        </div>
        <div className="row">
          <Segmented<Sort> value={sort} onChange={setSort} options={[{ value: "full", label: "fullest" }, { value: "empty", label: "emptiest" }, { value: "ping", label: "best ping" }]} />
          <button className="btn" onClick={() => load()} disabled={loading}><Icon name="refresh" size={15} className={loading ? "spin" : ""} /> refresh</button>
        </div>
      </div>
      <div className="card table">
        <div className="thead srv-grid">
          <span>#</span><span>players</span><span>ping</span><span>fps</span><span>server id</span><span>your clients</span><span />
        </div>
        {loading && !servers.length && Array.from({ length: 8 }, (_, i) => <div key={i} className="trow srv-grid"><span className="skel" style={{ height: 14, gridColumn: "1 / -1" }} /></div>)}
        {sorted.map((s, i) => {
          const here = mine.filter((m) => m.job_id === s.id);
          const fill = s.max_players ? s.playing / s.max_players : 0;
          return (
            <motion.div key={s.id} className="trow srv-grid" initial={{ opacity: 0 }} animate={{ opacity: 1 }} transition={{ delay: Math.min(i, 20) * 0.012 }}>
              <span className="mono faint">{i + 1}</span>
              <span className="row" style={{ gap: 10 }}>
                <span className="fill"><i style={{ width: `${fill * 100}%`, background: fill >= 1 ? "var(--red)" : fill > 0.8 ? "var(--amber)" : "var(--accent)" }} /></span>
                <span className="num">{s.playing}<span className="faint">/{s.max_players}</span></span>
              </span>
              <span className="num" style={{ color: s.ping == null ? "var(--faint)" : s.ping < 80 ? "var(--green)" : s.ping < 160 ? "var(--amber)" : "var(--red)" }}>
                {s.ping != null ? `${Math.round(s.ping)} ms` : "—"}
                {best?.id === s.id && <span className="pill ok" style={{ marginLeft: 8 }}>fastest</span>}
              </span>
              <span className="num muted">{s.fps != null ? Math.round(s.fps) : "—"}</span>
              <span className="row" style={{ gap: 6 }}>
                <span className="mono muted ellipsis" style={{ fontSize: 12 }}>{s.id}</span>
                <button className="iconbtn" title="Copy server ID" onClick={() => { void navigator.clipboard.writeText(s.id); toast("ok", "Server ID copied"); }}><Icon name="copy" size={13} /></button>
              </span>
              <span className="row" style={{ gap: 4 }}>
                {here.map((m) => <span key={m.id} className="mini-tag" style={{ borderColor: tagColor(m.id) }}>{m.display_name ?? m.label}</span>)}
              </span>
              <span style={{ textAlign: "right" }}>
                <button className="btn sm" disabled={s.playing >= s.max_players} onClick={() => setJoining(s)}>join <Icon name="arrowRight" size={13} /></button>
              </span>
            </motion.div>
          );
        })}
        {next && (
          <div style={{ padding: 14, textAlign: "center" }}>
            <button className="btn sm" onClick={() => load(next)} disabled={loading}>{loading ? "loading…" : "load more servers"}</button>
          </div>
        )}
        {!loading && servers.length === 0 && <div className="faint" style={{ padding: 22 }}>Roblox listed no public servers for this place.</div>}
      </div>
      <AnimatePresence>{joining && <JoinSheet server={joining} onClose={() => setJoining(null)} />}</AnimatePresence>
    </div>
  );
}

function JoinSheet({ server, onClose }: { server: Server; onClose: () => void }) {
  const accounts = useStore((s) => s.accounts).filter((a) => a.status !== "expired");
  const avatars = useStore((s) => s.avatars);
  const game = useStore((s) => s.game)!;
  const settings = useStore((s) => s.settings)!;
  const launch = useStore((s) => s.launch);
  const go = useStore((s) => s.go);
  const room = server.max_players - server.playing;
  const [picked, setPicked] = useState<string[]>(accounts.filter((a) => a.favorite).slice(0, room).map((a) => a.id));
  const l = settings.launch;
  const join = async () => {
    const ok = await launch({
      accounts: picked, sandbox: 0, server_mode: "job", stagger_seconds: l.stagger_seconds,
      target: { place_id: game.place_id, universe_id: game.universe_id, game_name: game.name, creator: game.creator, icon: game.icon, job_id: server.id },
      options: { lightweight: l.lightweight, physics: l.physics, lua_memory_mib: l.lua_memory_mib, minutes: l.minutes, endless: l.endless, auto_rejoin: l.auto_rejoin },
    });
    if (ok) { onClose(); go("home"); }
  };
  return (
    <motion.div className="scrim" initial={{ opacity: 0 }} animate={{ opacity: 1 }} exit={{ opacity: 0 }} onMouseDown={(e) => e.target === e.currentTarget && onClose()}>
      <motion.div className="modal" initial={{ y: 18, opacity: 0 }} animate={{ y: 0, opacity: 1 }} exit={{ y: 10, opacity: 0 }} transition={{ type: "spring", stiffness: 420, damping: 34 }}>
        <div className="modal-head">
          <h3>Join server</h3>
          <p className="mono" style={{ fontSize: 12 }}>{server.id} · {room} open {room === 1 ? "slot" : "slots"}</p>
        </div>
        <div className="modal-body">
          <div className="lp-accounts" style={{ maxHeight: 300 }}>
            {accounts.map((a) => {
              const on = picked.includes(a.id);
              return (
                <button key={a.id} className={`lp-acc ${on ? "on" : ""}`} onClick={() => setPicked((s) => (on ? s.filter((x) => x !== a.id) : s.length < room ? [...s, a.id] : s))}>
                  <Check on={on} />
                  <Avatar src={avatars[a.user_id]} name={accountLabel(a)} size={24} />
                  <span className="grow ellipsis">{accountLabel(a)}</span>
                  <span className="mono faint" style={{ fontSize: 11 }}>@{a.name}</span>
                </button>
              );
            })}
            {accounts.length === 0 && <div className="faint">Add an account first.</div>}
          </div>
        </div>
        <div className="modal-foot">
          <button className="btn ghost" onClick={onClose}>cancel</button>
          <button className="btn primary" disabled={!picked.length} onClick={join}>join with {picked.length || ""} {picked.length === 1 ? "account" : "accounts"}</button>
        </div>
      </motion.div>
    </motion.div>
  );
}
