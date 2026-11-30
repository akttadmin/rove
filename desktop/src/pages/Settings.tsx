import { motion } from "motion/react";
import { useState, type ReactNode } from "react";
import { Range, Segmented, Switch } from "../components/Controls";
import { Icon, type IconName } from "../components/Icon";
import { ParticleR } from "../components/ParticleR";
import { call, errorText } from "../lib/ipc";
import { KEY_STORE } from "../lib/platform";
import { useStore } from "../lib/store";
import type { Accent, ServerMode } from "../lib/types";
import { startTour } from "../tour/state";

type Section = "launch" | "execution" | "appearance" | "security" | "about";
const SECTIONS: { id: Section; label: string; icon: IconName }[] = [
  { id: "launch", label: "Launching", icon: "play" },
  { id: "execution", label: "Execution", icon: "code" },
  { id: "appearance", label: "Appearance", icon: "sparkles" },
  { id: "security", label: "Security & data", icon: "shield" },
  { id: "about", label: "About", icon: "eye" },
];
const ACCENTS: { id: Accent; color: string }[] = [
  { id: "lavender", color: "#bca0ff" }, { id: "teal", color: "#85d5cb" }, { id: "rose", color: "#f6a5c0" },
  { id: "amber", color: "#eec98f" }, { id: "ice", color: "#a9c8ff" },
];

export function Settings() {
  const settings = useStore((s) => s.settings);
  const save = useStore((s) => s.saveSettings);
  const info = useStore((s) => s.info);
  const accounts = useStore((s) => s.accounts);
  const toast = useStore((s) => s.toast);
  const [section, setSection] = useState<Section>("launch");
  if (!settings) return null;
  const l = settings.launch;
  const x = settings.execution;
  const a = settings.appearance;
  return (
    <div className="page">
      <div className="page-head">
        <div>
          <h1 className="page-title">settings<span className="accent">.</span></h1>
          <div className="page-sub">Defaults for new launches, execution and how Rove looks.</div>
        </div>
      </div>
      <div className="settings">
        <nav className="settings-nav">
          {SECTIONS.map((s) => (
            <button key={s.id} className={section === s.id ? "on" : ""} onClick={() => setSection(s.id)}>
              {section === s.id && <motion.span layoutId="settings-pill" className="settings-pill" transition={{ type: "spring", stiffness: 500, damping: 40 }} />}
              <Icon name={s.icon} size={15} /> {s.label}
            </button>
          ))}
        </nav>
        <motion.div key={section} className="settings-body" initial={{ opacity: 0, y: 8 }} animate={{ opacity: 1, y: 0 }} transition={{ duration: 0.25 }}>
          {section === "launch" && (
            <Group title="New launches" note="The Play page starts from these; you can still change them per launch.">
              <Row title="Default server" desc="How a multi-account launch picks servers.">
                <Segmented<ServerMode> value={l.server_mode} onChange={(v) => save({ launch: { server_mode: v } })}
                  options={[{ value: "any", label: "any" }, { value: "same", label: "same" }, { value: "spread", label: "spread" }]} />
              </Row>
              <Row title="Auto-rejoin" desc="Rejoin after kicks, shutdowns and lost connections. Stops after 3 disconnects in 10 minutes.">
                <Switch on={l.auto_rejoin} onChange={(v) => save({ launch: { auto_rejoin: v } })} />
              </Row>
              <Row title="Physics" desc="Simulate your own character and parts you own.">
                <Switch on={l.physics} onChange={(v) => save({ launch: { physics: v } })} />
              </Row>
              <Row title="Lightweight" desc="Leave out visual and audio asset properties to save memory. Scripts can't read those properties.">
                <Switch on={l.lightweight} onChange={(v) => save({ launch: { lightweight: v } })} />
              </Row>
              <Row title={<>Luau memory <b className="mono accent">{l.lua_memory_mib} MB</b></>} desc="The script allocator's cap per client (process memory is separate).">
                <div style={{ width: 220 }}><Range value={l.lua_memory_mib} min={8} max={512} step={8} onChange={(v) => save({ launch: { lua_memory_mib: v } })} /></div>
              </Row>
              <Row title="Stay until I leave" desc="Clients have no session timer and stay in game until you press leave. With auto-rejoin on, a dropped client comes back by itself.">
                <Switch on={l.endless} onChange={(v) => save({ launch: { endless: v } })} />
              </Row>
              {!l.endless && (
                <Row title={<>Session length <b className="mono accent">{l.minutes} min</b></>} desc="Clients leave on their own after this long.">
                  <div style={{ width: 220 }}><Range value={l.minutes} min={1} max={60} onChange={(v) => save({ launch: { minutes: v } })} /></div>
                </Row>
              )}
              <Row title={<>Stagger <b className="mono accent">{l.stagger_seconds} s</b></>} desc="Pause between accounts in a batch launch.">
                <div style={{ width: 220 }}><Range value={l.stagger_seconds} min={0} max={30} onChange={(v) => save({ launch: { stagger_seconds: v } })} /></div>
              </Row>
            </Group>
          )}
          {section === "execution" && (
            <Group title="Execution">
              <Row title="Auto-execute" desc="Run scripts marked with ⚡ in every client as soon as its Luau is ready.">
                <Switch on={x.autoexec} onChange={(v) => save({ execution: { autoexec: v } })} />
              </Row>
              <Row title="Clear output on run" desc="Start each execution with an empty output window.">
                <Switch on={x.clear_on_run} onChange={(v) => save({ execution: { clear_on_run: v } })} />
              </Row>
            </Group>
          )}
          {section === "appearance" && (
            <Group title="Appearance">
              <Row title="Accent" desc="Used for highlights, charts and the R.">
                <div className="row" style={{ gap: 10 }}>
                  {ACCENTS.map((c) => (
                    <button key={c.id} className={`swatch big ${a.accent === c.id ? "on" : ""}`} style={{ background: c.color }} title={c.id}
                      onClick={() => save({ appearance: { accent: c.id } })} />
                  ))}
                </div>
              </Row>
              <Row title="Circle cursor" desc="The rove.wtf cursor ring. It steps aside over text and the editor.">
                <Switch on={a.cursor} onChange={(v) => save({ appearance: { cursor: v } })} />
              </Row>
              <Row title="Film grain" desc="A very light static grain, like the site.">
                <Switch on={a.grain} onChange={(v) => save({ appearance: { grain: v } })} />
              </Row>
              <Row title="Reduce motion" desc="Calmer transitions and a still R.">
                <Switch on={a.reduced_motion} onChange={(v) => save({ appearance: { reduced_motion: v } })} />
              </Row>
              <Row title="Sound effects" desc="Soft sounds when clients join, leave or fail, when a script runs, and in the setup wizard. The wizard's voice and music have their own buttons in the tour.">
                <Switch on={a.sounds !== false} onChange={(v) => save({ appearance: { sounds: v } })} />
              </Row>
            </Group>
          )}
          {section === "security" && (
            <>
              <Group title="Account vault">
                <Row title="Status" desc={info?.vault_error ?? `${accounts.length} accounts, encrypted with AES-256-GCM. The key lives in your ${KEY_STORE}, so a copied vault file can't be opened elsewhere.`}>
                  <span className={`pill ${info?.vault_error ? "bad" : "ok"}`}><Icon name={info?.vault_error ? "lock" : "shield"} size={12} />{info?.vault_error ? "locked" : "unlocked"}</span>
                </Row>
                <Row title="Sign-in handoff" desc="A client gets its account's cookie through a single-use, owner-only file that's deleted as soon as it has signed in. Cookies are never logged and only go to roblox.com.">
                  <span className="pill acc">one-time</span>
                </Row>
              </Group>
              <Group title="Data">
                <Row title="Data folder" desc={<span className="mono" style={{ fontSize: 12 }}>{info?.data_dir}</span>}>
                  <button className="btn sm" onClick={async () => { try { await call("open_data_dir"); } catch (e) { toast("error", "Could not open it", errorText(e)); } }}>
                    <Icon name="folder" size={14} /> open
                  </button>
                </Row>
              </Group>
            </>
          )}
          {section === "about" && (
            <div className="about">
              <ParticleR size={200} />
              <h2>rove <span className="faint">{info?.version}</span></h2>
              <p className="muted">A Roblox client in Rust, on the official Luau VM. This app manages accounts and runs Rove clients; each client is its own process.</p>
              <div className="about-grid mono">
                <span>client worker</span><span className={info?.worker_found ? "" : "bad"}>{info?.worker_found ? "found" : "missing"} · {info?.worker}</span>
                <span>platform</span><span>{info?.platform} · {info?.arch}</span>
                <span>website</span><span>rove.wtf</span>
              </div>
              <button className="btn" style={{ marginTop: 22 }} onClick={startTour}><Icon name="sparkles" size={14} /> replay the setup tour</button>
            </div>
          )}
        </motion.div>
      </div>
    </div>
  );
}

function Group({ title, note, children }: { title: string; note?: string; children: ReactNode }) {
  return (
    <section className="card set-group">
      <div className="set-group-head">
        <h3>{title}</h3>
        {note && <p>{note}</p>}
      </div>
      {children}
    </section>
  );
}

function Row({ title, desc, children }: { title: ReactNode; desc?: ReactNode; children: ReactNode }) {
  return (
    <div className="set-row">
      <div className="grow">
        <div className="set-title">{title}</div>
        {desc && <div className="set-desc">{desc}</div>}
      </div>
      <div className="set-control">{children}</div>
    </div>
  );
}
