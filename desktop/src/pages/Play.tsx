import { AnimatePresence, motion } from "motion/react";
import { useEffect, useMemo, useRef, useState } from "react";
import { Avatar, Check, Range, Segmented, Switch } from "../components/Controls";
import { Icon } from "../components/Icon";
import { compact } from "../lib/format";
import { useDebounced } from "../lib/hooks";
import { call, errorText } from "../lib/ipc";
import { detect } from "../lib/detect";
import { keys, modKey } from "../lib/platform";
import { accountLabel, useStore } from "../lib/store";
import type { GameCard, GameRef, Presence, ServerMode } from "../lib/types";
import { tourEmit } from "../tour/bus";

interface Follow {
  user_id: number;
  name: string;
  display_name: string;
  avatar: string | null;
  presence: Presence | null;
}

export function Play() {
  const settings = useStore((s) => s.settings);
  const accounts = useStore((s) => s.accounts);
  const avatars = useStore((s) => s.avatars);
  const presence = useStore((s) => s.presence);
  const game = useStore((s) => s.game);
  const setGame = useStore((s) => s.setGame);
  const openGame = useStore((s) => s.openGame);
  const saved = useStore((s) => s.saved);
  const launch = useStore((s) => s.launch);
  const toast = useStore((s) => s.toast);
  const go = useStore((s) => s.go);
  const batch = useStore((s) => s.batch);

  const [text, setText] = useState("");
  const detected = useMemo(() => detect(text), [text]);
  const query = useDebounced(detected.kind === "search" ? detected.query : "", 450);
  const [results, setResults] = useState<GameCard[] | null>(null);
  const [searching, setSearching] = useState(false);
  const [follow, setFollow] = useState<Follow | null>(null);
  const [privateLink, setPrivateLink] = useState<string | null>(null);
  const [picked, setPicked] = useState<string[]>(() => {
    try {
      const preset = JSON.parse(sessionStorage.getItem("rove:launch-accounts") ?? "null");
      sessionStorage.removeItem("rove:launch-accounts");
      if (Array.isArray(preset) && preset.length) return preset;
    } catch { /* ignore */ }
    return [];
  });
  const l = settings?.launch;
  const [mode, setMode] = useState<ServerMode>(l?.server_mode ?? "any");
  const [jobId, setJobId] = useState("");
  const [opts, setOpts] = useState(() => ({
    lightweight: l?.lightweight ?? false, physics: l?.physics ?? true, auto_rejoin: l?.auto_rejoin ?? true, endless: l?.endless ?? true,
    lua_memory_mib: l?.lua_memory_mib ?? 64, minutes: l?.minutes ?? 60, stagger: l?.stagger_seconds ?? 6,
  }));
  const [sandboxes, setSandboxes] = useState(1);
  const input = useRef<HTMLInputElement>(null);

  useEffect(() => {
    if (!picked.length && accounts.length) {
      const favs = accounts.filter((a) => a.favorite && a.status !== "expired").map((a) => a.id);
      setPicked(favs.length ? favs : accounts.filter((a) => a.status !== "expired").slice(0, 1).map((a) => a.id));
    }
  }, [accounts, picked.length]);

  // React to what was typed.
  useEffect(() => {
    setFollow(null);
    setPrivateLink(null);
    if (detected.kind === "place") {
      setResults(null);
      void openGame(detected.placeId);
      if (detected.jobId) { setMode("job"); setJobId(detected.jobId); }
    } else if (detected.kind === "job") {
      setMode("job");
      setJobId(detected.jobId);
    } else if (detected.kind === "private") {
      setResults(null);
      setPrivateLink(detected.link);
    } else if (detected.kind === "user") {
      setResults(null);
      call<Follow>("user_follow", { name: detected.name })
        .then((f) => {
          setFollow(f);
          if (f.presence?.place_id) {
            void openGame(f.presence.place_id);
            if (f.presence.job_id) { setMode("job"); setJobId(f.presence.job_id); }
          }
        })
        .catch((e) => toast("error", "Couldn't find that user", errorText(e)));
    } else if (detected.kind === "empty") {
      setResults(null);
    }
  }, [text]); // eslint-disable-line react-hooks/exhaustive-deps

  useEffect(() => {
    if (!query) return;
    let cancelled = false;
    setSearching(true);
    call<GameCard[]>("games_search", { query })
      .then((r) => !cancelled && setResults(r))
      .catch((e) => {
        if (cancelled) return;
        toast("error", "Search failed", errorText(e));
        tourEmit({ type: "search-error", message: errorText(e) });
      })
      .finally(() => !cancelled && setSearching(false));
    return () => { cancelled = true; };
  }, [query, toast]);

  const usable = accounts.filter((a) => a.status !== "expired");
  const groups = [...new Set(usable.map((a) => a.group).filter(Boolean))];
  const ready = (!!game || !!privateLink) && picked.length > 0 && (mode !== "job" || /^[0-9a-f-]{36}$/i.test(jobId));
  const busy = !!batch && !batch.done;
  useEffect(() => {
    tourEmit({ type: "play-state", game: !!game || !!privateLink, accounts: picked.length, ready });
  }, [game, privateLink, picked.length, ready]);

  const doLaunch = async () => {
    if (!ready) return;
    const ok = await launch({
      accounts: picked,
      sandbox: 0,
      target: privateLink
        ? { private_link: privateLink, game_name: game?.name ?? "Private server" }
        : { place_id: game!.place_id, universe_id: game!.universe_id, game_name: game!.name, creator: game!.creator, icon: game!.icon, job_id: mode === "job" ? jobId.trim().toLowerCase() : null },
      server_mode: mode,
      stagger_seconds: opts.stagger,
      options: { lightweight: opts.lightweight, physics: opts.physics, lua_memory_mib: opts.lua_memory_mib, minutes: opts.minutes, endless: opts.endless, auto_rejoin: opts.auto_rejoin },
    });
    if (ok) {
      tourEmit({ type: "launched", sandbox: false });
      toast("ok", `Launching ${picked.length} client${picked.length > 1 ? "s" : ""}`, privateLink ? "Private server" : game?.name);
      go("home");
    }
  };
  const doSandbox = async () => {
    const ok = await launch({
      accounts: [], sandbox: sandboxes, target: {}, server_mode: "any", stagger_seconds: 0,
      options: { lightweight: opts.lightweight, physics: opts.physics, lua_memory_mib: opts.lua_memory_mib, minutes: opts.minutes, endless: opts.endless, auto_rejoin: false },
    });
    if (ok) {
      tourEmit({ type: "launched", sandbox: true });
      go("execute");
    }
  };

  useEffect(() => {
    const key = (e: KeyboardEvent) => {
      if (modKey(e) && e.key === "Enter") { e.preventDefault(); void doLaunch(); }
    };
    window.addEventListener("keydown", key);
    return () => window.removeEventListener("keydown", key);
  });

  const pickGame = (g: GameCard | GameRef) => {
    setText(String(g.place_id));
    input.current?.blur();
  };
  const isFav = game ? saved.favorites.some((f) => f.place_id === game.place_id) : false;
  const toggleFav = async () => {
    if (!game) return;
    await call("game_favorite", { game: { place_id: game.place_id, universe_id: game.universe_id, name: game.name, creator: game.creator, icon: game.icon, last_played: 0 } });
    void useStore.getState().refreshSaved();
  };

  return (
    <div className="page">
      <div className="page-head">
        <div>
          <h1 className="page-title">play<span className="accent">.</span></h1>
          <div className="page-sub">Join any place with any of your accounts, one at a time or all at once.</div>
        </div>
      </div>
      <div className="play-grid">
        <div className="play-main">
          <div className="omnibox" data-tour="omnibox">
            <Icon name="search" size={18} />
            <input ref={input} value={text} onChange={(e) => setText(e.target.value)} spellCheck={false} autoFocus
              placeholder="Place ID, game link, share link, server ID, @username, or search games" />
            <AnimatePresence>
              {detected.kind !== "empty" && (
                <motion.span key={detected.label} className="detect" initial={{ opacity: 0, scale: 0.9 }} animate={{ opacity: 1, scale: 1 }} exit={{ opacity: 0 }}>
                  {searching ? "searching…" : detected.label}
                </motion.span>
              )}
            </AnimatePresence>
            {text && <button className="iconbtn" onClick={() => { setText(""); setGame(null); setJobId(""); input.current?.focus(); }}><Icon name="x" size={14} /></button>}
          </div>

          {follow && (
            <motion.div className="card follow" initial={{ opacity: 0, y: 8 }} animate={{ opacity: 1, y: 0 }}>
              <Avatar src={follow.avatar} name={follow.display_name} size={44} />
              <div className="grow">
                <div style={{ fontWeight: 600 }}>{follow.display_name} <span className="faint mono" style={{ fontSize: 12 }}>@{follow.name}</span></div>
                <div className="muted" style={{ fontSize: 13 }}>
                  {!follow.presence ? "Presence needs a signed-in account." :
                    follow.presence.kind === 2 ? (follow.presence.job_id ? `In ${follow.presence.location || "a game"}. Their server is selected below.` : `In ${follow.presence.location || "a game"}, but their server is private to you.`) :
                    follow.presence.kind === 1 ? "Online, not in a game." : "Offline."}
                </div>
              </div>
            </motion.div>
          )}

          {privateLink && (
            <motion.div className="card private" initial={{ opacity: 0, y: 8 }} animate={{ opacity: 1, y: 0 }}>
              <span className="game-icon lg"><Icon name="lock" size={20} /></span>
              <div className="grow">
                <div style={{ fontWeight: 600 }}>Private server link</div>
                <div className="muted" style={{ fontSize: 13 }}>Each account resolves the invite with Roblox when it joins. The link's code is never logged.</div>
              </div>
            </motion.div>
          )}

          <AnimatePresence mode="wait">
            {results && detected.kind === "search" ? (
              <motion.div key="results" className="tiles" initial={{ opacity: 0 }} animate={{ opacity: 1 }} exit={{ opacity: 0 }}>
                {results.length === 0 && !searching && <div className="faint" style={{ padding: 12 }}>No games found.</div>}
                {results.map((g, i) => (
                  <motion.button key={g.place_id} className="tile" onClick={() => pickGame(g)}
                    initial={{ opacity: 0, y: 10 }} animate={{ opacity: 1, y: 0 }} transition={{ delay: Math.min(i, 12) * 0.025 }}>
                    <span className="tile-art">{g.icon ? <img src={g.icon} alt="" /> : <span className="tile-fallback">{g.name.slice(0, 1)}</span>}</span>
                    <span className="tile-name ellipsis">{g.name}</span>
                    <span className="tile-meta mono">
                      <span>{compact(g.players)} playing</span>
                      {g.approval != null && <span>{Math.round(g.approval)}%</span>}
                    </span>
                  </motion.button>
                ))}
              </motion.div>
            ) : game && !privateLink ? (
              <motion.div key={`game-${game.place_id}`} className="game-hero card" initial={{ opacity: 0, y: 10 }} animate={{ opacity: 1, y: 0 }} exit={{ opacity: 0 }}>
                <div className={`gh-art ${game.thumbnail ? "" : "none"}`}>
                  {game.thumbnail ? <img src={game.thumbnail} alt="" /> : <div className="gh-art-fallback" />}
                  <div className="gh-shade" />
                </div>
                <div className="gh-body">
                  <div className="row" style={{ gap: 14, alignItems: "flex-start" }}>
                    <span className="game-icon xl">{game.icon ? <img src={game.icon} alt="" /> : <Icon name="play" size={18} />}</span>
                    <div className="grow">
                      <h2 className="gh-title">{game.name}</h2>
                      <div className="muted">by {game.creator}{game.verified && <span className="accent"> ✓</span>} · {game.genre || "Experience"}</div>
                    </div>
                    <button className={`iconbtn ${isFav ? "on" : ""}`} onClick={toggleFav} title="Favorite"><Icon name={isFav ? "starFill" : "star"} size={17} /></button>
                  </div>
                  <div className="gh-stats">
                    <div><b className="num">{compact(game.playing)}</b><span>playing</span></div>
                    <div><b className="num">{compact(game.visits)}</b><span>visits</span></div>
                    <div><b className="num">{game.approval != null ? `${Math.round(game.approval)}%` : "—"}</b><span>rating</span></div>
                    <div><b className="num">{game.max_players || "—"}</b><span>per server</span></div>
                    <div><b className="num mono" style={{ fontSize: 15 }}>{game.place_id}</b><span>place id</span></div>
                  </div>
                  {game.description && <p className="gh-desc">{game.description.slice(0, 280)}{game.description.length > 280 ? "…" : ""}</p>}
                  <div className="row">
                    <button className="btn sm" onClick={() => go("servers")}><Icon name="servers" size={14} /> browse servers</button>
                  </div>
                </div>
              </motion.div>
            ) : (
              <motion.div key="saved" initial={{ opacity: 0 }} animate={{ opacity: 1 }} exit={{ opacity: 0 }}>
                <SavedRow title="favorites" games={saved.favorites} onPick={pickGame} empty="Star a game to keep it here." />
                <SavedRow title="recent" games={saved.recents} onPick={pickGame} empty="Games you launch show up here." />
              </motion.div>
            )}
          </AnimatePresence>
        </div>

        <aside className="card launch-panel" data-tour="launch-panel">
          <div className="lp-scroll">
          <div className="lp-section">
            <div className="lp-head">
              <span className="label">accounts</span>
              <span className="row" style={{ gap: 4 }}>
                <button className="link-btn" onClick={() => setPicked(usable.map((a) => a.id))}>all</button>
                {groups.slice(0, 3).map((g) => (
                  <button key={g} className="link-btn" onClick={() => setPicked(usable.filter((a) => a.group === g).map((a) => a.id))}>{g}</button>
                ))}
                <button className="link-btn" onClick={() => setPicked([])}>none</button>
              </span>
            </div>
            <div className="lp-accounts">
              {usable.length === 0 && (
                <div className="faint" style={{ padding: "10px 4px", fontSize: 13 }}>
                  No accounts yet. <button className="link-btn" onClick={() => go("accounts")}>Add one</button> or open a sandbox below.
                </div>
              )}
              {usable.map((a) => {
                const on = picked.includes(a.id);
                const p = presence[a.user_id];
                return (
                  <button key={a.id} className={`lp-acc ${on ? "on" : ""}`} onClick={() => setPicked((s) => (on ? s.filter((x) => x !== a.id) : [...s, a.id]))}>
                    <Check on={on} />
                    <Avatar src={avatars[a.user_id]} name={accountLabel(a)} size={24} />
                    <span className="grow ellipsis">{accountLabel(a)}</span>
                    <span className={`dot ${p?.kind === 2 ? "live" : p?.kind === 1 ? "busy" : ""}`} />
                  </button>
                );
              })}
            </div>
          </div>
          <div className="lp-section">
            <div className="lp-head"><span className="label">server</span></div>
            <Segmented<ServerMode> value={mode} onChange={setMode} options={[
              { value: "any", label: "any" }, { value: "same", label: "same" }, { value: "spread", label: "spread" }, { value: "job", label: "by id" },
            ]} />
            <div className="lp-hint">
              {mode === "any" && "Roblox picks a server for each account."}
              {mode === "same" && "Everyone joins one server with room for all of them, or follows the first account in."}
              {mode === "spread" && "Each account gets a different server, emptiest first."}
              {mode === "job" && (
                <input className="input mono" value={jobId} onChange={(e) => setJobId(e.target.value)} placeholder="server (job) ID" spellCheck={false} />
              )}
            </div>
          </div>
          <div className="lp-section">
            <div className="lp-head"><span className="label">options</span></div>
            <div className="opt"><span>Auto-rejoin<small>after kicks and disconnects</small></span><Switch on={opts.auto_rejoin} onChange={(v) => setOpts({ ...opts, auto_rejoin: v })} /></div>
            <div className="opt"><span>Physics<small>simulate your character</small></span><Switch on={opts.physics} onChange={(v) => setOpts({ ...opts, physics: v })} /></div>
            <div className="opt"><span>Lightweight<small>skip visual and audio assets</small></span><Switch on={opts.lightweight} onChange={(v) => setOpts({ ...opts, lightweight: v })} /></div>
            <div className="opt col"><span>Luau memory <b className="mono">{opts.lua_memory_mib} MB</b></span><Range value={opts.lua_memory_mib} min={8} max={512} step={8} onChange={(v) => setOpts({ ...opts, lua_memory_mib: v })} /></div>
            <div className="opt"><span>Stay until I leave<small>no timer, leaves only when you say</small></span><Switch on={opts.endless} onChange={(v) => setOpts({ ...opts, endless: v })} /></div>
            {!opts.endless && (<div className="opt col"><span>Session <b className="mono">{opts.minutes} min</b></span><Range value={opts.minutes} min={1} max={60} onChange={(v) => setOpts({ ...opts, minutes: v })} /></div>)}
            {picked.length > 1 && <div className="opt col"><span>Stagger <b className="mono">{opts.stagger} s</b></span><Range value={opts.stagger} min={0} max={30} onChange={(v) => setOpts({ ...opts, stagger: v })} /></div>}
          </div>
          </div>
          <div className="lp-foot">
            <button className="btn primary lg launch-btn" disabled={!ready || busy} onClick={doLaunch}>
              <Icon name="play" size={14} />
              {busy ? "launching…" : picked.length > 1 ? `launch ${picked.length} clients` : "launch"}
              <span className="k">{keys("⌘↵")}</span>
            </button>
            <div className="row sandbox-row">
              <button className="btn" data-tour="sandbox-button" onClick={doSandbox}><Icon name="sandbox" size={15} /> sandbox</button>
              <div className="stepper">
                <button onClick={() => setSandboxes(Math.max(1, sandboxes - 1))}>−</button>
                <span className="mono">{sandboxes}</span>
                <button onClick={() => setSandboxes(Math.min(16, sandboxes + 1))}>+</button>
              </div>
            </div>
          </div>
        </aside>
      </div>
    </div>
  );
}

function SavedRow({ title, games, onPick, empty }: { title: string; games: GameRef[]; onPick: (g: GameRef) => void; empty: string }) {
  return (
    <div style={{ marginTop: 26 }}>
      <div className="section-head"><span className="label">{title}</span></div>
      {games.length === 0 ? (
        <div className="faint" style={{ fontSize: 13 }}>{empty}</div>
      ) : (
        <div className="tiles">
          {games.slice(0, 8).map((g) => (
            <button key={g.place_id} className="tile" onClick={() => onPick(g)}>
              <span className="tile-art">{g.icon ? <img src={g.icon} alt="" /> : <span className="tile-fallback">{g.name.slice(0, 1)}</span>}</span>
              <span className="tile-name ellipsis">{g.name}</span>
              <span className="tile-meta mono"><span>{g.place_id}</span></span>
            </button>
          ))}
        </div>
      )}
    </div>
  );
}
