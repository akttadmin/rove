//! Running Rove clients. Each client is its own `rove-session-worker` process
//! (the same worker the terminal UI uses), driven over newline-delimited JSON
//! on stdin/stdout. Per-process RAM comes from the worker's own RSS samples;
//! CPU is sampled from the OS.
use crate::util;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::{
    collections::VecDeque,
    io::{BufRead, BufReader, Read, Write},
    path::PathBuf,
    process::{Child, ChildStdin, Command, ExitStatus, Stdio},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex,
    },
    thread,
    time::Duration,
};
use sysinfo::{Pid, ProcessRefreshKind, ProcessesToUpdate, System};
pub type Emit = Arc<dyn Fn(&'static str, Value) + Send + Sync>;

const MAX_LOGS: usize = 2000;
const RAM_POINTS: usize = 900;
const SPARK_POINTS: usize = 90;
const MAX_FRAME: usize = 2 * 1024 * 1024 + 1;
const REJOIN_WINDOW_MS: u64 = 10 * 60 * 1000;
const REJOIN_LIMIT: usize = 3;

#[derive(Clone, Serialize, Deserialize)]
pub struct LaunchOptions {
    pub lightweight: bool,
    pub physics: bool,
    pub lua_memory_mib: u32,
    pub minutes: u64,
    pub auto_rejoin: bool,
    /// Stay until the user leaves: no session timer.
    #[serde(default)]
    pub endless: bool,
}

/// The worker's own ceiling (30 days); auto-rejoin continues after it.
const ENDLESS_SECONDS: u64 = 30 * 24 * 60 * 60;

impl LaunchOptions {
    pub fn seconds(&self) -> u64 {
        if self.endless { ENDLESS_SECONDS } else { self.minutes.clamp(1, 60) * 60 }
    }
}

#[derive(Clone, Serialize, Deserialize)]
pub struct LaunchSpec {
    pub account_id: Option<String>,
    pub label: String,
    pub sandbox: bool,
    pub place_id: Option<u64>,
    pub job_id: Option<String>,
    pub private_link: Option<String>,
    pub game_name: Option<String>,
    pub options: LaunchOptions,
}

#[derive(Clone, Serialize)]
pub struct LogLine {
    pub seq: u64,
    pub instance: u32,
    pub ts: u64,
    pub level: String,
    pub text: String,
}

#[derive(Serialize)]
pub struct InstanceView {
    pub id: u32,
    pub account_id: Option<String>,
    pub label: String,
    pub sandbox: bool,
    pub user_name: Option<String>,
    pub display_name: Option<String>,
    pub user_id: Option<u64>,
    pub place_id: Option<u64>,
    pub job_id: Option<String>,
    pub private: bool,
    pub game_name: Option<String>,
    pub phase: String,
    pub status: String,
    pub luau_ready: bool,
    pub rss: u64,
    pub peak: u64,
    pub cpu: f32,
    pub rtt_ms: Option<f64>,
    pub active_jobs: u64,
    pub started_at: u64,
    pub connected_at: Option<u64>,
    pub ended_at: Option<u64>,
    pub end_reason: Option<String>,
    pub failed: bool,
    pub rejoin_at: Option<u64>,
    /// The proxy this client goes through (`host:port`), if any.
    pub proxy: Option<String>,
    pub generation: u32,
    pub pending: usize,
    pub ram: Vec<u64>,
}

struct Instance {
    id: u32,
    spec: LaunchSpec,
    cookie: Option<String>,
    proxy: Option<String>,
    user_name: Option<String>,
    display_name: Option<String>,
    user_id: Option<u64>,
    place_id: Option<u64>,
    job_id: Option<String>,
    phase: String,
    luau_ready: bool,
    rss: u64,
    peak: u64,
    cpu: f32,
    rtt_ms: Option<f64>,
    active_jobs: u64,
    started_at: u64,
    connected_at: Option<u64>,
    ended_at: Option<u64>,
    end_reason: Option<String>,
    failed: bool,
    report_seen: bool,
    stopping: Option<u64>,
    pid: Option<u32>,
    child: Option<Child>,
    stdin: Option<ChildStdin>,
    handoff: Option<PathBuf>,
    ram: VecDeque<(u64, u64)>,
    last_ram: u64,
    logs: VecDeque<LogLine>,
    autoexec_sent: bool,
    pending: Vec<String>,
    rejoin_at: Option<u64>,
    generation: u32,
    rejoins: Vec<u64>,
}

impl Instance {
    fn status(&self) -> &'static str {
        if self.rejoin_at.is_some() {
            return "rejoining";
        }
        if self.ended_at.is_some() {
            return if self.failed { "error" } else { "ended" };
        }
        if self.stopping.is_some() {
            return "leaving";
        }
        match self.phase.as_str() {
            "" => "starting",
            "authenticating" => "signing in",
            "allocating" => "joining",
            "connecting" => "connecting",
            "connected" => {
                if self.luau_ready { "in game" } else { "loading" }
            }
            "sandbox" => "sandbox",
            "leaving" => "leaving",
            _ => "starting",
        }
    }

    fn view(&self) -> InstanceView {
        let skip = self.ram.len().saturating_sub(SPARK_POINTS);
        InstanceView {
            id: self.id,
            account_id: self.spec.account_id.clone(),
            label: self.spec.label.clone(),
            sandbox: self.spec.sandbox,
            user_name: self.user_name.clone(),
            display_name: self.display_name.clone(),
            user_id: self.user_id,
            place_id: self.place_id.or(self.spec.place_id),
            job_id: self.job_id.clone(),
            private: self.spec.private_link.is_some(),
            game_name: self.spec.game_name.clone(),
            phase: self.phase.clone(),
            status: self.status().into(),
            luau_ready: self.luau_ready,
            rss: self.rss,
            peak: self.peak,
            cpu: self.cpu,
            rtt_ms: self.rtt_ms,
            active_jobs: self.active_jobs,
            started_at: self.started_at,
            connected_at: self.connected_at,
            ended_at: self.ended_at,
            end_reason: self.end_reason.clone(),
            failed: self.failed,
            rejoin_at: self.rejoin_at,
            proxy: self.proxy.as_deref().and_then(|p| crate::socks5::ProxyConfig::parse(p).ok()).map(|p| p.redacted()),
            generation: self.generation,
            pending: self.pending.len(),
            ram: self.ram.iter().skip(skip).map(|(_, b)| *b).collect(),
        }
    }

    fn alive(&self) -> bool {
        self.child.is_some()
    }
}

struct Inner {
    next_id: u32,
    next_seq: u64,
    instances: Vec<Instance>,
    outbox: Vec<LogLine>,
}

impl Inner {
    fn log(&mut self, id: u32, level: &str, text: impl Into<String>) {
        let mut text: String = text.into();
        if text.len() > 16 * 1024 {
            let mut cut = 16 * 1024;
            while !text.is_char_boundary(cut) {
                cut -= 1;
            }
            text.truncate(cut);
            text.push_str(" …");
        }
        let line = LogLine { seq: self.next_seq, instance: id, ts: util::now_ms(), level: level.into(), text };
        self.next_seq += 1;
        if let Some(inst) = self.instances.iter_mut().find(|i| i.id == id) {
            if inst.logs.len() >= MAX_LOGS {
                inst.logs.pop_front();
            }
            inst.logs.push_back(line.clone());
        }
        if self.outbox.len() < 4000 {
            self.outbox.push(line);
        }
    }
}

pub struct Manager {
    inner: Mutex<Inner>,
    worker: PathBuf,
    handoff_dir: PathBuf,
    emit: Emit,
    autoexec: Mutex<Vec<(String, String)>>,
    autoexec_enabled: AtomicBool,
    shutting_down: AtomicBool,
}

fn send(stdin: &mut ChildStdin, value: &Value) -> std::io::Result<()> {
    serde_json::to_writer(&mut *stdin, value)?;
    stdin.write_all(b"\n")?;
    stdin.flush()
}

fn format_value(v: &Value) -> String {
    match v {
        Value::String(s) => format!("\"{s}\""),
        Value::Number(n) => match n.as_f64() {
            Some(f) if f.fract() == 0.0 && f.abs() < 1e15 => format!("{}", f as i64),
            _ => n.to_string(),
        },
        Value::Null => "nil".into(),
        other => other.to_string(),
    }
}

impl Manager {
    pub fn new(emit: Emit, worker: PathBuf, handoff_dir: PathBuf) -> Arc<Self> {
        // A previous run may have been killed before deleting a handoff file.
        if let Ok(entries) = std::fs::read_dir(&handoff_dir) {
            for entry in entries.flatten() {
                let _ = std::fs::remove_file(entry.path());
            }
        }
        let manager = Arc::new(Self {
            inner: Mutex::new(Inner { next_id: 1, next_seq: 1, instances: Vec::new(), outbox: Vec::new() }),
            worker,
            handoff_dir,
            emit,
            autoexec: Mutex::new(Vec::new()),
            autoexec_enabled: AtomicBool::new(true),
            shutting_down: AtomicBool::new(false),
        });
        let ticker = manager.clone();
        thread::Builder::new()
            .name("rove-instances".into())
            .spawn(move || ticker.tick_loop())
            .expect("instance ticker");
        manager
    }

    pub fn worker_path(&self) -> &PathBuf {
        &self.worker
    }

    pub fn set_autoexec(&self, scripts: Vec<(String, String)>, enabled: bool) {
        *self.autoexec.lock().unwrap() = scripts;
        self.autoexec_enabled.store(enabled, Ordering::Relaxed);
    }

    /// Start a client. `proxy` (canonical SOCKS5 URL) reaches the worker in
    /// `ROVE_PROXY`; the worker sends all of its traffic through it, and
    /// fails rather than connecting directly.
    pub fn spawn(self: &Arc<Self>, spec: LaunchSpec, cookie: Option<String>, proxy: Option<String>) -> Result<u32, String> {
        if !self.worker.is_file() {
            return Err(format!("The Rove client worker is missing ({})", self.worker.display()));
        }
        if !spec.sandbox && cookie.is_none() {
            return Err("That account has no saved sign-in".into());
        }
        let id = {
            let mut inner = self.inner.lock().unwrap();
            let id = inner.next_id;
            inner.next_id += 1;
            inner.instances.push(Instance {
                id,
                spec,
                cookie,
                proxy,
                user_name: None,
                display_name: None,
                user_id: None,
                place_id: None,
                job_id: None,
                phase: String::new(),
                luau_ready: false,
                rss: 0,
                peak: 0,
                cpu: 0.0,
                rtt_ms: None,
                active_jobs: 0,
                started_at: util::now_ms(),
                connected_at: None,
                ended_at: None,
                end_reason: None,
                failed: false,
                report_seen: false,
                stopping: None,
                pid: None,
                child: None,
                stdin: None,
                handoff: None,
                ram: VecDeque::new(),
                last_ram: 0,
                logs: VecDeque::new(),
                autoexec_sent: false,
                pending: Vec::new(),
                rejoin_at: None,
                generation: 0,
                rejoins: Vec::new(),
            });
            id
        };
        if let Err(error) = self.start_process(id) {
            let mut inner = self.inner.lock().unwrap();
            inner.log(id, "error", error.clone());
            if let Some(inst) = inner.instances.iter_mut().find(|i| i.id == id) {
                inst.ended_at = Some(util::now_ms());
                inst.failed = true;
                inst.end_reason = Some(error.clone());
            }
            return Err(error);
        }
        Ok(id)
    }

    fn start_process(self: &Arc<Self>, id: u32) -> Result<(), String> {
        let mut inner = self.inner.lock().unwrap();
        let worker = self.worker.clone();
        let handoff_dir = self.handoff_dir.clone();
        let inst = inner.instances.iter_mut().find(|i| i.id == id).ok_or("That client is gone")?;
        let spec = inst.spec.clone();
        let mut command = Command::new(&worker);
        // An update can name an object the client hasn't received yet (the
        // server sent it out of order). Queue it until the object arrives
        // instead of stopping the Luau engine over it.
        command.env("ROVE_TOLERATE_UNKNOWN_SETS", "1");
        // One stderr line per script HTTP request (no query strings), shown in
        // the console's debug view.
        command.env("ROVE_HTTP_LOG", "1");
        // The account's proxy, or none: never inherit one from this app's environment.
        match &inst.proxy {
            Some(proxy) => command.env(crate::socks5::PROXY_ENV, proxy),
            None => command.env_remove(crate::socks5::PROXY_ENV),
        };
        command.arg("--worker").args([
            "--seconds",
            &spec.options.seconds().to_string(),
            "--lua-memory-mib",
            &spec.options.lua_memory_mib.clamp(8, 512).to_string(),
        ]);
        if spec.sandbox {
            command.arg("--offline");
        } else if let Some(link) = &spec.private_link {
            command.args(["--private-link", link]);
        } else if let Some(place) = spec.place_id {
            command.args(["--place-id", &place.to_string()]);
            if let Some(job) = &spec.job_id {
                command.args(["--job-id", job]);
            }
        } else {
            return Err("Nothing to join: pick a place first".into());
        }
        if !spec.options.physics {
            command.arg("--no-physics");
        }
        if spec.options.lightweight {
            command.arg("--lightweight");
        }
        let mut handoff = None;
        if let Some(cookie) = &inst.cookie {
            util::private_dir(&handoff_dir)?;
            let path = handoff_dir.join(format!("{}.cookie", uuid::Uuid::new_v4().simple()));
            util::create_private_file(&path, cookie.as_bytes())?;
            command.arg("--credential-file").arg(&path);
            handoff = Some(path);
        }
        command.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped());
        // The worker is a console program; from a GUI app on Windows each one
        // would otherwise open its own console window.
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            const CREATE_NO_WINDOW: u32 = 0x0800_0000;
            command.creation_flags(CREATE_NO_WINDOW);
        }
        let mut child = match command.spawn() {
            Ok(child) => child,
            Err(e) => {
                if let Some(path) = &handoff {
                    let _ = std::fs::remove_file(path);
                }
                return Err(format!("Could not start the Rove client: {e}"));
            }
        };
        inst.generation += 1;
        let generation = inst.generation;
        inst.pid = Some(child.id());
        inst.stdin = child.stdin.take();
        let stdout = child.stdout.take();
        let stderr = child.stderr.take();
        inst.child = Some(child);
        inst.handoff = handoff;
        inst.phase.clear();
        inst.luau_ready = false;
        inst.ended_at = None;
        inst.end_reason = None;
        inst.failed = false;
        inst.report_seen = false;
        inst.stopping = None;
        inst.rejoin_at = None;
        inst.autoexec_sent = false;
        inst.started_at = util::now_ms();
        inst.connected_at = None;
        inst.rss = 0;
        let what = if spec.sandbox {
            "Starting a local sandbox (official Luau VM, fixture world, no Roblox connection)".to_owned()
        } else if spec.private_link.is_some() {
            "Starting a client for a private server".to_owned()
        } else {
            format!(
                "Starting a client for {}{}",
                spec.game_name.clone().unwrap_or_else(|| format!("place {}", spec.place_id.unwrap_or(0))),
                spec.job_id.as_ref().map(|j| format!(" · server {}", &j[..j.len().min(8)])).unwrap_or_default()
            )
        };
        inner.log(id, "notice", what);
        drop(inner);
        if let Some(stdout) = stdout {
            let manager = self.clone();
            thread::spawn(move || {
                let mut reader = BufReader::new(stdout);
                loop {
                    let mut bytes = Vec::new();
                    match (&mut reader).take(MAX_FRAME as u64).read_until(b'\n', &mut bytes) {
                        Ok(0) | Err(_) => break,
                        Ok(_) => {
                            if let Ok(value) = serde_json::from_slice::<Value>(&bytes) {
                                manager.on_frame(id, generation, value);
                            }
                        }
                    }
                }
            });
        }
        if let Some(stderr) = stderr {
            let manager = self.clone();
            thread::spawn(move || {
                let mut reader = BufReader::new(stderr);
                loop {
                    let mut line = String::new();
                    match (&mut reader).take(16 * 1024).read_line(&mut line) {
                        Ok(0) | Err(_) => break,
                        Ok(_) => {
                            let line = line.trim_end();
                            if !line.is_empty() {
                                manager.with_current(id, generation, |inner| inner.log(id, "debug", line.to_owned()));
                            }
                        }
                    }
                }
            });
        }
        Ok(())
    }

    fn with_current(&self, id: u32, generation: u32, f: impl FnOnce(&mut Inner)) {
        let mut inner = self.inner.lock().unwrap();
        if inner.instances.iter().any(|i| i.id == id && i.generation == generation) {
            f(&mut inner);
        }
    }

    fn on_frame(&self, id: u32, generation: u32, frame: Value) {
        let mut inner = self.inner.lock().unwrap();
        let Some(index) = inner.instances.iter().position(|i| i.id == id && i.generation == generation) else {
            return;
        };
        match frame["kind"].as_str().unwrap_or("") {
            "telemetry" => {
                let data = &frame["data"];
                let became_ready;
                {
                    let inst = &mut inner.instances[index];
                    if let Some(phase) = data["phase"].as_str() {
                        if phase == "connected" && inst.connected_at.is_none() {
                            inst.connected_at = Some(util::now_ms());
                        }
                        inst.phase = phase.to_owned();
                    }
                    let ready = data["luau_ready"].as_bool().unwrap_or(false);
                    became_ready = ready && !inst.luau_ready;
                    inst.luau_ready = ready;
                    if let Some(rss) = data["rss_bytes"].as_u64() {
                        inst.rss = rss;
                    }
                    if let Some(peak) = data["peak_sampled_rss_bytes"].as_u64() {
                        inst.peak = inst.peak.max(peak);
                    }
                    inst.peak = inst.peak.max(inst.rss);
                    if let Some(rtt) = data["rtt_ms"].as_f64() {
                        inst.rtt_ms = Some(rtt);
                    }
                    if let Some(jobs) = data["active_jobs"].as_u64() {
                        inst.active_jobs = jobs;
                    }
                    if inst.user_name.is_none() {
                        if let Some(account) = data["account"].as_str() {
                            inst.user_name = Some(account.to_owned());
                        }
                    }
                    if let Some(place) = data["place_id"].as_u64() {
                        inst.place_id = Some(place);
                    }
                    if let Some(job) = data["job_id"].as_str() {
                        inst.job_id = Some(job.to_owned());
                    }
                }
                if became_ready {
                    self.on_ready(&mut inner, index);
                }
            }
            "joined" => {
                let inst = &mut inner.instances[index];
                inst.place_id = frame["place_id"].as_u64().or(inst.place_id);
                inst.job_id = frame["job_id"].as_str().map(str::to_owned).or(inst.job_id.take());
                inst.user_id = frame["user_id"].as_u64();
                inst.user_name = frame["user_name"].as_str().map(str::to_owned).or(inst.user_name.take());
                inst.display_name = frame["display_name"].as_str().map(str::to_owned);
                let text = format!(
                    "Joined {} as {}{}",
                    inst.spec.game_name.clone().unwrap_or_else(|| format!("place {}", inst.place_id.unwrap_or(0))),
                    inst.display_name.clone().unwrap_or_default(),
                    inst.job_id.as_ref().map(|j| format!(" · server {}", &j[..j.len().min(8)])).unwrap_or_default()
                );
                inner.log(id, "notice", text);
            }
            "runtime" | "job" => self.runtime(&mut inner, id, &frame["reply"]),
            "notice" => {
                if let Some(message) = frame["message"].as_str() {
                    inner.log(id, "notice", message.trim().to_owned());
                }
            }
            "error" => {
                let message = frame["message"].as_str().unwrap_or("The client reported an error").to_owned();
                inner.log(id, "error", message);
            }
            "finished" => {
                let report = &frame["report"];
                let ok = report["ok"] == true;
                let stopped = report["stopped_by_user"] == true;
                let reason = if stopped {
                    "Left the game".to_owned()
                } else if ok {
                    report["stage"].as_str().map(|s| s.replace('_', " ")).unwrap_or_else(|| "Session ended".into())
                } else {
                    let engine = report["engine_runtime_error"].as_str();
                    match (report["error"].as_str(), engine) {
                        // The session only knows the engine stopped; say why it did.
                        (Some("engine-update-owner-stopped") | None, Some(why)) => format!("Luau engine stopped: {why}"),
                        _ => report["error"]
                            .as_str()
                            .or(report["transport_error"].as_str())
                            .or(report["stage"].as_str())
                            .unwrap_or("The session failed")
                            .to_owned(),
                    }
                };
                let inst = &mut inner.instances[index];
                inst.report_seen = true;
                inst.failed = !ok;
                inst.end_reason = Some(reason.clone());
                if stopped && inst.stopping.is_none() {
                    inst.stopping = Some(util::now_ms());
                }
                inner.log(id, if ok { "notice" } else { "error" }, reason);
            }
            _ => {}
        }
    }

    fn on_ready(&self, inner: &mut Inner, index: usize) {
        let id = inner.instances[index].id;
        let mut sends = Vec::new();
        if !inner.instances[index].autoexec_sent && self.autoexec_enabled.load(Ordering::Relaxed) {
            for (name, source) in self.autoexec.lock().unwrap().iter() {
                sends.push((format!("Auto-executed “{name}”"), source.clone()));
            }
        }
        inner.instances[index].autoexec_sent = true;
        for source in std::mem::take(&mut inner.instances[index].pending) {
            sends.push(("Ran a queued script".to_owned(), source));
        }
        for (label, source) in sends {
            let result = inner.instances[index]
                .stdin
                .as_mut()
                .map(|stdin| send(stdin, &json!({"op":"execute","source":source})));
            match result {
                Some(Ok(())) => inner.log(id, "input", label),
                _ => inner.log(id, "error", "Could not send a script to this client"),
            }
        }
    }

    fn runtime(&self, inner: &mut Inner, id: u32, reply: &Value) {
        if let Some(output) = reply["output"].as_str() {
            for line in output.lines().filter(|l| !l.is_empty()) {
                if let Some(rest) = line.strip_prefix("WARN: ") {
                    inner.log(id, "warn", rest.to_owned());
                } else {
                    inner.log(id, "print", line.to_owned());
                }
            }
        }
        if let Some(error) = reply["error"].as_str() {
            inner.log(id, "error", error.to_owned());
        }
        for event in reply["console_events"].as_array().into_iter().flatten() {
            if let Some(text) = event["text"].as_str().or(event["message"].as_str()) {
                let level = match event["type"].as_str().or(event["level"].as_str()) {
                    Some(kind) if kind.to_lowercase().contains("warn") => "warn",
                    Some(kind) if kind.to_lowercase().contains("err") => "error",
                    _ => "print",
                };
                inner.log(id, level, text.to_owned());
            }
        }
        for error in reply["task_errors"].as_array().into_iter().flatten() {
            inner.log(id, "error", error.as_str().map(str::to_owned).unwrap_or_else(|| error.to_string()));
        }
        if let Some(values) = reply["values"].as_array().filter(|v| !v.is_empty()) {
            inner.log(id, "result", values.iter().map(format_value).collect::<Vec<_>>().join(", "));
        }
        for job in reply["completed_jobs"].as_array().into_iter().flatten() {
            if reply["job_id"].is_number() && job["job_id"] == reply["job_id"] {
                continue;
            }
            self.runtime(inner, id, job);
        }
        if reply["output_truncated"] == true || reply["details_omitted"] == true {
            inner.log(id, "warn", "Some large script output was omitted");
        }
    }

    pub fn execute(&self, ids: &[u32], source: &str) -> Vec<Value> {
        let mut inner = self.inner.lock().unwrap();
        let first = source.lines().find(|l| !l.trim().is_empty()).unwrap_or("").trim();
        let summary = if source.lines().count() > 1 {
            format!("{} … ({} lines)", first.chars().take(60).collect::<String>(), source.lines().count())
        } else {
            first.chars().take(80).collect()
        };
        let mut results = Vec::new();
        for &id in ids {
            let Some(index) = inner.instances.iter().position(|i| i.id == id) else {
                results.push(json!({"id": id, "state": "missing"}));
                continue;
            };
            let inst = &mut inner.instances[index];
            if !inst.alive() {
                results.push(json!({"id": id, "state": "ended"}));
                continue;
            }
            if !inst.luau_ready {
                if inst.pending.len() >= 8 {
                    results.push(json!({"id": id, "state": "busy"}));
                    continue;
                }
                inst.pending.push(source.to_owned());
                inner.log(id, "input", format!("Queued until Luau is ready: {summary}"));
                results.push(json!({"id": id, "state": "queued"}));
                continue;
            }
            let sent = inst.stdin.as_mut().map(|s| send(s, &json!({"op":"execute","source":source})));
            if matches!(sent, Some(Ok(()))) {
                inner.log(id, "input", summary.clone());
                results.push(json!({"id": id, "state": "sent"}));
            } else {
                inner.log(id, "error", "Could not reach this client");
                results.push(json!({"id": id, "state": "failed"}));
            }
        }
        results
    }

    pub fn stop(&self, ids: &[u32]) {
        let mut inner = self.inner.lock().unwrap();
        let now = util::now_ms();
        let mut leaving = Vec::new();
        for inst in inner.instances.iter_mut().filter(|i| ids.contains(&i.id)) {
            inst.rejoin_at = None;
            if inst.alive() && inst.stopping.is_none() {
                inst.stopping = Some(now);
                if let Some(stdin) = inst.stdin.as_mut() {
                    let _ = send(stdin, &json!({"op":"leave"}));
                }
                leaving.push(inst.id);
            }
        }
        for id in leaving {
            inner.log(id, "notice", "Leaving…");
        }
    }

    pub fn stop_all(&self) {
        let ids: Vec<u32> = self.inner.lock().unwrap().instances.iter().map(|i| i.id).collect();
        self.stop(&ids);
    }

    /// Remove ended clients from the list (running ones are left alone).
    pub fn clear(&self, ids: &[u32]) {
        let mut inner = self.inner.lock().unwrap();
        inner
            .instances
            .retain(|i| !(ids.contains(&i.id) && !i.alive() && i.rejoin_at.is_none()));
    }

    pub fn kill_all(&self) {
        self.shutting_down.store(true, Ordering::Relaxed);
        let mut inner = self.inner.lock().unwrap();
        for inst in inner.instances.iter_mut() {
            if let Some(stdin) = inst.stdin.as_mut() {
                let _ = send(stdin, &json!({"op":"leave"}));
            }
        }
        thread::sleep(Duration::from_millis(300));
        for inst in inner.instances.iter_mut() {
            if let Some(child) = inst.child.as_mut() {
                let _ = child.kill();
                let _ = child.wait();
            }
            if let Some(path) = inst.handoff.take() {
                let _ = std::fs::remove_file(path);
            }
        }
    }

    pub fn views(&self) -> Vec<InstanceView> {
        self.inner.lock().unwrap().instances.iter().map(Instance::view).collect()
    }

    pub fn logs(&self, instance: Option<u32>, limit: usize) -> Vec<LogLine> {
        let inner = self.inner.lock().unwrap();
        let mut lines: Vec<LogLine> = inner
            .instances
            .iter()
            .filter(|i| instance.is_none_or(|id| id == i.id))
            .flat_map(|i| i.logs.iter().cloned())
            .collect();
        lines.sort_by_key(|l| l.seq);
        let skip = lines.len().saturating_sub(limit);
        lines.split_off(skip)
    }

    pub fn history(&self, id: u32) -> Vec<(u64, u64)> {
        self.inner
            .lock()
            .unwrap()
            .instances
            .iter()
            .find(|i| i.id == id)
            .map(|i| i.ram.iter().copied().collect())
            .unwrap_or_default()
    }

    /// The server a client actually landed in (for "same server" batches).
    pub fn job_of(&self, id: u32) -> Option<(String, bool)> {
        let inner = self.inner.lock().unwrap();
        let inst = inner.instances.iter().find(|i| i.id == id)?;
        Some((inst.job_id.clone().unwrap_or_default(), inst.ended_at.is_some()))
    }

    fn tick_loop(self: Arc<Self>) {
        let mut system = System::new();
        let mut last_cpu = 0u64;
        let mut last_emit = 0u64;
        loop {
            thread::sleep(Duration::from_millis(250));
            if self.shutting_down.load(Ordering::Relaxed) {
                return;
            }
            let now = util::now_ms();
            let mut restart = Vec::new();
            let (views, logs, any_alive) = {
                let mut inner = self.inner.lock().unwrap();
                let mut exited = Vec::new();
                for (index, inst) in inner.instances.iter_mut().enumerate() {
                    if let Some(child) = inst.child.as_mut() {
                        match child.try_wait() {
                            Ok(Some(status)) => exited.push((index, Some(status))),
                            Ok(None) => {
                                if inst.stopping.is_some_and(|at| now.saturating_sub(at) > 6000) {
                                    let _ = child.kill();
                                }
                            }
                            Err(_) => exited.push((index, None)),
                        }
                    }
                    let signed_in = !matches!(inst.phase.as_str(), "" | "authenticating");
                    if inst.handoff.is_some()
                        && (signed_in || !inst.alive() || now.saturating_sub(inst.started_at) > 45_000)
                    {
                        if let Some(path) = inst.handoff.take() {
                            let _ = std::fs::remove_file(path);
                        }
                    }
                    if inst.alive() && inst.rss > 0 && now.saturating_sub(inst.last_ram) >= 1000 {
                        inst.last_ram = now;
                        if inst.ram.len() >= RAM_POINTS {
                            inst.ram.pop_front();
                        }
                        inst.ram.push_back((now, inst.rss));
                    }
                    if inst.rejoin_at.is_some_and(|at| now >= at) {
                        restart.push(inst.id);
                    }
                }
                for (index, status) in exited {
                    self.on_exit(&mut inner, index, status, now);
                }
                if now.saturating_sub(last_cpu) >= 1000 {
                    last_cpu = now;
                    let pids: Vec<Pid> = inner
                        .instances
                        .iter()
                        .filter(|i| i.alive())
                        .filter_map(|i| i.pid.map(Pid::from_u32))
                        .collect();
                    if !pids.is_empty() {
                        system.refresh_processes_specifics(
                            ProcessesToUpdate::Some(&pids),
                            true,
                            ProcessRefreshKind::nothing().with_cpu().with_memory(),
                        );
                        for inst in inner.instances.iter_mut().filter(|i| i.alive()) {
                            if let Some(process) = inst.pid.and_then(|p| system.process(Pid::from_u32(p))) {
                                inst.cpu = process.cpu_usage();
                                if inst.rss == 0 {
                                    inst.rss = process.memory();
                                }
                            }
                        }
                    }
                }
                let any_alive = inner.instances.iter().any(|i| i.alive() || i.rejoin_at.is_some());
                let logs = std::mem::take(&mut inner.outbox);
                let views = if now.saturating_sub(last_emit) >= 500 || !logs.is_empty() {
                    Some(inner.instances.iter().map(Instance::view).collect::<Vec<_>>())
                } else {
                    None
                };
                (views, logs, any_alive)
            };
            for id in restart {
                if let Err(error) = self.start_process(id) {
                    let mut inner = self.inner.lock().unwrap();
                    inner.log(id, "error", error);
                    if let Some(inst) = inner.instances.iter_mut().find(|i| i.id == id) {
                        inst.rejoin_at = None;
                        inst.failed = true;
                        inst.ended_at = Some(util::now_ms());
                    }
                }
            }
            if !logs.is_empty() {
                (self.emit)("rove://logs", serde_json::to_value(&logs).unwrap_or_default());
            }
            if let Some(views) = views {
                if any_alive || now.saturating_sub(last_emit) >= 2000 {
                    last_emit = now;
                    (self.emit)("rove://instances", serde_json::to_value(&views).unwrap_or_default());
                }
            }
        }
    }

    fn on_exit(&self, inner: &mut Inner, index: usize, status: Option<ExitStatus>, now: u64) {
        let id = inner.instances[index].id;
        let (schedule, note) = {
            let inst = &mut inner.instances[index];
            inst.child = None;
            inst.stdin = None;
            inst.pid = None;
            inst.luau_ready = false;
            inst.cpu = 0.0;
            inst.ended_at = Some(now);
            if let Some(path) = inst.handoff.take() {
                let _ = std::fs::remove_file(path);
            }
            if !inst.report_seen {
                inst.failed = inst.stopping.is_none();
                inst.end_reason = Some(match status.and_then(|s| s.code()) {
                    Some(0) | None if inst.stopping.is_some() => "Left the game".into(),
                    Some(code) => format!("The client exited (code {code})"),
                    None => "The client was stopped".into(),
                });
            }
            let planned = inst.stopping.is_some()
                || inst.spec.sandbox
                || (!inst.failed
                    && !inst.spec.options.endless
                    && inst.connected_at.is_some_and(|at| {
                        now.saturating_sub(at) + 15_000 >= inst.spec.options.seconds() * 1000
                    }));
            if inst.spec.options.auto_rejoin && !planned && !self.shutting_down.load(Ordering::Relaxed) {
                inst.rejoins.retain(|t| now.saturating_sub(*t) < REJOIN_WINDOW_MS);
                if inst.rejoins.len() < REJOIN_LIMIT {
                    let delay = 5_000u64 << inst.rejoins.len();
                    inst.rejoins.push(now);
                    inst.rejoin_at = Some(now + delay);
                    // A chosen server that refused the join (full, shut down,
                    // restricted) will refuse again: let Roblox pick one.
                    let any_server = inst.connected_at.is_none() && inst.spec.job_id.take().is_some();
                    (true, format!(
                        "Rejoining{} in {} s (attempt {} of {})",
                        if any_server { " any server" } else { "" },
                        delay / 1000,
                        inst.rejoins.len(),
                        REJOIN_LIMIT
                    ))
                } else {
                    (false, "Stopped rejoining: 3 disconnects within 10 minutes".to_owned())
                }
            } else {
                (false, String::new())
            }
        };
        if !note.is_empty() {
            inner.log(id, if schedule { "notice" } else { "error" }, note);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn worker() -> Option<PathBuf> {
        let path = crate::worker_path();
        path.is_file().then_some(path)
    }

    fn wait(what: &str, mut ok: impl FnMut() -> bool) {
        let start = std::time::Instant::now();
        while !ok() {
            assert!(start.elapsed() < Duration::from_secs(30), "timed out waiting for {what}");
            thread::sleep(Duration::from_millis(100));
        }
    }

    /// A real worker in its offline sandbox: launch, run Luau, read the
    /// output, then leave. Skipped when no worker build is present.
    #[test]
    fn sandbox_client_runs_scripts_and_leaves() {
        let Some(worker) = worker() else {
            eprintln!("no rove-session-worker build; skipping");
            return;
        };
        let events = Arc::new(Mutex::new(Vec::<String>::new()));
        let seen = events.clone();
        let emit: Emit = Arc::new(move |name, _| seen.lock().unwrap().push(name.to_owned()));
        let dir = std::env::temp_dir().join(format!("rove-desktop-test-{}", uuid::Uuid::new_v4().simple()));
        let manager = Manager::new(emit, worker, dir.join("handoff"));
        manager.set_autoexec(vec![("boot".into(), "print('autoexec ran')".into())], true);
        let options = LaunchOptions { lightweight: false, physics: true, lua_memory_mib: 32, minutes: 1, auto_rejoin: false, endless: false };
        let id = manager
            .spawn(LaunchSpec { account_id: None, label: "sandbox".into(), sandbox: true, place_id: None, job_id: None,
                private_link: None, game_name: Some("Local sandbox".into()), options }, None, None)
            .unwrap();
        // Queued before Luau is ready, then flushed on readiness.
        let early = manager.execute(&[id], "print('queued early')");
        assert!(matches!(early[0]["state"].as_str(), Some("queued" | "sent")), "{early:?}");
        wait("Luau readiness", || manager.views().iter().any(|v| v.id == id && v.luau_ready));
        let result = manager.execute(&[id], "print('hello from the test'); warn('careful'); return 6 * 7, 'done'");
        assert_eq!(result[0]["state"], "sent");
        wait("script output", || {
            let logs = manager.logs(Some(id), 500);
            logs.iter().any(|l| l.level == "result" && l.text == "42, \"done\"")
                && logs.iter().any(|l| l.level == "print" && l.text == "hello from the test")
                && logs.iter().any(|l| l.level == "warn" && l.text == "careful")
                && logs.iter().any(|l| l.text == "autoexec ran")
                && logs.iter().any(|l| l.text == "queued early")
        });
        let view = manager.views().into_iter().find(|v| v.id == id).unwrap();
        assert!(view.rss > 1_000_000, "worker RSS should be reported: {}", view.rss);
        assert_eq!(view.status, "sandbox");
        manager.stop(&[id]);
        wait("the client to end", || manager.views().iter().any(|v| v.id == id && v.ended_at.is_some()));
        let view = manager.views().into_iter().find(|v| v.id == id).unwrap();
        assert!(!view.failed, "{:?}", view.end_reason);
        assert!(view.rejoin_at.is_none());
        assert!(events.lock().unwrap().iter().any(|e| e == "rove://instances"));
        let _ = std::fs::remove_dir_all(dir);
    }

    /// A script's HttpGet shows up as one debug line (for the console's debug
    /// view) and never carries the query string, where loaders put keys.
    #[test]
    fn script_http_requests_are_logged_for_the_debug_view_without_keys() {
        let Some(worker) = worker() else {
            eprintln!("no rove-session-worker build; skipping");
            return;
        };
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        listener.set_nonblocking(true).unwrap();
        let server = thread::spawn(move || {
            let deadline = std::time::Instant::now() + Duration::from_secs(30);
            let mut stream = loop {
                match listener.accept() {
                    Ok((stream, _)) => break stream,
                    Err(_) if std::time::Instant::now() < deadline => thread::sleep(Duration::from_millis(20)),
                    Err(_) => return,
                }
            };
            stream.set_nonblocking(false).unwrap();
            let mut request = [0u8; 4096];
            let _ = stream.read(&mut request);
            let _ = stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 15\r\nConnection: close\r\n\r\nprint('loaded')");
        });
        let emit: Emit = Arc::new(|_, _| {});
        let dir = std::env::temp_dir().join(format!("rove-desktop-test-{}", uuid::Uuid::new_v4().simple()));
        let manager = Manager::new(emit, worker, dir.join("handoff"));
        let options = LaunchOptions { lightweight: false, physics: true, lua_memory_mib: 32, minutes: 1, auto_rejoin: false, endless: false };
        let id = manager
            .spawn(LaunchSpec { account_id: None, label: "sandbox".into(), sandbox: true, place_id: None, job_id: None,
                private_link: None, game_name: Some("Local sandbox".into()), options }, None, None)
            .unwrap();
        wait("Luau readiness", || manager.views().iter().any(|v| v.id == id && v.luau_ready));
        let url = format!("http://127.0.0.1:{port}/files/AbCdEf0123456789XyZ0123456789abcd/loader.lua?script_key=FAKE_SECRET_KEY");
        manager.execute(&[id], &format!("local s = game:HttpGet('{url}'); print('got ' .. #s)"));
        let expected = format!("http GET http://127.0.0.1:{port}/files/AbCdEf…/loader.lua?… → 200 OK · 15 B");
        wait("the request's debug line", || {
            manager.logs(Some(id), 500).iter().any(|l| l.level == "debug" && l.text.starts_with(&expected))
        });
        wait("the script's print", || manager.logs(Some(id), 500).iter().any(|l| l.text == "got 15"));
        // The console's echo of the sent script is the user's own text; the
        // client's own (debug) lines must never repeat a key from a URL.
        let logs = manager.logs(Some(id), 500);
        assert!(logs.iter().filter(|l| l.level == "debug").all(|l| !l.text.contains("FAKE_SECRET_KEY")), "a key reached the debug log");
        manager.stop(&[id]);
        wait("the client to end", || manager.views().iter().any(|v| v.id == id && v.ended_at.is_some()));
        server.join().unwrap();
        let _ = std::fs::remove_dir_all(dir);
    }
}
