mod instances;
#[cfg(target_os = "macos")]
mod recorder;
mod library;
mod roblox;
// The workers' own std-only SOCKS5 client, shared by path so the app and the
// worker parse proxies identically.
#[path = "../../../client-core/src/socks5.rs"]
#[allow(dead_code)]
mod socks5;
mod util;
mod vault;
// The worker's own private-file ACLs, shared by path so the app writes
// cookie handoffs exactly the way the worker checks them.
#[cfg(windows)]
#[path = "../../../client-core/src/windows_private.rs"]
#[allow(dead_code)]
mod windows_private;

use instances::{LaunchOptions, LaunchSpec, Manager};
use library::{GameRef, Library};
use roblox::Rbx;
use serde::Deserialize;
use serde_json::{json, Value};
use std::{
    collections::HashMap,
    path::PathBuf,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex,
    },
    time::Duration,
};
use tauri::{Emitter, Manager as _, State};
use vault::{Account, AccountView, Vault};

pub struct AppState {
    vault: Mutex<Option<Vault>>,
    vault_error: Mutex<Option<String>>,
    library: Mutex<Library>,
    manager: Arc<Manager>,
    rbx: Arc<Rbx>,
    data_dir: PathBuf,
    batches: Mutex<HashMap<String, Arc<AtomicBool>>>,
    #[cfg(target_os = "macos")]
    recording: Mutex<Option<recorder::Recording>>,
}

type Res<T> = Result<T, String>;

impl AppState {
    fn with_vault<T>(&self, f: impl FnOnce(&mut Vault) -> Res<T>) -> Res<T> {
        let mut guard = self.vault.lock().unwrap();
        match guard.as_mut() {
            Some(vault) => f(vault),
            None => Err(self
                .vault_error
                .lock()
                .unwrap()
                .clone()
                .unwrap_or_else(|| "The account vault is locked".into())),
        }
    }

    fn sync_autoexec(&self) {
        let library = self.library.lock().unwrap();
        let enabled = library.setting_bool("execution", "autoexec");
        self.manager.set_autoexec(library.autoexec_sources(), enabled);
    }
}

fn worker_path() -> PathBuf {
    find_worker(|key| std::env::var_os(key), std::env::current_exe().ok())
}

/// `ROVE_WORKER_BIN`, else the sidecar bundled beside the app, else the
/// terminal's dev build. Tauri keeps the platform suffix (`.exe`) on sidecars.
fn find_worker(env: impl Fn(&str) -> Option<std::ffi::OsString>, exe: Option<PathBuf>) -> PathBuf {
    if let Some(path) = env("ROVE_WORKER_BIN") {
        return path.into();
    }
    let name = format!("rove-session-worker{}", std::env::consts::EXE_SUFFIX);
    if let Some(exe) = exe {
        let bundled = exe.with_file_name(&name);
        if bundled.is_file() {
            return bundled;
        }
    }
    let home = env("HOME").or_else(|| env("USERPROFILE")).map(PathBuf::from).unwrap_or_default();
    home.join(".cache/rove-terminal/target/release").join(name)
}

// ---------- app ----------

#[tauri::command]
fn app_info(state: State<'_, AppState>) -> Value {
    let worker = state.manager.worker_path();
    json!({
        "version": env!("CARGO_PKG_VERSION"),
        "worker": worker.display().to_string(),
        "worker_found": worker.is_file(),
        "data_dir": state.data_dir.display().to_string(),
        "vault_error": state.vault_error.lock().unwrap().clone(),
        "platform": std::env::consts::OS,
        "arch": std::env::consts::ARCH,
    })
}

#[tauri::command]
fn open_data_dir(state: State<'_, AppState>) -> Res<()> {
    let opener = if cfg!(windows) { "explorer" } else if cfg!(target_os = "macos") { "open" } else { "xdg-open" };
    std::process::Command::new(opener)
        .arg(&state.data_dir)
        .spawn()
        .map(|_| ())
        .map_err(|e| e.to_string())
}

#[tauri::command]
fn settings_get(state: State<'_, AppState>) -> Value {
    state.library.lock().unwrap().settings.clone()
}

#[tauri::command]
fn settings_set(state: State<'_, AppState>, patch: Value) -> Res<Value> {
    let settings = {
        let mut library = state.library.lock().unwrap();
        util::merge(&mut library.settings, &patch);
        library.save_settings()?;
        library.settings.clone()
    };
    state.sync_autoexec();
    Ok(settings)
}

// ---------- accounts ----------

#[tauri::command]
fn vault_retry(state: State<'_, AppState>) -> Res<()> {
    let vault = Vault::open(&state.data_dir)?;
    *state.vault.lock().unwrap() = Some(vault);
    *state.vault_error.lock().unwrap() = None;
    Ok(())
}

#[tauri::command]
fn accounts_list(state: State<'_, AppState>) -> Res<Vec<AccountView>> {
    state.with_vault(|v| Ok(v.views()))
}

/// Add accounts by cookie. `proxy` (optional) is assigned to every account in
/// this paste and is used for the sign-in check itself, so the cookie is first
/// seen by Roblox from the proxy's address.
#[tauri::command]
async fn accounts_add(
    state: State<'_, AppState>,
    cookies: Vec<String>,
    group: Option<String>,
    proxy: Option<String>,
) -> Res<Vec<Value>> {
    let proxy = match proxy.as_deref().map(str::trim).filter(|p| !p.is_empty()) {
        Some(raw) => Some(socks5::ProxyConfig::parse(raw).map_err(|e| format!("Proxy: {e}"))?.to_url()),
        None => None,
    };
    let mut results = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for (index, raw) in cookies.iter().enumerate().take(200) {
        let Some(cookie) = vault::clean_cookie(raw) else {
            results.push(json!({"index": index, "ok": false, "error": "That doesn't look like a .ROBLOSECURITY cookie"}));
            continue;
        };
        if !seen.insert(cookie.clone()) {
            continue;
        }
        let account = roblox::As { cookie: &cookie, proxy: proxy.as_deref() };
        match state.rbx.authenticated(account).await {
            Ok((user_id, name, display_name)) => {
                let robux = state.rbx.robux(account, user_id).await;
                let added = state.with_vault(|vault| {
                    let now = util::now_ms();
                    let existed = if let Some(existing) = vault.accounts.iter_mut().find(|a| a.user_id == user_id) {
                        if let Some(proxy) = &proxy {
                            existing.proxy = proxy.clone();
                        }
                        existing.cookie = cookie.clone();
                        existing.name = name.clone();
                        existing.display_name = display_name.clone();
                        existing.status = "valid".into();
                        existing.checked_at = now;
                        existing.robux = robux;
                        true
                    } else {
                        let order = vault.next_order();
                        vault.accounts.push(Account {
                            id: uuid::Uuid::new_v4().simple().to_string(),
                            user_id,
                            name: name.clone(),
                            display_name: display_name.clone(),
                            group: group.clone().unwrap_or_default(),
                            order,
                            added_at: now,
                            checked_at: now,
                            status: "valid".into(),
                            robux,
                            cookie: cookie.clone(),
                            proxy: proxy.clone().unwrap_or_default(),
                            ..Default::default()
                        });
                        false
                    };
                    vault.save()?;
                    Ok(existed)
                })?;
                results.push(json!({"index": index, "ok": true, "user_id": user_id, "name": name,
                    "display_name": display_name, "updated": added}));
            }
            Err(e) if e == "signed-out" => {
                results.push(json!({"index": index, "ok": false, "error": "Roblox says this sign-in has expired"}))
            }
            Err(e) => results.push(json!({"index": index, "ok": false, "error": e})),
        }
    }
    Ok(results)
}

#[derive(Deserialize)]
struct AccountPatch {
    alias: Option<String>,
    note: Option<String>,
    group: Option<String>,
    color: Option<String>,
    favorite: Option<bool>,
}

#[tauri::command]
fn accounts_update(state: State<'_, AppState>, ids: Vec<String>, patch: AccountPatch) -> Res<Vec<AccountView>> {
    state.with_vault(|vault| {
        for id in &ids {
            let account = vault.get_mut(id).ok_or("That account is gone")?;
            if let Some(alias) = &patch.alias {
                account.alias = alias.chars().take(40).collect();
            }
            if let Some(note) = &patch.note {
                account.note = note.chars().take(500).collect();
            }
            if let Some(group) = &patch.group {
                account.group = group.trim().chars().take(32).collect();
            }
            if let Some(color) = &patch.color {
                account.color = color.chars().take(16).collect();
            }
            if let Some(favorite) = patch.favorite {
                account.favorite = favorite;
            }
        }
        vault.save()?;
        Ok(vault.views())
    })
}

/// Assign SOCKS5 proxies to accounts: one per line, given to `ids` in order
/// and cycling when there are fewer proxies than accounts. No lines clears
/// them (direct). Takes effect on each account's next launch.
#[tauri::command]
fn accounts_set_proxy(state: State<'_, AppState>, ids: Vec<String>, proxies: Vec<String>) -> Res<Vec<AccountView>> {
    let assigned = vault::assign_proxies(ids.len(), &proxies)?;
    state.with_vault(|vault| {
        for (id, proxy) in ids.iter().zip(assigned) {
            vault.get_mut(id).ok_or("That account is gone")?.proxy = proxy;
        }
        vault.save()?;
        Ok(vault.views())
    })
}

/// Check a proxy: can it reach Roblox, and does it relay UDP (game traffic)?
/// With `id` and no `proxy`, checks that account's saved proxy.
#[tauri::command]
async fn proxy_check(state: State<'_, AppState>, proxy: Option<String>, id: Option<String>) -> Res<roblox::ProxyCheck> {
    let raw = match (proxy, id) {
        (Some(proxy), _) => proxy,
        (None, Some(id)) => state.with_vault(|v| Ok(v.get(&id).ok_or("That account is gone")?.proxy.clone()))?,
        (None, None) => return Err("Nothing to check".into()),
    };
    if raw.trim().is_empty() {
        return Err("This account has no proxy".into());
    }
    Ok(state.rbx.check_proxy(&raw).await)
}

#[tauri::command]
fn accounts_reorder(state: State<'_, AppState>, ids: Vec<String>) -> Res<Vec<AccountView>> {
    state.with_vault(|vault| {
        for (order, id) in ids.iter().enumerate() {
            if let Some(account) = vault.get_mut(id) {
                account.order = order as i64;
            }
        }
        vault.save()?;
        Ok(vault.views())
    })
}

#[tauri::command]
fn accounts_remove(state: State<'_, AppState>, ids: Vec<String>) -> Res<Vec<AccountView>> {
    state.with_vault(|vault| {
        vault.accounts.retain(|a| !ids.contains(&a.id));
        vault.save()?;
        Ok(vault.views())
    })
}

/// Re-check sign-ins and refresh Robux. Returns the updated list.
#[tauri::command]
async fn accounts_check(state: State<'_, AppState>, ids: Vec<String>) -> Res<Vec<AccountView>> {
    let targets: Vec<(String, String, String)> = state.with_vault(|vault| {
        Ok(vault
            .accounts
            .iter()
            .filter(|a| ids.is_empty() || ids.contains(&a.id))
            .map(|a| (a.id.clone(), a.cookie.clone(), a.proxy.clone()))
            .collect())
    })?;
    let rbx = state.rbx.clone();
    let checks = futures::future::join_all(targets.into_iter().map(|(id, cookie, proxy)| {
        let rbx = rbx.clone();
        async move {
            let account = roblox::As { cookie: &cookie, proxy: Some(proxy.as_str()) };
            let auth = rbx.authenticated(account).await;
            let robux = match &auth {
                Ok((user_id, _, _)) => rbx.robux(account, *user_id).await,
                Err(_) => None,
            };
            (id, auth, robux)
        }
    }))
    .await;
    state.with_vault(|vault| {
        let now = util::now_ms();
        for (id, auth, robux) in checks {
            if let Some(account) = vault.get_mut(&id) {
                match auth {
                    Ok((_, name, display)) => {
                        account.status = "valid".into();
                        account.name = name;
                        account.display_name = display;
                        account.robux = robux.or(account.robux);
                        account.checked_at = now;
                    }
                    Err(e) if e == "signed-out" => {
                        account.status = "expired".into();
                        account.checked_at = now;
                    }
                    Err(_) => {}
                }
            }
        }
        vault.save()?;
        Ok(vault.views())
    })
}

/// Avatars (public) and each account's own presence.
#[tauri::command]
async fn accounts_info(state: State<'_, AppState>) -> Res<Value> {
    let targets: Vec<(u64, String, String)> = state.with_vault(|vault| {
        Ok(vault
            .accounts
            .iter()
            .filter(|a| a.status != "expired")
            .map(|a| (a.user_id, a.cookie.clone(), a.proxy.clone()))
            .collect())
    })?;
    let ids: Vec<u64> = targets.iter().map(|(id, _, _)| *id).collect();
    let rbx = state.rbx.clone();
    let (avatars, presences) = tokio::join!(
        rbx.headshots(&ids),
        futures::future::join_all(targets.iter().map(|(id, cookie, proxy)| {
            let rbx = rbx.clone();
            let (cookie, proxy) = (cookie.clone(), proxy.clone());
            let id = *id;
            async move { rbx.presence(roblox::As { cookie: &cookie, proxy: Some(proxy.as_str()) }, &[id]).await }
        }))
    );
    let presence: HashMap<String, Value> = presences
        .into_iter()
        .flatten()
        .map(|p| (p.user_id.to_string(), json!(p)))
        .collect();
    let avatars: HashMap<String, String> = avatars.into_iter().map(|(k, v)| (k.to_string(), v)).collect();
    Ok(json!({"avatars": avatars, "presence": presence}))
}

// ---------- games ----------

#[tauri::command]
async fn games_search(state: State<'_, AppState>, query: String) -> Res<Vec<roblox::GameCard>> {
    state.rbx.search(&query).await
}

#[tauri::command]
async fn game_details(state: State<'_, AppState>, place_id: u64) -> Res<roblox::GameDetails> {
    state.rbx.game_details(place_id).await
}

#[tauri::command]
async fn servers_list(state: State<'_, AppState>, place_id: u64, cursor: Option<String>) -> Res<Value> {
    let (servers, next) = state.rbx.servers(place_id, cursor.as_deref()).await?;
    Ok(json!({"servers": servers, "next": next}))
}

#[tauri::command]
async fn user_lookup(state: State<'_, AppState>, name: String) -> Res<Value> {
    let (id, name, display) = state.rbx.user_by_name(&name).await?;
    let avatar = state.rbx.headshots(&[id]).await.remove(&id);
    Ok(json!({"user_id": id, "name": name, "display_name": display, "avatar": avatar}))
}

/// Where is @user right now? Presence needs any signed-in account; Roblox
/// only reveals a server when the user's privacy settings allow it.
#[tauri::command]
async fn user_follow(state: State<'_, AppState>, name: String) -> Res<Value> {
    let (id, name, display) = state.rbx.user_by_name(&name).await?;
    let cookie = state.with_vault(|v| {
        Ok(v.accounts.iter().find(|a| a.status != "expired").map(|a| (a.cookie.clone(), a.proxy.clone())))
    })?;
    let presence = match cookie {
        Some((cookie, proxy)) => state
            .rbx
            .presence(roblox::As { cookie: &cookie, proxy: Some(proxy.as_str()) }, &[id])
            .await
            .into_iter()
            .next(),
        None => None,
    };
    let avatar = state.rbx.headshots(&[id]).await.remove(&id);
    Ok(json!({"user_id": id, "name": name, "display_name": display, "avatar": avatar, "presence": presence}))
}

#[tauri::command]
fn games_saved(state: State<'_, AppState>) -> Value {
    let library = state.library.lock().unwrap();
    json!({"favorites": library.favorites, "recents": library.recents})
}

#[tauri::command]
fn game_favorite(state: State<'_, AppState>, game: GameRef) -> Res<bool> {
    state.library.lock().unwrap().toggle_favorite(game)
}

// ---------- launching ----------

#[derive(Deserialize, Clone)]
struct LaunchTarget {
    place_id: Option<u64>,
    universe_id: Option<u64>,
    job_id: Option<String>,
    private_link: Option<String>,
    game_name: Option<String>,
    creator: Option<String>,
    icon: Option<String>,
}

#[derive(Deserialize)]
struct LaunchRequest {
    accounts: Vec<String>,
    sandbox: u32,
    target: LaunchTarget,
    server_mode: String,
    options: LaunchOptions,
    stagger_seconds: u64,
}

fn valid_job(job: &str) -> bool {
    job.len() == 36
        && job.chars().enumerate().all(|(i, c)| {
            if matches!(i, 8 | 13 | 18 | 23) { c == '-' } else { c.is_ascii_hexdigit() }
        })
}

#[tauri::command]
fn launch(app: tauri::AppHandle, state: State<'_, AppState>, request: LaunchRequest) -> Res<String> {
    let target = request.target.clone();
    if let Some(job) = &target.job_id {
        if !valid_job(job) {
            return Err("A server ID looks like 8-4-4-4-12 hexadecimal digits".into());
        }
    }
    let mut specs: Vec<(LaunchSpec, Option<(String, Option<String>)>)> = Vec::new();
    if request.sandbox > 0 {
        for n in 0..request.sandbox.min(16) {
            specs.push((
                LaunchSpec {
                    account_id: None,
                    label: if request.sandbox > 1 { format!("sandbox {}", n + 1) } else { "sandbox".into() },
                    sandbox: true,
                    place_id: None,
                    job_id: None,
                    private_link: None,
                    game_name: Some("Local sandbox".into()),
                    options: request.options.clone(),
                },
                None,
            ));
        }
    } else {
        if target.place_id.is_none() && target.private_link.is_none() {
            return Err("Pick a game first".into());
        }
        if request.accounts.is_empty() {
            return Err("Pick at least one account".into());
        }
        state.with_vault(|vault| {
            for id in &request.accounts {
                let account = vault.get(id).ok_or("An account in this launch was removed")?;
                if account.status == "expired" {
                    return Err(format!("{}'s sign-in has expired; add it again", account.display_name));
                }
                specs.push((
                    LaunchSpec {
                        account_id: Some(account.id.clone()),
                        label: if account.alias.is_empty() { account.display_name.clone() } else { account.alias.clone() },
                        sandbox: false,
                        place_id: target.place_id,
                        job_id: target.job_id.clone(),
                        private_link: target.private_link.clone(),
                        game_name: target.game_name.clone(),
                        options: request.options.clone(),
                    },
                    // A stored proxy that no longer parses stops the launch (never direct).
                    Some((account.cookie.clone(), account.proxy_config()?.map(|p| p.to_url()))),
                ));
            }
            Ok(())
        })?;
        if let Some(place_id) = target.place_id {
            let _ = state.library.lock().unwrap().played(GameRef {
                place_id,
                universe_id: target.universe_id,
                name: target.game_name.clone().unwrap_or_else(|| format!("Place {place_id}")),
                creator: target.creator.clone().unwrap_or_default(),
                icon: target.icon.clone(),
                last_played: 0,
            });
        }
    }
    let batch = uuid::Uuid::new_v4().simple().to_string()[..10].to_owned();
    let cancel = Arc::new(AtomicBool::new(false));
    state.batches.lock().unwrap().insert(batch.clone(), cancel.clone());
    let manager = state.manager.clone();
    let rbx = state.rbx.clone();
    let mode = request.server_mode.clone();
    let stagger = Duration::from_millis(request.stagger_seconds.min(120) * 1000);
    let batch_id = batch.clone();
    std::thread::spawn(move || {
        let total = specs.len();
        let emit = |launched: usize, failed: usize, done: bool, current: &str, note: &str| {
            let _ = app.emit(
                "rove://batch",
                json!({"id": batch_id, "total": total, "launched": launched, "failed": failed,
                    "done": done, "cancelled": cancel.load(Ordering::Relaxed), "current": current, "note": note}),
            );
        };
        // Server planning for multi-account batches.
        let mut jobs: Vec<Option<String>> = specs.iter().map(|(s, _)| s.job_id.clone()).collect();
        let mut follow_first = false;
        let place = specs.first().and_then(|(s, _)| s.place_id);
        if let (Some(place), false) = (place, specs.iter().any(|(s, _)| s.sandbox || s.private_link.is_some())) {
            if mode == "same" && total > 1 && jobs.iter().all(Option::is_none) {
                emit(0, 0, false, "", "Finding a server with room for everyone…");
                let picked = tauri::async_runtime::block_on(rbx.servers(place, None))
                    .ok()
                    .and_then(|(servers, _)| {
                        servers
                            .into_iter()
                            .filter(|s| s.max_players.saturating_sub(s.playing) as usize >= total)
                            .max_by_key(|s| s.playing)
                    });
                match picked {
                    Some(server) => jobs.iter_mut().for_each(|j| *j = Some(server.id.clone())),
                    None => follow_first = true,
                }
            } else if mode == "spread" && jobs.iter().all(Option::is_none) {
                emit(0, 0, false, "", "Picking a different server for each account…");
                if let Ok((mut servers, _)) = tauri::async_runtime::block_on(rbx.servers(place, None)) {
                    servers.retain(|s| s.playing < s.max_players);
                    servers.sort_by_key(|s| s.playing);
                    for (slot, server) in jobs.iter_mut().zip(servers.into_iter()) {
                        *slot = Some(server.id);
                    }
                }
            }
        }
        let mut launched = 0;
        let mut failed = 0;
        let mut first_id: Option<u32> = None;
        for (index, (mut spec, secrets)) in specs.into_iter().enumerate() {
            let (cookie, proxy) = match secrets {
                Some((cookie, proxy)) => (Some(cookie), proxy),
                None => (None, None),
            };
            if cancel.load(Ordering::Relaxed) {
                break;
            }
            if follow_first && index > 0 && jobs[index].is_none() {
                if let Some(first) = first_id {
                    emit(launched, failed, false, &spec.label, "Waiting for the first account to land…");
                    for _ in 0..450 {
                        if cancel.load(Ordering::Relaxed) {
                            break;
                        }
                        match manager.job_of(first) {
                            Some((job, _)) if !job.is_empty() => {
                                jobs.iter_mut().skip(index).for_each(|j| *j = Some(job.clone()));
                                break;
                            }
                            Some((_, true)) | None => break,
                            _ => std::thread::sleep(Duration::from_millis(100)),
                        }
                    }
                }
            }
            spec.job_id = jobs[index].clone();
            let label = spec.label.clone();
            emit(launched, failed, false, &label, "");
            match manager.spawn(spec, cookie, proxy) {
                Ok(id) => {
                    launched += 1;
                    first_id.get_or_insert(id);
                }
                Err(_) => failed += 1,
            }
            emit(launched, failed, false, &label, "");
            if index + 1 < total {
                let mut waited = Duration::ZERO;
                while waited < stagger && !cancel.load(Ordering::Relaxed) {
                    std::thread::sleep(Duration::from_millis(100));
                    waited += Duration::from_millis(100);
                }
            }
        }
        emit(launched, failed, true, "", "");
    });
    Ok(batch)
}

#[tauri::command]
fn batch_cancel(state: State<'_, AppState>, id: String) {
    if let Some(flag) = state.batches.lock().unwrap().get(&id) {
        flag.store(true, Ordering::Relaxed);
    }
}

// ---------- instances & execution ----------

#[tauri::command]
fn instances_list(state: State<'_, AppState>) -> Vec<instances::InstanceView> {
    state.manager.views()
}

#[tauri::command]
fn instances_stop(state: State<'_, AppState>, ids: Vec<u32>) {
    state.manager.stop(&ids);
}

#[tauri::command]
fn instances_stop_all(state: State<'_, AppState>) {
    state.manager.stop_all();
}

#[tauri::command]
fn instances_clear(state: State<'_, AppState>, ids: Vec<u32>) {
    state.manager.clear(&ids);
}

#[tauri::command]
fn instance_history(state: State<'_, AppState>, id: u32) -> Vec<(u64, u64)> {
    state.manager.history(id)
}

#[tauri::command]
fn logs_get(state: State<'_, AppState>, instance: Option<u32>, limit: Option<usize>) -> Vec<instances::LogLine> {
    state.manager.logs(instance, limit.unwrap_or(1500).min(5000))
}

#[tauri::command]
fn execute(state: State<'_, AppState>, ids: Vec<u32>, source: String) -> Res<Vec<Value>> {
    if source.trim().is_empty() {
        return Err("The script is empty".into());
    }
    if source.len() > 1024 * 1024 {
        return Err("Scripts are limited to 1 MiB".into());
    }
    if ids.is_empty() {
        return Err("Pick at least one client".into());
    }
    Ok(state.manager.execute(&ids, &source))
}

// ---------- scripts ----------

#[tauri::command]
fn scripts_list(state: State<'_, AppState>) -> Vec<library::ScriptMeta> {
    state.library.lock().unwrap().scripts.clone()
}

#[tauri::command]
fn script_read(state: State<'_, AppState>, id: String) -> Res<String> {
    state.library.lock().unwrap().read(&id)
}

#[tauri::command]
fn script_create(state: State<'_, AppState>, name: String, source: Option<String>) -> Res<library::ScriptMeta> {
    state.library.lock().unwrap().new_script(&name, source.as_deref().unwrap_or(""))
}

#[tauri::command]
fn script_save(state: State<'_, AppState>, id: String, source: String) -> Res<()> {
    state.library.lock().unwrap().save(&id, &source)?;
    state.sync_autoexec();
    Ok(())
}

#[tauri::command]
fn script_rename(state: State<'_, AppState>, id: String, name: String) -> Res<()> {
    state.library.lock().unwrap().rename(&id, &name)?;
    state.sync_autoexec();
    Ok(())
}

#[tauri::command]
fn script_autoexec(state: State<'_, AppState>, id: String, on: bool) -> Res<()> {
    state.library.lock().unwrap().set_autoexec(&id, on)?;
    state.sync_autoexec();
    Ok(())
}

#[tauri::command]
fn script_delete(state: State<'_, AppState>, id: String) -> Res<()> {
    state.library.lock().unwrap().delete(&id)?;
    state.sync_autoexec();
    Ok(())
}

#[tauri::command]
fn read_text_file(path: String) -> Res<String> {
    let meta = std::fs::metadata(&path).map_err(|e| e.to_string())?;
    if meta.len() > 1024 * 1024 {
        return Err("Scripts are limited to 1 MiB".into());
    }
    std::fs::read_to_string(&path).map_err(|_| "That file is not text".into())
}

/// Development check: with ROVE_SELFTEST=1 the interface drives a sandbox
/// client through the real IPC and reports here, then the app quits.
#[tauri::command]
fn selftest_enabled() -> bool {
    std::env::var_os("ROVE_SELFTEST").is_some()
}

/// Recording aid: ROVE_DEMO=1 plays the setup wizard on ⌥⌘D; ROVE_DEMO=auto
/// starts it by itself. Off for everyone else.
#[tauri::command]
fn demo_mode() -> &'static str {
    match std::env::var("ROVE_DEMO").as_deref() {
        Ok("auto") => "auto",
        Ok(v) if !v.is_empty() && v != "0" => "key",
        _ => "off",
    }
}

#[tauri::command]
fn demo_report(state: State<'_, AppState>, report: Value) -> Res<()> {
    if demo_mode() == "off" {
        return Err("Demo mode is off".into());
    }
    util::write_json(&state.data_dir.join("demo.json"), &report)
}

/// Demo mode: start (on) or stop (off) recording the window to the Desktop.
#[tauri::command]
async fn demo_record(app: tauri::AppHandle, state: State<'_, AppState>, on: bool) -> Res<String> {
    if demo_mode() == "off" {
        return Err("Demo mode is off".into());
    }
    #[cfg(target_os = "macos")]
    {
        if on {
            let window = app.get_webview_window("main").ok_or("no main window")?;
            let home = std::env::var_os("HOME").ok_or("no home folder")?;
            let out = PathBuf::from(home).join("Desktop").join("Rove setup wizard.mp4");
            let recording = recorder::Recording::start(window, out)?;
            *state.recording.lock().unwrap() = Some(recording);
            Ok("recording".into())
        } else {
            let recording = state.recording.lock().unwrap().take().ok_or("not recording")?;
            tauri::async_runtime::spawn_blocking(move || recording.finish()).await.map_err(|e| e.to_string())?
        }
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = (app, state, on);
        Err("Recording is macOS-only".into())
    }
}

#[tauri::command]
fn selftest_report(app: tauri::AppHandle, state: State<'_, AppState>, report: Value) -> Res<()> {
    if std::env::var_os("ROVE_SELFTEST").is_none() {
        return Err("Self-test is off".into());
    }
    util::write_json(&state.data_dir.join("selftest.json"), &report)?;
    state.manager.kill_all();
    app.exit(0);
    Ok(())
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    tauri::Builder::default()
        .plugin(tauri_plugin_dialog::init())
        .setup(|app| {
            let data_dir = util::private_dir(&app.path().app_data_dir()?)?;
            let library = Library::open(data_dir.clone())?;
            let (vault, vault_error) = match Vault::open(&data_dir) {
                Ok(v) => (Some(v), None),
                Err(e) => (None, Some(e)),
            };
            let handle = app.handle().clone();
            let emit: instances::Emit = Arc::new(move |event, payload| {
                let _ = handle.emit(event, payload);
            });
            let manager = Manager::new(emit, worker_path(), data_dir.join("handoff"));
            let state = AppState {
                vault: Mutex::new(vault),
                vault_error: Mutex::new(vault_error),
                library: Mutex::new(library),
                manager,
                rbx: Arc::new(Rbx::new()),
                data_dir,
                batches: Mutex::new(HashMap::new()),
                #[cfg(target_os = "macos")]
                recording: Mutex::new(None),
            };
            state.sync_autoexec();
            app.manage(state);
            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            app_info,
            open_data_dir,
            settings_get,
            settings_set,
            vault_retry,
            accounts_list,
            accounts_add,
            accounts_update,
            accounts_set_proxy,
            proxy_check,
            accounts_reorder,
            accounts_remove,
            accounts_check,
            accounts_info,
            games_search,
            game_details,
            servers_list,
            user_lookup,
            user_follow,
            games_saved,
            game_favorite,
            launch,
            batch_cancel,
            instances_list,
            instances_stop,
            instances_stop_all,
            instances_clear,
            instance_history,
            logs_get,
            execute,
            scripts_list,
            script_read,
            script_create,
            script_save,
            script_rename,
            script_autoexec,
            script_delete,
            read_text_file,
            selftest_enabled,
            demo_mode,
            demo_report,
            demo_record,
            selftest_report,
        ])
        .build(tauri::generate_context!())
        .expect("error while building Rove")
        .run(|app, event| {
            if let tauri::RunEvent::Exit = event {
                if let Some(state) = app.try_state::<AppState>() {
                    state.manager.kill_all();
                }
            }
        });
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::OsString;

    fn env(pairs: &[(&str, &str)]) -> impl Fn(&str) -> Option<OsString> {
        let pairs: Vec<(String, OsString)> = pairs.iter().map(|(k, v)| (k.to_string(), v.into())).collect();
        move |key| pairs.iter().find(|(k, _)| k == key).map(|(_, v)| v.clone())
    }

    #[test]
    fn the_bundled_worker_beside_the_app_is_found_with_its_platform_suffix() {
        let dir = std::env::temp_dir().join(format!("rove-worker-path-{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(&dir).unwrap();
        let worker = dir.join(format!("rove-session-worker{}", std::env::consts::EXE_SUFFIX));
        std::fs::write(&worker, b"").unwrap();
        assert_eq!(find_worker(env(&[]), Some(dir.join("rove-desktop.exe"))), worker);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn an_explicit_worker_wins() {
        assert_eq!(find_worker(env(&[("ROVE_WORKER_BIN", "C:/w.exe")]), None), PathBuf::from("C:/w.exe"));
    }

    #[test]
    fn the_dev_build_fallback_uses_the_windows_profile_when_home_is_unset() {
        let path = find_worker(env(&[("USERPROFILE", "C:/Users/someone")]), None);
        assert!(path.starts_with("C:/Users/someone"), "{}", path.display());
        assert!(path.to_string_lossy().ends_with(&format!("rove-session-worker{}", std::env::consts::EXE_SUFFIX)));
    }
}