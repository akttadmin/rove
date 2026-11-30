import { AnimatePresence, motion, Reorder } from "motion/react";
import { useEffect, useMemo, useState } from "react";
import { Avatar, Check, Empty, Modal } from "../components/Controls";
import { Icon } from "../components/Icon";
import { ACCOUNT_COLORS, ago, compact } from "../lib/format";
import { call, errorText } from "../lib/ipc";
import { IS_MAC, KEY_STORE } from "../lib/platform";
import { accountLabel, useStore } from "../lib/store";
import type { Account } from "../lib/types";
import { cookieProblem, tourEmit } from "../tour/bus";

const PRESENCE = ["offline", "online", "in game", "in Studio", "invisible"];

export function Accounts() {
  const accounts = useStore((s) => s.accounts);
  const avatars = useStore((s) => s.avatars);
  const presence = useStore((s) => s.presence);
  const setAccounts = useStore((s) => s.setAccounts);
  const toast = useStore((s) => s.toast);
  const info = useStore((s) => s.info);
  const [query, setQuery] = useState("");
  const [group, setGroup] = useState<string>("all");
  const [selected, setSelected] = useState<string[]>([]);
  const [adding, setAdding] = useState(false);
  const [editing, setEditing] = useState<Account[] | null>(null);
  const [proxying, setProxying] = useState<Account[] | null>(null);
  const [checking, setChecking] = useState(false);

  useEffect(() => {
    const open = () => setAdding(true);
    window.addEventListener("rove:add-account", open);
    return () => window.removeEventListener("rove:add-account", open);
  }, []);

  const groups = useMemo(() => [...new Set(accounts.map((a) => a.group).filter(Boolean))].sort(), [accounts]);
  const shown = accounts.filter((a) => {
    if (group === "favorites" && !a.favorite) return false;
    if (group !== "all" && group !== "favorites" && a.group !== group) return false;
    const q = query.trim().toLowerCase();
    return !q || [a.name, a.display_name, a.alias, a.note, a.group, String(a.user_id)].some((f) => f.toLowerCase().includes(q));
  });
  const reorderable = group === "all" && !query.trim();
  const valid = accounts.filter((a) => a.status === "valid").length;
  const robux = accounts.reduce((s, a) => s + (a.robux ?? 0), 0);

  const checkAll = async (ids: string[] = []) => {
    setChecking(true);
    try {
      const list = await call<Account[]>("accounts_check", { ids });
      setAccounts(list);
      const expired = list.filter((a) => a.status === "expired").length;
      toast(expired ? "error" : "ok", expired ? `${expired} sign-in${expired > 1 ? "s have" : " has"} expired` : "Every sign-in is valid");
    } catch (e) {
      toast("error", "Could not check sign-ins", errorText(e));
    } finally {
      setChecking(false);
    }
  };
  const remove = async (ids: string[]) => {
    try {
      setAccounts(await call<Account[]>("accounts_remove", { ids }));
      setSelected([]);
      toast("ok", `Removed ${ids.length} account${ids.length > 1 ? "s" : ""}`);
    } catch (e) {
      toast("error", "Could not remove", errorText(e));
    }
  };
  const toggleFav = async (a: Account) => {
    setAccounts(await call<Account[]>("accounts_update", { ids: [a.id], patch: { favorite: !a.favorite } }));
  };
  const launchSelected = (ids: string[]) => {
    sessionStorage.setItem("rove:launch-accounts", JSON.stringify(ids));
    useStore.getState().go("play");
  };

  if (info?.vault_error) {
    return (
      <div className="page">
        <Empty icon="lock" title="The vault is locked" action={<button className="btn primary" onClick={async () => {
          try { await call("vault_retry"); useStore.setState({ info: { ...info, vault_error: null } }); void useStore.getState().refreshAccounts(); }
          catch (e) { toast("error", "Still locked", errorText(e)); }
        }}>try again</button>}>
          {info.vault_error}. Rove keeps the vault key in your {KEY_STORE}{IS_MAC ? "; allow access when macOS asks" : ""}.
        </Empty>
      </div>
    );
  }

  return (
    <div className="page">
      <div className="page-head">
        <div>
          <h1 className="page-title">accounts<span className="accent">.</span></h1>
          <div className="page-sub">
            {accounts.length} saved · {valid} signed in · <span className="num">{compact(robux)}</span> Robux in total
          </div>
        </div>
        <div className="row">
          <button className="btn" onClick={() => checkAll()} disabled={checking || !accounts.length}>
            <Icon name="refresh" size={15} className={checking ? "spin" : ""} /> {checking ? "checking…" : "check sign-ins"}
          </button>
          <button className="btn primary" data-tour="add-account" onClick={() => setAdding(true)}><Icon name="plus" size={15} /> add accounts</button>
        </div>
      </div>

      <div className="toolbar">
        <div className="search" style={{ width: 280 }}>
          <Icon name="search" size={15} />
          <input className="input" placeholder="Filter by name, alias, note, id…" value={query} onChange={(e) => setQuery(e.target.value)} />
        </div>
        <div className="chips">
          {["all", "favorites", ...groups].map((g) => (
            <button key={g} className={`chip ${group === g ? "on" : ""}`} onClick={() => setGroup(g)}>
              {g === "favorites" ? <><Icon name="starFill" size={11} /> favorites</> : g}
              <span className="chip-n">{g === "all" ? accounts.length : g === "favorites" ? accounts.filter((a) => a.favorite).length : accounts.filter((a) => a.group === g).length}</span>
            </button>
          ))}
        </div>
        <AnimatePresence>
          {selected.length > 0 && (
            <motion.div className="bulk" initial={{ opacity: 0, x: 10 }} animate={{ opacity: 1, x: 0 }} exit={{ opacity: 0, x: 10 }}>
              <span className="mono muted" style={{ fontSize: 12 }}>{selected.length} selected</span>
              <button className="btn sm" onClick={() => launchSelected(selected)}><Icon name="play" size={12} /> launch</button>
              <button className="btn sm" onClick={() => setEditing(accounts.filter((a) => selected.includes(a.id)))}><Icon name="edit" size={13} /> edit</button>
              <button className="btn sm" onClick={() => setProxying(accounts.filter((a) => selected.includes(a.id)))}><Icon name="shield" size={13} /> proxy</button>
              <button className="btn sm" onClick={() => checkAll(selected)}><Icon name="refresh" size={13} /> check</button>
              <button className="btn sm danger" onClick={() => remove(selected)}><Icon name="trash" size={13} /> remove</button>
            </motion.div>
          )}
        </AnimatePresence>
      </div>

      {accounts.length === 0 ? (
        <div className="card" style={{ padding: "54px 20px" }}>
          <Empty icon="users" title="No accounts yet" action={<button className="btn primary" onClick={() => setAdding(true)}><Icon name="plus" size={15} /> add your first account</button>}>
            Paste a .ROBLOSECURITY cookie for each account. Rove checks it with Roblox, then keeps it in an encrypted vault whose key lives in your {KEY_STORE}.
          </Empty>
        </div>
      ) : (
        <div className="card table">
          <div className="thead acc-grid">
            <Check on={selected.length > 0 && selected.length === shown.length} onClick={() => setSelected(selected.length === shown.length ? [] : shown.map((a) => a.id))} />
            <span />
            <span>account</span>
            <span>group</span>
            <span>presence</span>
            <span>robux</span>
            <span>sign-in</span>
            <span />
          </div>
          <Reorder.Group as="div" axis="y" values={shown.map((a) => a.id)}
            onReorder={(ids: string[]) => {
              if (!reorderable) return;
              const next = ids.map((id, i) => ({ ...accounts.find((a) => a.id === id)!, order: i }));
              setAccounts(next);
              void call("accounts_reorder", { ids });
            }}>
            {shown.map((a) => {
              const p = presence[a.user_id];
              return (
                <Reorder.Item as="div" key={a.id} value={a.id} dragListener={reorderable} className={`trow acc-grid ${selected.includes(a.id) ? "sel" : ""}`}
                  whileDrag={{ scale: 1.01, boxShadow: "0 20px 50px -20px #000", background: "var(--bg-3)" }}>
                  <Check on={selected.includes(a.id)} onClick={() => setSelected((s) => (s.includes(a.id) ? s.filter((x) => x !== a.id) : [...s, a.id]))} />
                  <span className="acc-tag" style={{ background: a.color || "transparent" }} />
                  <div className="row" style={{ gap: 12, minWidth: 0 }}>
                    <Avatar src={avatars[a.user_id]} name={accountLabel(a)} size={34} />
                    <div style={{ minWidth: 0 }}>
                      <div className="row" style={{ gap: 7 }}>
                        <span className="acc-name ellipsis">{accountLabel(a)}</span>
                        {a.alias && <span className="faint ellipsis" style={{ fontSize: 12.5 }}>{a.display_name}</span>}
                      </div>
                      <div className="mono faint ellipsis" style={{ fontSize: 11.5 }}>@{a.name} · {a.user_id}{a.proxy ? ` · via ${a.proxy}` : ""}{a.note ? ` · ${a.note}` : ""}</div>
                    </div>
                  </div>
                  <span className="muted ellipsis">{a.group || <span className="faint">—</span>}</span>
                  <span className="row" style={{ gap: 8, minWidth: 0 }}>
                    <span className={`dot ${p?.kind === 2 ? "live" : p?.kind === 1 ? "busy" : p?.kind === 3 ? "warm" : ""}`} />
                    <span className="ellipsis muted">{p ? (p.kind === 2 && p.location ? p.location : PRESENCE[p.kind] ?? "offline") : "—"}</span>
                  </span>
                  <span className="num muted">{a.robux == null ? "—" : a.robux.toLocaleString()}</span>
                  <span>
                    <span className={`pill ${a.status === "valid" ? "ok" : a.status === "expired" ? "bad" : ""}`}>{a.status === "valid" ? "valid" : a.status}</span>
                    <span className="mono faint" style={{ fontSize: 11, marginLeft: 8 }}>{ago(a.checked_at)}</span>
                  </span>
                  <span className="row-actions">
                    <button className={`iconbtn ${a.favorite ? "on" : ""}`} onClick={() => toggleFav(a)} title="Favorite"><Icon name={a.favorite ? "starFill" : "star"} size={15} /></button>
                    <button className="iconbtn" onClick={() => launchSelected([a.id])} title="Launch"><Icon name="play" size={13} /></button>
                    <button className={`iconbtn ${a.proxy ? "on" : ""}`} onClick={() => setProxying([a])} title={a.proxy ? `Proxy: ${a.proxy}` : "Assign a proxy"}><Icon name="shield" size={14} /></button>
                    <button className="iconbtn" onClick={() => setEditing([a])} title="Edit"><Icon name="edit" size={15} /></button>
                  </span>
                </Reorder.Item>
              );
            })}
          </Reorder.Group>
          {shown.length === 0 && <div className="faint" style={{ padding: 22 }}>No accounts match.</div>}
        </div>
      )}
      <AddAccounts open={adding} onClose={() => setAdding(false)} groups={groups} />
      <ProxyAccounts targets={proxying} onClose={() => setProxying(null)} />
      <EditAccounts targets={editing} onClose={() => setEditing(null)} groups={groups} onRemove={(ids) => { setEditing(null); void remove(ids); }} />
    </div>
  );
}

function AddAccounts({ open, onClose, groups }: { open: boolean; onClose: () => void; groups: string[] }) {
  const setAccounts = useStore((s) => s.setAccounts);
  const refreshInfo = useStore((s) => s.refreshAccountInfo);
  const [text, setText] = useState("");
  const [group, setGroup] = useState("");
  const [proxy, setProxy] = useState("");
  const [busy, setBusy] = useState(false);
  const [results, setResults] = useState<{ ok: boolean; name?: string; display_name?: string; error?: string; updated?: boolean }[] | null>(null);
  const cookies = text.split(/\n+/).map((l) => l.trim()).filter(Boolean);
  useEffect(() => {
    if (open) { setText(""); setResults(null); }
  }, [open]);
  // Tell the tour whether the box looks right: a count and a problem kind only.
  useEffect(() => {
    if (!open) return;
    const problems = cookies.map(cookieProblem).filter(Boolean);
    tourEmit({ type: "cookie-draft", lines: cookies.length, problem: problems[0] ?? null });
  }, [text, open]); // eslint-disable-line react-hooks/exhaustive-deps
  const submit = async () => {
    setBusy(true);
    tourEmit({ type: "account-checking" });
    try {
      const res = await call<typeof results>("accounts_add", { cookies, group: group.trim() || null, proxy: proxy.trim() || null });
      setResults(res);
      tourEmit({ type: "account-results", results: (res ?? []).map((r) => ({ ok: r.ok, name: r.display_name || r.name, error: r.error })) });
      setAccounts(await call<Account[]>("accounts_list"));
      void refreshInfo();
      setText("");
    } catch (e) {
      setResults([{ ok: false, error: errorText(e) }]);
      tourEmit({ type: "account-results", results: [{ ok: false, error: errorText(e) }] });
    } finally {
      setBusy(false);
    }
  };
  return (
    <Modal open={open} onClose={onClose} width={620} title="Add accounts"
      subtitle="Paste one .ROBLOSECURITY cookie per line. Each is checked with Roblox before it's saved to the encrypted vault."
      footer={<>
        <button className="btn ghost" data-tour="add-done" onClick={onClose}>{results ? "done" : "cancel"}</button>
        <button className="btn primary" disabled={!cookies.length || busy} onClick={submit}>
          {busy ? "checking with Roblox…" : `add ${cookies.length || ""} account${cookies.length === 1 ? "" : "s"}`}
        </button>
      </>}>
      <textarea className="textarea" data-tour="cookie-input" rows={6} value={text} onChange={(e) => setText(e.target.value)} spellCheck={false} data-native-cursor
        placeholder={"_|WARNING:-DO-NOT-SHARE-THIS.--Sharing-this-will-allow-someone-to-log-in-as-you…\n_|WARNING:-DO-NOT-SHARE-THIS.--…"} />
      <label className="field">
        <span>Group (optional)</span>
        <input className="input" list="rove-groups" value={group} onChange={(e) => setGroup(e.target.value)} placeholder="e.g. alts" />
        <datalist id="rove-groups">{groups.map((g) => <option key={g} value={g} />)}</datalist>
      </label>
      <label className="field">
        <span>SOCKS5 proxy (optional)</span>
        <input className="input mono" value={proxy} onChange={(e) => setProxy(e.target.value)} placeholder="socks5://user:pass@host:1080" spellCheck={false} data-native-cursor />
      </label>
      <div className="note-row">
        <Icon name="shield" size={14} />
        <span>Cookies are encrypted with AES-256-GCM; the key is stored in your {KEY_STORE}. They're only ever sent to roblox.com.</span>
      </div>
      {results && (
        <div className="results">
          {results.map((r, i) => (
            <div key={i} className="row result">
              <span style={{ color: r.ok ? "var(--green)" : "var(--red)" }}><Icon name={r.ok ? "check" : "x"} size={14} /></span>
              <span className="grow ellipsis">{r.ok ? <>{r.display_name} <span className="faint mono">@{r.name}</span>{r.updated && <span className="faint"> · sign-in updated</span>}</> : r.error}</span>
            </div>
          ))}
        </div>
      )}
    </Modal>
  );
}

type ProxyCheck = { ok: boolean; proxy: string; ms: number | null; udp: boolean; error: string | null };

/** Assign SOCKS5 proxies: one per line, given to the accounts in order (cycling). */
function ProxyAccounts({ targets, onClose }: { targets: Account[] | null; onClose: () => void }) {
  const setAccounts = useStore((s) => s.setAccounts);
  const toast = useStore((s) => s.toast);
  const [text, setText] = useState("");
  const [busy, setBusy] = useState(false);
  const [check, setCheck] = useState<ProxyCheck | null>(null);
  const [checking, setChecking] = useState(false);
  const single = targets?.length === 1 ? targets[0] : null;
  const lines = text.split(/\n+/).map((l) => l.trim()).filter(Boolean);
  useEffect(() => {
    if (targets) { setText(""); setCheck(null); }
  }, [targets]);
  const save = async (proxies: string[]) => {
    if (!targets) return;
    setBusy(true);
    try {
      setAccounts(await call<Account[]>("accounts_set_proxy", { ids: targets.map((t) => t.id), proxies }));
      toast("ok", proxies.length ? `Proxy assigned to ${targets.length} account${targets.length > 1 ? "s" : ""}` : "Proxy removed", "Applies from each account's next launch");
      onClose();
    } catch (e) {
      toast("error", "Proxy not saved", errorText(e));
    } finally {
      setBusy(false);
    }
  };
  const test = async () => {
    setChecking(true);
    setCheck(null);
    try {
      setCheck(await call<ProxyCheck>("proxy_check", lines[0] ? { proxy: lines[0] } : { id: single?.id }));
    } catch (e) {
      setCheck({ ok: false, proxy: "", ms: null, udp: false, error: errorText(e) });
    } finally {
      setChecking(false);
    }
  };
  const current = targets?.filter((t) => t.proxy) ?? [];
  return (
    <Modal open={!!targets} onClose={onClose} width={600}
      title={single ? `Proxy for ${accountLabel(single)}` : `Proxies for ${targets?.length} accounts`}
      subtitle={single
        ? (single.proxy ? `Currently via ${single.proxy}${single.proxy_auth ? " (with login)" : ""}.` : "Currently connecting directly.")
        : "One proxy per line, assigned in order. Fewer proxies than accounts? They repeat."}
      footer={<>
        {current.length > 0 && <button className="btn ghost danger" style={{ marginRight: "auto" }} disabled={busy} onClick={() => save([])}><Icon name="x" size={14} /> remove proxy</button>}
        <button className="btn ghost" disabled={checking || (!lines[0] && !single?.proxy)} onClick={test}>
          <Icon name="refresh" size={13} className={checking ? "spin" : ""} /> {checking ? "testing…" : "test"}
        </button>
        <button className="btn ghost" onClick={onClose}>cancel</button>
        <button className="btn primary" disabled={!lines.length || busy} onClick={() => save(lines)}>save</button>
      </>}>
      <textarea className="textarea" rows={single ? 2 : 5} value={text} onChange={(e) => setText(e.target.value)} spellCheck={false} data-native-cursor
        placeholder={"socks5://user:pass@host:1080\nhost:1080:user:pass"} />
      <div className="note-row">
        <Icon name="shield" size={14} />
        <span>
          SOCKS5 only. Everything the account's client sends goes through its proxy: sign-in, joining, scripts and game traffic. If the proxy fails, the client fails too and won't fall back to your own connection.
          Roblox game traffic is UDP, so the proxy needs UDP support (many residential proxies are TCP-only). Proxy logins are kept in the encrypted vault.
        </span>
      </div>
      {check && (
        <div className="results">
          <div className="row result">
            <span style={{ color: check.ok && check.udp ? "var(--green)" : check.ok ? "var(--amber, #e8c391)" : "var(--red)" }}>
              <Icon name={check.ok ? "check" : "x"} size={14} />
            </span>
            <span className="grow ellipsis">
              {check.ok ? <>Reached Roblox via <span className="mono">{check.proxy}</span> in {check.ms} ms · UDP {check.udp ? "supported" : "not supported"}</> : check.error}
            </span>
          </div>
          {check.ok && check.error && <div className="faint" style={{ fontSize: 12.5, padding: "4px 0 0 24px" }}>{check.error}</div>}
        </div>
      )}
    </Modal>
  );
}

function EditAccounts({ targets, onClose, groups, onRemove }: { targets: Account[] | null; onClose: () => void; groups: string[]; onRemove: (ids: string[]) => void }) {
  const setAccounts = useStore((s) => s.setAccounts);
  const toast = useStore((s) => s.toast);
  const single = targets?.length === 1 ? targets[0] : null;
  const [alias, setAlias] = useState("");
  const [note, setNote] = useState("");
  const [group, setGroup] = useState("");
  const [color, setColor] = useState("");
  useEffect(() => {
    if (!targets) return;
    setAlias(single?.alias ?? "");
    setNote(single?.note ?? "");
    setGroup(single?.group ?? (targets.every((t) => t.group === targets[0].group) ? targets[0].group : ""));
    setColor(single?.color ?? "");
  }, [targets, single]);
  const save = async () => {
    if (!targets) return;
    const patch: Record<string, unknown> = { group, color };
    if (single) Object.assign(patch, { alias, note });
    try {
      setAccounts(await call<Account[]>("accounts_update", { ids: targets.map((t) => t.id), patch }));
      onClose();
    } catch (e) {
      toast("error", "Not saved", errorText(e));
    }
  };
  return (
    <Modal open={!!targets} onClose={onClose} title={single ? accountLabel(single) : `Edit ${targets?.length} accounts`}
      subtitle={single ? `@${single.name} · user ${single.user_id}` : "Changes apply to every selected account."}
      footer={<>
        <button className="btn ghost danger" style={{ marginRight: "auto" }} onClick={() => targets && onRemove(targets.map((t) => t.id))}><Icon name="trash" size={14} /> remove</button>
        <button className="btn ghost" onClick={onClose}>cancel</button>
        <button className="btn primary" onClick={save}>save</button>
      </>}>
      {single && (
        <label className="field">
          <span>Alias</span>
          <input className="input" value={alias} onChange={(e) => setAlias(e.target.value)} placeholder={single.display_name} maxLength={40} />
        </label>
      )}
      <label className="field">
        <span>Group</span>
        <input className="input" list="rove-groups-edit" value={group} onChange={(e) => setGroup(e.target.value)} placeholder="none" />
        <datalist id="rove-groups-edit">{groups.map((g) => <option key={g} value={g} />)}</datalist>
      </label>
      <div className="field">
        <span>Colour</span>
        <div className="row" style={{ gap: 8 }}>
          {ACCOUNT_COLORS.map((c) => (
            <button key={c || "none"} className={`swatch ${color === c ? "on" : ""}`} style={{ background: c || "transparent" }} onClick={() => setColor(c)} title={c || "none"}>
              {!c && <Icon name="x" size={12} />}
            </button>
          ))}
        </div>
      </div>
      {single && (
        <label className="field">
          <span>Note</span>
          <textarea className="textarea" rows={3} value={note} onChange={(e) => setNote(e.target.value)} placeholder="Anything you want to remember" style={{ fontFamily: "var(--font)", fontSize: 13.5 }} />
        </label>
      )}
    </Modal>
  );
}
