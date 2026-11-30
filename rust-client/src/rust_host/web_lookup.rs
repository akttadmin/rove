//! Client-side Roblox APIs that the real client answers from Roblox's web
//! services: group membership, game pass and asset ownership, product info,
//! user names and badges. Requests go only to Roblox's public HTTPS endpoints,
//! carry no cookie or account data, are cached for the session and merged
//! when several scripts ask the same thing. The calling script waits (one
//! frame at a time, like Roblox's yielding *Async calls) while a request is in
//! flight.
use super::world::{self, WorldRef};
use mlua::{Function, Lua, MultiValue, Value};
use serde_json::Value as Json;
use std::cell::RefCell;
use std::collections::HashMap;
use std::io::Read;
use std::rc::{Rc, Weak};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const MAX_IN_FLIGHT: usize = 8;
const MAX_BODY: u64 = 1024 * 1024;
const REQUEST_DEADLINE: Duration = Duration::from_secs(15);

/// Fetches one Roblox web endpoint. Swappable so tests never use the network.
pub(crate) trait Fetch: Send + Sync {
    fn fetch(&self, request: &Request) -> Result<Json, String>;
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) enum Request {
    Get(String),
    PostJson(String, String),
}

impl Request {
    pub(crate) fn url(&self) -> &str {
        match self {
            Request::Get(url) | Request::PostJson(url, _) => url,
        }
    }
}

/// Used by tests unless they install canned replies.
struct Offline;

impl Fetch for Offline {
    fn fetch(&self, _: &Request) -> Result<Json, String> {
        Err("offline".into())
    }
}

struct Https(ureq::Agent);

impl Fetch for Https {
    fn fetch(&self, request: &Request) -> Result<Json, String> {
        let host = request.url().strip_prefix("https://").and_then(|rest| rest.split('/').next()).unwrap_or("");
        if !host.ends_with(".roblox.com") {
            return Err("refusing a request outside roblox.com".into());
        }
        let result = match request {
            Request::Get(url) => self.0.get(url).set("Accept", "application/json").call(),
            Request::PostJson(url, body) => self
                .0
                .post(url)
                .set("Accept", "application/json")
                .set("Content-Type", "application/json")
                .send_string(body),
        };
        match result {
            Ok(response) => {
                let mut body = String::new();
                response
                    .into_reader()
                    .take(MAX_BODY)
                    .read_to_string(&mut body)
                    .map_err(|_| "Roblox's reply was interrupted".to_string())?;
                serde_json::from_str(&body).map_err(|_| "Roblox sent an unreadable reply".to_string())
            }
            Err(ureq::Error::Status(429, _)) => Err("Roblox is rate limiting requests; try again later".into()),
            Err(ureq::Error::Status(404, _)) => Err("HTTP 404 (Not Found)".into()),
            Err(ureq::Error::Status(code, _)) => Err(format!("HTTP {code}")),
            Err(_) => Err("could not reach Roblox".into()),
        }
    }
}

type Slot = Arc<Mutex<Option<Result<Json, String>>>>;
type Finish = Rc<dyn Fn(&Lua, &Json) -> mlua::Result<MultiValue>>;

struct State {
    fetch: Arc<dyn Fetch>,
    cache: HashMap<Request, Result<Json, String>>,
    in_flight: HashMap<Request, Slot>,
    waiting: HashMap<u64, (Request, Finish, Instant)>,
    next_token: u64,
    drivers: HashMap<&'static str, Function>,
}

type StateRef = Rc<RefCell<State>>;

fn state(lua: &Lua) -> StateRef {
    if let Some(state) = lua.app_data_ref::<StateRef>() {
        return state.clone();
    }
    let agent = crate::proxy::agent_builder()
        .timeout(Duration::from_secs(10))
        .redirects(0)
        .user_agent("Rove")
        .build();
    let state = Rc::new(RefCell::new(State {
        fetch: if cfg!(test) { Arc::new(Offline) } else { Arc::new(Https(agent)) },
        cache: HashMap::new(),
        in_flight: HashMap::new(),
        waiting: HashMap::new(),
        next_token: 1,
        drivers: HashMap::new(),
    }));
    lua.set_app_data(state.clone());
    state
}

/// Tests replace the network with canned replies.
#[cfg(test)]
pub(crate) fn set_fetch(lua: &Lua, fetch: Arc<dyn Fetch>) {
    state(lua).borrow_mut().fetch = fetch;
}

/// What a method needs: an answer now, or the reply to one web request.
enum Start {
    Ready(MultiValue),
    Fetch(Request, Finish),
}

fn err(message: impl Into<String>) -> mlua::Error {
    mlua::Error::RuntimeError(message.into())
}

/// Begin: answer from the cache if possible, otherwise start (or join) the
/// request and hand back a token to poll.
fn begin(lua: &Lua, start: Start, can_wait: bool) -> mlua::Result<MultiValue> {
    let (request, finish) = match start {
        Start::Ready(values) => {
            let mut out = vec![Value::Boolean(true)];
            out.extend(values);
            return Ok(MultiValue::from_vec(out));
        }
        Start::Fetch(request, finish) => (request, finish),
    };
    let state = state(lua);
    let cached = state.borrow().cache.get(&request).cloned();
    if let Some(result) = cached {
        let mut out = vec![Value::Boolean(true)];
        out.extend(finish_result(lua, &finish, result)?);
        return Ok(MultiValue::from_vec(out));
    }
    if !can_wait {
        // Outside a yieldable thread: answer as if Roblox had nothing on
        // record (not in the group, rank 0, "Guest"), like Rove did before.
        let mut out = vec![Value::Boolean(true)];
        out.extend(finish(lua, &Json::Null)?);
        return Ok(MultiValue::from_vec(out));
    }
    let mut s = state.borrow_mut();
    if !s.in_flight.contains_key(&request) {
        if s.in_flight.len() >= MAX_IN_FLIGHT {
            return Err(err("too many Roblox web requests at once; try again shortly"));
        }
        let slot: Slot = Arc::new(Mutex::new(None));
        let fetch = s.fetch.clone();
        let thread_slot = slot.clone();
        let thread_request = request.clone();
        std::thread::Builder::new()
            .name("rove-web-lookup".into())
            .spawn(move || {
                let result = fetch.fetch(&thread_request);
                if let Ok(mut slot) = thread_slot.lock() {
                    *slot = Some(result);
                }
            })
            .map_err(|_| err("could not start a web request"))?;
        s.in_flight.insert(request.clone(), slot);
    }
    let token = s.next_token;
    s.next_token += 1;
    s.waiting.insert(token, (request, finish, Instant::now() + REQUEST_DEADLINE));
    Ok(MultiValue::from_vec(vec![Value::Boolean(false), Value::Number(token as f64)]))
}

fn finish_result(lua: &Lua, finish: &Finish, result: Result<Json, String>) -> mlua::Result<MultiValue> {
    match result {
        Ok(json) => finish(lua, &json),
        Err(message) => Err(err(message)),
    }
}

/// Poll: "pending", or "ok" plus the answer, or "err" plus the reason.
fn poll(lua: &Lua, token: u64) -> mlua::Result<MultiValue> {
    let state = state(lua);
    let Some((request, finish, deadline)) = state.borrow().waiting.get(&token).cloned() else {
        return Err(err("unknown web request"));
    };
    let slot = state.borrow().in_flight.get(&request).cloned();
    let done = match &slot {
        Some(slot) => slot.lock().ok().and_then(|mut s| s.take()),
        None => state.borrow().cache.get(&request).cloned(),
    };
    let Some(result) = done else {
        if Instant::now() > deadline {
            state.borrow_mut().waiting.remove(&token);
            return Ok(MultiValue::from_vec(vec![
                Value::String(lua.create_string("err")?),
                Value::String(lua.create_string("Roblox did not answer in time")?),
            ]));
        }
        return Ok(MultiValue::from_vec(vec![Value::String(lua.create_string("pending")?)]));
    };
    {
        let mut s = state.borrow_mut();
        s.waiting.remove(&token);
        s.in_flight.remove(&request);
        // Failures aren't cached for long-lived sessions to retry later.
        if result.is_ok() {
            s.cache.insert(request, result.clone());
        }
    }
    match finish_result(lua, &finish, result) {
        Ok(values) => {
            let mut out = vec![Value::String(lua.create_string("ok")?)];
            out.extend(values);
            Ok(MultiValue::from_vec(out))
        }
        Err(error) => Ok(MultiValue::from_vec(vec![
            Value::String(lua.create_string("err")?),
            Value::String(lua.create_string(error.to_string().trim_start_matches("runtime error: "))?),
        ])),
    }
}

const DRIVER: &str = r#"
    return function(name, start, poll)
        return function(...)
            local results = table.pack(start(coroutine.isyieldable() and task ~= nil, ...))
            if results[1] then return table.unpack(results, 2, results.n) end
            local token = results[2]
            while true do
                local step = table.pack(poll(token))
                if step[1] == "ok" then return table.unpack(step, 2, step.n) end
                if step[1] == "err" then error(name .. ": " .. tostring(step[2]), 2) end
                task.wait()
            end
        end
    end
"#;

type Starter = fn(&Lua, &WorldRef, &str, MultiValue) -> mlua::Result<Start>;

/// The Lua function a script gets for `receiver:Method`: one per method,
/// created on first use.
fn driver(lua: &Lua, ctx: &WorldRef, class: &'static str, name: &'static str, starter: Starter) -> mlua::Result<Function> {
    let state = state(lua);
    if let Some(function) = state.borrow().drivers.get(name) {
        return Ok(function.clone());
    }
    let weak: Weak<RefCell<world::World>> = Rc::downgrade(ctx);
    let start = lua.create_function(move |lua, (can_wait, mut args): (bool, MultiValue)| {
        let ctx = weak.upgrade().ok_or_else(|| err("world was released"))?;
        let receiver = args.pop_front().unwrap_or(Value::Nil);
        let id = world::instance_id(&receiver)
            .filter(|_| world::instance_belongs_to(&receiver, &ctx))
            .filter(|id| world::is_a(&ctx, id, class))
            .ok_or_else(|| err(format!("Expected ':' not '.' calling member function {name}")))?;
        let start = starter(lua, &ctx, &id, args)?;
        begin(lua, start, can_wait)
    })?;
    let poll_fn = lua.create_function(|lua, token: f64| poll(lua, token as u64))?;
    let factory: Function = lua.load(DRIVER).eval()?;
    let function: Function = factory.call((name, start, poll_fn))?;
    state.borrow_mut().drivers.insert(name, function.clone());
    Ok(function)
}

// ---------- argument helpers ----------

fn integer(args: &MultiValue, index: usize, method: &str, what: &str) -> mlua::Result<i64> {
    match args.get(index) {
        Some(Value::Integer(n)) => Ok(*n),
        Some(Value::Number(n)) if n.fract() == 0.0 && n.is_finite() => Ok(*n as i64),
        Some(Value::String(s)) => s
            .to_str()
            .ok()
            .and_then(|s| s.trim().parse::<i64>().ok())
            .ok_or_else(|| err(format!("{method}: {what} must be a number"))),
        _ => Err(err(format!("Argument {} missing or nil to '{method}' ({what})", index + 1))),
    }
}


fn user_id_of(ctx: &WorldRef, player: &str) -> mlua::Result<i64> {
    Ok(world::get_property(ctx, player, "UserId").ok().and_then(|v| v.as_i64()).unwrap_or(0))
}


fn values(items: Vec<Value>) -> MultiValue {
    MultiValue::from_vec(items)
}

// ---------- groups ----------

/// Group data the session already has (a replicated or test-provided
/// `groups` map). Used before asking Roblox.
fn known_group(ctx: &WorldRef, player: &str, group: i64) -> Option<(bool, i64, String)> {
    let world = ctx.borrow();
    let key = group.to_string();
    let entry = world
        .nodes
        .peek(player)
        .and_then(|n| n.local_overrides.get("__Groups").cloned())
        .and_then(|g| g.get(&key).cloned())
        .or_else(|| world.snapshot.get("groups").and_then(|g| g.get(&key)).cloned())?;
    let rank = entry.get("rank").and_then(Json::as_i64).unwrap_or(1).clamp(0, 255);
    let role = entry
        .get("role")
        .and_then(Json::as_str)
        .unwrap_or(if rank > 0 { "Member" } else { "Guest" })
        .to_owned();
    Some((rank > 0, rank, role))
}

fn group_roles_request(user_id: i64) -> Request {
    Request::Get(format!("https://groups.roblox.com/v2/users/{user_id}/groups/roles"))
}

/// (in group, rank, role) for one group from a user's groups/roles reply.
fn membership(json: &Json, group: i64) -> (bool, i64, String) {
    json.get("data")
        .and_then(Json::as_array)
        .and_then(|list| list.iter().find(|item| item.pointer("/group/id").and_then(Json::as_i64) == Some(group)))
        .map(|item| {
            let rank = item.pointer("/role/rank").and_then(Json::as_i64).unwrap_or(0);
            let role = item.pointer("/role/name").and_then(Json::as_str).unwrap_or("Member").to_owned();
            (rank > 0, rank, role)
        })
        .unwrap_or((false, 0, "Guest".to_owned()))
}

fn group_starter(lua: &Lua, ctx: &WorldRef, player: &str, args: MultiValue, method: &'static str, pick: fn(&Lua, (bool, i64, String)) -> mlua::Result<Value>) -> mlua::Result<Start> {
    let group = integer(&args, 0, method, "groupId")?;
    if let Some(known) = known_group(ctx, player, group) {
        return Ok(Start::Ready(values(vec![pick(lua, known)?])));
    }
    let user = user_id_of(ctx, player)?;
    if user <= 0 {
        return Ok(Start::Ready(values(vec![pick(lua, (false, 0, "Guest".into()))?])));
    }
    Ok(Start::Fetch(
        group_roles_request(user),
        Rc::new(move |lua, json| Ok(values(vec![pick(lua, membership(json, group))?]))),
    ))
}

fn is_in_group(lua: &Lua, ctx: &WorldRef, id: &str, args: MultiValue) -> mlua::Result<Start> {
    group_starter(lua, ctx, id, args, "IsInGroup", |_, m| Ok(Value::Boolean(m.0)))
}
fn rank_in_group(lua: &Lua, ctx: &WorldRef, id: &str, args: MultiValue) -> mlua::Result<Start> {
    group_starter(lua, ctx, id, args, "GetRankInGroup", |_, m| Ok(Value::Integer(m.1)))
}
fn role_in_group(lua: &Lua, ctx: &WorldRef, id: &str, args: MultiValue) -> mlua::Result<Start> {
    group_starter(lua, ctx, id, args, "GetRoleInGroup", |lua, m| Ok(Value::String(lua.create_string(&m.2)?)))
}







// ---------- users ----------

fn name_from_user_id(_: &Lua, _: &WorldRef, _: &str, args: MultiValue) -> mlua::Result<Start> {
    let user = integer(&args, 0, "GetNameFromUserIdAsync", "userId")?;
    Ok(Start::Fetch(
        Request::Get(format!("https://users.roblox.com/v1/users/{user}")),
        Rc::new(|lua, json| {
            let name = json.get("name").and_then(Json::as_str).ok_or_else(|| err("user not found"))?;
            Ok(values(vec![Value::String(lua.create_string(name)?)]))
        }),
    ))
}

fn user_id_from_name(_: &Lua, _: &WorldRef, _: &str, args: MultiValue) -> mlua::Result<Start> {
    let name = match args.front() {
        Some(Value::String(s)) => s.to_str()?.trim().to_owned(),
        _ => return Err(err("Argument 1 missing or nil to 'GetUserIdFromNameAsync' (userName)")),
    };
    if name.is_empty() || name.len() > 64 {
        return Err(err("GetUserIdFromNameAsync: invalid user name"));
    }
    let body = serde_json::json!({"usernames": [name], "excludeBannedUsers": true}).to_string();
    Ok(Start::Fetch(
        Request::PostJson("https://users.roblox.com/v1/usernames/users".into(), body),
        Rc::new(|_, json| {
            let id = json
                .pointer("/data/0/id")
                .and_then(Json::as_i64)
                .ok_or_else(|| err("user not found"))?;
            Ok(values(vec![Value::Integer(id)]))
        }),
    ))
}



// ---------- wiring ----------

const METHODS: &[(&str, &str, Starter)] = &[
    ("Player", "IsInGroup", is_in_group),
    ("Player", "GetRankInGroup", rank_in_group),
    ("Player", "GetRoleInGroup", role_in_group),
    ("Players", "GetNameFromUserIdAsync", name_from_user_id),
    ("Players", "GetUserIdFromNameAsync", user_id_from_name),
];

macro_rules! getter {
    ($fn_name:ident, $index:expr) => {
        fn $fn_name(lua: &Lua, ctx: &WorldRef, id: &str) -> mlua::Result<Option<Value>> {
            let (class, name, starter) = METHODS[$index];
            if !world::is_a(ctx, id, class) {
                return Ok(None);
            }
            Ok(Some(Value::Function(driver(lua, ctx, class, name, starter)?)))
        }
    };
}
getter!(get_0, 0);
getter!(get_1, 1);
getter!(get_2, 2);
getter!(get_3, 3);
getter!(get_4, 4);

/// True for methods answered here; plain method registrations for these are
/// skipped so the yielding version is the one scripts get.
pub(super) fn handles(class: &str, name: &str) -> bool {
    METHODS.iter().any(|(c, n, _)| *c == class && *n == name)
}

pub(super) fn install(ctx: &WorldRef) {
    let getters: [world::Getter; 5] = [get_0, get_1, get_2, get_3, get_4];
    for ((_, name, _), getter) in METHODS.iter().zip(getters) {
        world::register_getter(ctx, name, getter);
    }
}
