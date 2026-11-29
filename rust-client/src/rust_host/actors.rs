//! In-process Actor VMs and data-only message routing.
//!
//! Each Actor owns a separate Luau state and world fork. The runtime advances
//! those states serially under one shared time budget; Parallel callbacks are
//! rejected until Luau parallel scheduling exists.

use super::{
    integrity, scheduler,
    shared_tables::{self, SharedTableRegistry},
    signals, values,
    world::{self, WorldRef},
};
use mlua::{Function, Lua, MultiValue, Result, Thread, Value};
use serde_json::{json, Map, Value as Json};
use std::{
    cell::RefCell,
    collections::{HashMap, HashSet, VecDeque},
    rc::{Rc, Weak},
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

const MAX_ACTORS: usize = 64;
const MAX_MESSAGES: usize = 4096;
const MAX_TOPIC_BYTES: usize = 256;
const MAX_ARGUMENTS: usize = 64;
const MAX_MESSAGE_BYTES: usize = 64 * 1024;
const MAX_MESSAGE_ITEMS: usize = 4096;
const MAX_MESSAGE_DEPTH: usize = 16;
const MAX_MESSAGE_AGE: u16 = 120;
const ACTOR_MEMORY_BYTES: usize = 8 * 1024 * 1024;
const MAX_COMM_CHANNELS: usize = 256;
const MAX_COMM_QUEUE: usize = 256;
const MAX_COMM_SYNC_ROUNDS: usize = 8;

type RuntimeRef = Rc<RefCell<ActorRuntime>>;
type BusRef = Rc<RefCell<MessageBus>>;
pub type ActorQueueHandle = BusRef;

#[derive(Clone, Default)]
pub struct CommChannelRegistry {
    inner: Arc<Mutex<CommChannelRegistryInner>>,
}

#[derive(Default)]
struct CommChannelRegistryInner {
    next_id: u64,
    channels: HashMap<u64, CommChannelSlot>,
}

#[derive(Default)]
struct CommChannelSlot {
    subscribers: HashMap<u64, VecDeque<Vec<Json>>>,
}

impl CommChannelRegistry {
    fn lock_inner(&self) -> Result<std::sync::MutexGuard<'_, CommChannelRegistryInner>> {
        self.inner
            .lock()
            .map_err(|_| error("CommChannel registry lock poisoned"))
    }

    fn allocate(&self, creator_vm_id: u64) -> Result<u64> {
        let mut inner = self.lock_inner()?;
        if inner.channels.len() >= MAX_COMM_CHANNELS {
            return Err(error("CommChannel limit exceeded"));
        }
        let id = inner
            .next_id
            .checked_add(1)
            .ok_or_else(|| error("CommChannel id exhausted"))?;
        inner.next_id = id;
        let mut slot = CommChannelSlot::default();
        slot.subscribers.insert(creator_vm_id, VecDeque::new());
        inner.channels.insert(id, slot);
        Ok(id)
    }

    fn attach(&self, channel_id: u64, vm_id: u64) -> Result<bool> {
        let mut inner = self.lock_inner()?;
        let Some(slot) = inner.channels.get_mut(&channel_id) else {
            return Ok(false);
        };
        slot.subscribers.entry(vm_id).or_default();
        Ok(true)
    }

    fn exists(&self, channel_id: u64) -> bool {
        self.inner
            .lock()
            .is_ok_and(|inner| !inner.channels.is_empty() && inner.channels.contains_key(&channel_id))
    }

    fn publish(&self, channel_id: u64, sender_vm_id: u64, payload: Vec<Json>) -> Result<bool> {
        let mut inner = self.lock_inner()?;
        let Some(slot) = inner.channels.get_mut(&channel_id) else {
            return Err(error("CommChannel does not exist"));
        };
        let mut had_remote = false;
        for (&sub_vm_id, queue) in &mut slot.subscribers {
            if sub_vm_id == sender_vm_id {
                continue;
            }
            if queue.len() >= MAX_COMM_QUEUE {
                return Err(error("CommChannel message queue is full"));
            }
            queue.push_back(payload.clone());
            had_remote = true;
        }
        Ok(had_remote)
    }

    fn has_any_pending(&self) -> bool {
        self.inner.lock().is_ok_and(|inner| {
            !inner.channels.is_empty()
                && inner
                    .channels
                    .values()
                    .any(|slot| slot.subscribers.values().any(|q| !q.is_empty()))
        })
    }

    fn has_pending_for(&self, vm_id: u64) -> bool {
        self.inner.lock().is_ok_and(|inner| {
            !inner.channels.is_empty()
                && inner
                    .channels
                    .values()
                    .any(|slot| slot.subscribers.get(&vm_id).is_some_and(|q| !q.is_empty()))
        })
    }

    fn drain_for(&self, vm_id: u64) -> Vec<(u64, Vec<Json>)> {
        let Ok(mut inner) = self.inner.lock() else {
            return Vec::new();
        };
        if inner.channels.is_empty() {
            return Vec::new();
        }
        let mut channel_ids: Vec<u64> = inner
            .channels
            .iter()
            .filter_map(|(&id, slot)| {
                slot.subscribers
                    .get(&vm_id)
                    .is_some_and(|q| !q.is_empty())
                    .then_some(id)
            })
            .collect();
        if channel_ids.is_empty() {
            return Vec::new();
        }
        channel_ids.sort_unstable();
        let mut out = Vec::new();
        for ch_id in channel_ids {
            if let Some(queue) = inner
                .channels
                .get_mut(&ch_id)
                .and_then(|slot| slot.subscribers.get_mut(&vm_id))
            {
                while let Some(args) = queue.pop_front() {
                    out.push((ch_id, args));
                }
                if queue.capacity() > 32 {
                    queue.shrink_to(16);
                }
            }
        }
        out
    }

    fn unsubscribe_vm(&self, vm_id: u64) {
        if let Ok(mut inner) = self.inner.lock() {
            for slot in inner.channels.values_mut() {
                slot.subscribers.remove(&vm_id);
            }
        }
    }
}

#[derive(Default)]
struct LocalCommState {
    by_channel: HashMap<u64, String>,
    by_instance: HashMap<String, u64>,
}

#[derive(Clone)]
struct ActorContext {
    actor_id: Option<String>,
    vm_id: u64,
    world: Weak<RefCell<world::World>>,
    queue: BusRef,
    shared_tables: SharedTableRegistry,
    comm_channels: CommChannelRegistry,
    local_comm: Rc<RefCell<LocalCommState>>,
}

#[derive(Clone)]
struct Message {
    target: String,
    topic: Vec<u8>,
    arguments: Vec<Json>,
    age: u16,
}

#[derive(Default)]
pub struct MessageBus {
    messages: VecDeque<Message>,
    dropped: u64,
}

#[derive(Default)]
struct ScriptJob {
    id: u64,
    thread: Option<Thread>,
    state: String,
    error: Option<String>,
    timed_out: bool,
}

struct ActorVm {
    script_catalog_generation: Option<Arc<()>>,
    id: String,
    generation: u64,
    lua: Lua,
    has_connections_fn: Function,
    world: WorldRef,
    scheduler: scheduler::SchedulerRef,
    jobs: HashMap<u64, ScriptJob>,
    next_job: u64,
    started: Instant,
    last_step: Instant,
    last_synced_root_mutation_cursor: usize,
    output: String,
    task_errors: Vec<String>,
}

#[derive(Default)]
pub struct ActorRuntime {
    stage_timings: std::collections::BTreeMap<&'static str, crate::stage_timing::StageTiming>,
    actors: HashMap<String, Rc<RefCell<ActorVm>>>,
    actor_order: Vec<String>,
    next_cursor: usize,
    queue: BusRef,
    comm_channels: CommChannelRegistry,
    pumping_comm: bool,
    #[allow(dead_code)]
    shared_tables: Option<SharedTableRegistry>,
    memory_limit: Option<usize>,
    next_actor_generation: u64,
    actor_topology_cache: Option<ActorTopologyCache>,
    runnable_source_cache: Option<RunnableSourceCache>,
    #[cfg(test)]
    topology_scan_count: usize,
    #[cfg(test)]
    runnable_source_scan_count: usize,
}

struct ActorTopologyCache {
    world: Weak<RefCell<world::World>>,
    sequence: u64,
    actor_runnable_revision: u64,
    joint_topology_revision: u64,
    node_count: usize,
    actor_ids_in_order: Vec<String>,
}

struct RunnableSourceCache {
    world: Weak<RefCell<world::World>>,
    revision: u64,
    node_count: usize,
    actor_ids: HashSet<String>,
}

fn error(message: impl Into<String>) -> mlua::Error {
    mlua::Error::RuntimeError(message.into())
}

fn runtime_ref(lua: &Lua) -> Result<RuntimeRef> {
    lua.app_data_ref::<RuntimeRef>()
        .map(|runtime| runtime.clone())
        .ok_or_else(|| error("Actor runtime is not installed"))
}

fn context(lua: &Lua) -> Result<ActorContext> {
    lua.app_data_ref::<ActorContext>()
        .map(|context| context.clone())
        .ok_or_else(|| error("Actor message bindings are not installed"))
}

/// Current isolated Actor context, if this Lua state belongs to an Actor.
pub fn actor_id(lua: &Lua) -> Option<String> {
    lua.app_data_ref::<ActorContext>()
        .and_then(|context| context.actor_id.clone())
}

/// Whether an Actor VM will be stepped this frame, including not-yet-created
/// VMs with admitted runnable scripts. Session pumping only needs this boolean
/// to reserve an independent share before root bookkeeping consumes wall time.
pub fn has_planned_vm(root_lua: &Lua, root_world: &WorldRef) -> bool {
    let Ok(runtime) = runtime_ref(root_lua) else {
        return false;
    };
    let world = root_world.borrow();
    let mut runtime = runtime.borrow_mut();
    if runtime.actors.keys().any(|id| world.nodes.is_live(id)) {
        return true;
    }
    let has_live_actor = cached_actor_ids_in_order(&mut runtime, root_world, &world)
        .iter()
        .any(|id| world.nodes.is_live(id));
    if !has_live_actor {
        return false;
    }
    let _ = cached_runnable_actor_ids(&mut runtime, root_world, &world);
    let runtime_ref: &ActorRuntime = &runtime;
    let Some(runnable) = runtime_ref.runnable_source_cache.as_ref() else {
        return false;
    };
    if runnable.actor_ids.is_empty() {
        return false;
    }
    runtime_ref
        .actor_topology_cache
        .as_ref()
        .is_some_and(|topo| {
            topo.actor_ids_in_order
                .iter()
                .any(|id| world.nodes.is_live(id) && runnable.actor_ids.contains(id))
        })
}

/// Borrow one live Actor VM for a bounded host-side operation. The runtime's
/// map borrow is released before the callback runs, so callbacks may safely
/// enqueue actor messages or make other runtime calls.
pub fn with_actor<R>(
    root_lua: &Lua,
    actor_id: &str,
    callback: impl FnOnce(&Lua, &WorldRef, &scheduler::SchedulerRef) -> Result<R>,
) -> Result<Option<R>> {
    let runtime = runtime_ref(root_lua)?;
    let actor = runtime.borrow().actors.get(actor_id).cloned();
    let Some(actor) = actor else {
        return Ok(None);
    };
    let actor = actor.borrow();
    callback(&actor.lua, &actor.world, &actor.scheduler).map(Some)
}

/// Async asset replies belong to one VM incarnation, even if the Actor ID is reused.
pub fn with_actor_generation<R>(
    root_lua: &Lua,
    actor_id: &str,
    generation: u64,
    callback: impl FnOnce(&Lua) -> Result<R>,
) -> Result<Option<R>> {
    let runtime = runtime_ref(root_lua)?;
    let actor = runtime.borrow().actors.get(actor_id).cloned();
    let Some(actor) = actor else { return Ok(None); };
    let actor = actor.borrow();
    if actor.generation != generation { return Ok(None); }
    callback(&actor.lua).map(Some)
}

/// Run an operation in one exact Actor VM incarnation while exposing only its
/// Rust-side world and scheduler handles to the host callback.
pub(crate) fn with_actor_generation_world<R>(
    root_lua: &Lua, actor_id: &str, generation: u64,
    callback: impl FnOnce(&Lua, &WorldRef) -> Result<R>,
) -> Result<Option<R>> {
    let runtime = runtime_ref(root_lua)?;
    let actor = runtime.borrow().actors.get(actor_id).cloned();
    let Some(actor) = actor else { return Ok(None) };
    let actor = actor.borrow();
    if actor.generation != generation { return Ok(None) }
    callback(&actor.lua, &actor.world).map(Some)
}

/// Real signal records owned by live Actor VMs, fenced by shared replicated
/// instance identity. No Lua callback or thread escapes its originating VM.
pub(crate) fn foreign_connections(
    root_lua: &Lua, root_world: &WorldRef, instance_id: &str,
    class_name: &str, signal_name: &str,
) -> Result<Vec<(String, u64, signals::ActorConnectionDescriptor)>> {
    if instance_id.starts_with("local:") { return Ok(Vec::new()) }
    let Some(runtime) = root_lua.app_data_ref::<RuntimeRef>().map(|r| r.clone()) else {
        return Ok(Vec::new());
    };
    let actors = {
        let runtime = runtime.borrow();
        runtime.actor_order.iter().filter_map(|id| runtime.actors.get(id).map(|a| (id.clone(), a.clone()))).collect::<Vec<_>>()
    };
    let mut result = Vec::new();
    for (actor_id, actor) in actors {
        let actor = actor.borrow();
        let root_node = root_world.borrow().nodes.get(instance_id).cloned();
        let actor_node = actor.world.borrow().nodes.get(instance_id).cloned();
        if !matches!((root_node, actor_node), (Some(r), Some(a)) if !r.destroyed && !a.destroyed && r.server_owned && a.server_owned && r.class_name == class_name && a.class_name == class_name) { continue; }
        for row in signals::connection_descriptors(&actor.lua, &actor.world, instance_id, signal_name)? {
            result.push((actor_id.clone(), actor.generation, row));
        }
    }
    Ok(result)
}

/// Visit the live Actor VMs in their stable runtime order without holding the
/// runtime map borrow while the callback runs.
pub fn for_each_actor(
    root_lua: &Lua,
    mut callback: impl FnMut(&str, &Lua, &WorldRef, &scheduler::SchedulerRef) -> Result<()>,
) -> Result<()> {
    let runtime = runtime_ref(root_lua)?;
    let actors = {
        let runtime = runtime.borrow();
        runtime
            .actor_order
            .iter()
            .filter_map(|id| {
                runtime
                    .actors
                    .get(id)
                    .map(|actor| (id.clone(), actor.clone()))
            })
            .collect::<Vec<_>>()
    };
    for (id, actor) in actors {
        let actor = actor.borrow();
        callback(&id, &actor.lua, &actor.world, &actor.scheduler)?;
    }
    Ok(())
}

/// Complete host-routed server replies inside the selected isolated Actor VM.
pub fn complete_remote_results(root_lua: &Lua, actor_id: &str, rows: &[Json]) -> Result<usize> {
    Ok(with_actor(root_lua, actor_id, |lua, world, _| {
        super::remotes::complete_server_results(lua, world, rows)
    })?
    .unwrap_or(0))
}

/// Install root-side Actor:SendMessage routing and allocate the per-session
/// actor pool. Each Actor VM later receives the same queue and table registry.
pub fn install(lua: &Lua, root_world: &WorldRef, shared_tables: SharedTableRegistry) -> Result<()> {
    if lua.app_data_ref::<RuntimeRef>().is_some() {
        return Err(error("Actor runtime is already installed"));
    }
    let queue = Rc::new(RefCell::new(MessageBus::default()));
    let comm_channels = CommChannelRegistry::default();
    lua.set_app_data(queue.clone());
    let runtime = Rc::new(RefCell::new(ActorRuntime {
        queue: queue.clone(),
        comm_channels: comm_channels.clone(),
        shared_tables: Some(shared_tables.clone()),
        ..ActorRuntime::default()
    }));
    lua.set_app_data(runtime);
    install_context_with_comm(lua, root_world, None, 0, shared_tables, queue, comm_channels)
}

/// Attach Actor methods to one Luau state. Root states can send; only the
/// matching isolated Actor can bind its own message topics.
pub fn install_context(
    lua: &Lua,
    world: &WorldRef,
    actor_id: Option<String>,
    shared_tables: SharedTableRegistry,
    queue: ActorQueueHandle,
) -> Result<()> {
    install_context_with_comm(
        lua,
        world,
        actor_id,
        0,
        shared_tables,
        queue,
        CommChannelRegistry::default(),
    )
}

fn install_context_with_comm(
    lua: &Lua,
    world: &WorldRef,
    actor_id: Option<String>,
    vm_id: u64,
    shared_tables: SharedTableRegistry,
    queue: ActorQueueHandle,
    comm_channels: CommChannelRegistry,
) -> Result<()> {
    lua.set_app_data(ActorContext {
        actor_id,
        vm_id,
        world: Rc::downgrade(world),
        queue,
        shared_tables,
        comm_channels,
        local_comm: Rc::new(RefCell::new(LocalCommState::default())),
    });
    world::register_method(world, "Actor", "SendMessage", send_message);
    world::register_method(world, "Actor", "BindToMessage", bind_to_message);
    world::register_method(
        world,
        "Actor",
        "BindToMessageParallel",
        bind_to_message_parallel,
    );
    world::register_method(world, "BindableEvent", "Fire", bindable_or_comm_fire);
    install_executor_globals(lua)?;
    Ok(())
}

fn world_from_lua(lua: &Lua) -> Result<WorldRef> {
    if let Some(world) = lua
        .app_data_ref::<ActorContext>()
        .and_then(|ctx| ctx.world.upgrade())
    {
        return Ok(world);
    }
    lua.app_data_ref::<Weak<RefCell<world::World>>>()
        .and_then(|weak| weak.upgrade())
        .ok_or_else(|| error("Actor world is unavailable"))
}

fn ensure_context_and_world(lua: &Lua) -> Result<(WorldRef, ActorContext)> {
    let world = world_from_lua(lua)?;
    if let Some(ctx) = lua.app_data_ref::<ActorContext>().map(|c| c.clone()) {
        return Ok((world, ctx));
    }
    let shared_tables = lua
        .app_data_ref::<SharedTableRegistry>()
        .map(|r| r.clone())
        .unwrap_or_default();
    install(lua, &world, shared_tables)?;
    let ctx = context(lua)?;
    Ok((world, ctx))
}

fn ensure_local_comm_instance(
    lua: &Lua,
    world: &WorldRef,
    ctx: &ActorContext,
    channel_id: u64,
) -> Result<Value> {
    if let Some(existing_id) = ctx.local_comm.borrow().by_channel.get(&channel_id).cloned() {
        if world.borrow().nodes.is_live(&existing_id) {
            return world::instance(lua, world, &existing_id);
        }
    }
    if !ctx.comm_channels.attach(channel_id, ctx.vm_id)? {
        return Err(error("CommChannel does not exist"));
    }
    let instance_id = match &ctx.actor_id {
        Some(actor_id) => format!("local:actor:{}:comm:{channel_id}", hex(actor_id.as_bytes())),
        None => format!("local:comm:{channel_id}"),
    };
    let node = world::Node {
        id: instance_id.clone(),
        class_name: "BindableEvent".to_owned(),
        name: "CommChannel".to_owned(),
        parent: None,
        destroyed: false,
        server_owned: false,
        received_creation_complete: false,
        attributes_known: true,
        collection_tags_known: true,
        projected: None,
        data: None,
    };
    world.borrow_mut().nodes.insert(instance_id.clone(), node);
    {
        let mut local = ctx.local_comm.borrow_mut();
        local.by_channel.insert(channel_id, instance_id.clone());
        local.by_instance.insert(instance_id.clone(), channel_id);
    }
    world::instance(lua, world, &instance_id)
}

fn bindable_or_comm_fire(
    lua: &Lua,
    world: &WorldRef,
    id: &str,
    args: MultiValue,
) -> Result<MultiValue> {
    let is_live_be = world
        .borrow()
        .nodes
        .get(id)
        .is_some_and(|node| node.class_name == "BindableEvent" && !node.destroyed);
    if !is_live_be {
        return Err(error("Fire requires a live BindableEvent"));
    }
    if args.len() > 256 {
        return Err(error("BindableEvent argument limit exceeded"));
    }
    let channel_id = lua
        .app_data_ref::<ActorContext>()
        .and_then(|ctx| ctx.local_comm.borrow().by_instance.get(id).copied());
    let Some(channel_id) = channel_id else {
        signals::fire(lua, world, id, "Event", args)?;
        return Ok(MultiValue::new());
    };
    if args.len() > MAX_ARGUMENTS {
        return Err(error("CommChannel event has too many arguments"));
    }
    let ctx = context(lua)?;
    let mut bytes = MAX_MESSAGE_BYTES;
    let mut items = MAX_MESSAGE_ITEMS;
    let mut ancestors = HashSet::new();
    let mut encoded = Vec::with_capacity(args.len());
    for value in args.iter() {
        encoded.push(encode_value(
            lua,
            world,
            &ctx,
            value,
            &mut bytes,
            &mut items,
            &mut ancestors,
            0,
        )?);
    }
    signals::fire(lua, world, id, "Event", args)?;
    let had_remote = ctx.comm_channels.publish(channel_id, ctx.vm_id, encoded)?;
    if ctx.actor_id.is_none() && had_remote {
        pump_comm_channels_from_root(lua, world)?;
    }
    Ok(MultiValue::new())
}

/// Install Marked sUNC Actor and CommChannel executor globals on `lua`.
/// Safe and zero-allocation at startup; attaches `ActorRuntime` lazily if called
/// in standalone `install_bindings` setups where `actors::install` was not run.
pub(super) fn install_executor_globals(lua: &Lua) -> Result<()> {
    let globals = lua.globals();

    let get_actors = lua.create_function(|lua, ()| {
        let world = world_from_lua(lua)?;
        let ids = {
            let w = world.borrow();
            let mut raw = w.nodes.class_ids_any(&["Actor"]);
            raw.retain(|id| w.nodes.is_live(id));
            raw
        };
        let out = lua.create_table_with_capacity(ids.len(), 0)?;
        for (index, id) in ids.iter().enumerate() {
            out.raw_set(index + 1, world::instance(lua, &world, id)?)?;
        }
        Ok(out)
    })?;
    super::closures::mark_executor_closure(lua, &get_actors)?;
    globals.set("getactors", get_actors)?;

    let run_on_actor_fn = lua.create_function(|lua, args: MultiValue| {
        run_on_actor_impl(lua, args)
    })?;
    super::closures::mark_executor_closure(lua, &run_on_actor_fn)?;
    globals.set("run_on_actor", run_on_actor_fn)?;

    let create_comm = lua.create_function(|lua, ()| {
        let (world, ctx) = ensure_context_and_world(lua)?;
        let id = ctx.comm_channels.allocate(ctx.vm_id)?;
        let handle = ensure_local_comm_instance(lua, &world, &ctx, id)?;
        Ok((id as i64, handle))
    })?;
    super::closures::mark_executor_closure(lua, &create_comm)?;
    globals.set("create_comm_channel", create_comm)?;

    let get_comm = lua.create_function(|lua, id_val: Value| {
        let channel_id = match id_val {
            Value::Integer(n) => {
                if n < 1 {
                    return Ok(Value::Nil);
                }
                n as u64
            }
            Value::Number(n) => {
                if n.is_nan() {
                    return Err(error("get_comm_channel expects a valid channel id"));
                }
                if !n.is_finite() || n.fract() != 0.0 || n < 1.0 || n > u64::MAX as f64 {
                    return Ok(Value::Nil);
                }
                n as u64
            }
            _ => return Err(error("get_comm_channel expects a numeric channel id")),
        };
        let (world, ctx) = ensure_context_and_world(lua)?;
        if !ctx.comm_channels.exists(channel_id) {
            return Ok(Value::Nil);
        }
        ensure_local_comm_instance(lua, &world, &ctx, channel_id)
    })?;
    super::closures::mark_executor_closure(lua, &get_comm)?;
    globals.set("get_comm_channel", get_comm)?;

    Ok(())
}

fn send_message(lua: &Lua, world: &WorldRef, actor: &str, args: MultiValue) -> Result<MultiValue> {
    if !world::is_a(world, actor, "Actor") {
        return Err(error("Actor:SendMessage requires an Actor"));
    }
    let topic = match args.get(0) {
        Some(Value::String(value)) => value.as_bytes().to_vec(),
        _ => return Err(error("Actor:SendMessage expects a string topic")),
    };
    if topic.len() > MAX_TOPIC_BYTES {
        return Err(error("Actor message topic exceeds 256 bytes"));
    }
    if args.len().saturating_sub(1) > MAX_ARGUMENTS {
        return Err(error("Actor message has too many arguments"));
    }
    let context = context(lua)?;
    let mut bytes = MAX_MESSAGE_BYTES;
    let mut items = MAX_MESSAGE_ITEMS;
    let mut ancestors = HashSet::new();
    let mut encoded = Vec::with_capacity(args.len().saturating_sub(1));
    for value in args.iter().skip(1) {
        encoded.push(encode_value(
            lua,
            world,
            &context,
            value,
            &mut bytes,
            &mut items,
            &mut ancestors,
            0,
        )?);
    }
    enqueue(&context.queue, actor, &topic, encoded)?;
    Ok(MultiValue::new())
}

fn bind_to_message(
    lua: &Lua,
    world: &WorldRef,
    actor: &str,
    args: MultiValue,
) -> Result<MultiValue> {
    let context = context(lua)?;
    if context.actor_id.as_deref() != Some(actor) {
        return Err(error(
            "Only a script inside this Actor can bind its messages",
        ));
    }
    let topic = match args.get(0) {
        Some(Value::String(value)) => value.as_bytes().to_vec(),
        _ => return Err(error("Actor:BindToMessage expects a string topic")),
    };
    if topic.len() > MAX_TOPIC_BYTES {
        return Err(error("Actor message topic exceeds 256 bytes"));
    }
    let callback = match args.get(1) {
        Some(Value::Function(callback)) => callback.clone(),
        _ => return Err(error("Actor:BindToMessage expects a callback function")),
    };
    if args.len() != 2 {
        return Err(error("Actor:BindToMessage expects topic and callback"));
    }
    let signal = signals::signal(lua, world, actor, &signal_key(&topic))?;
    let connector: Function = lua
        .load("return function(signal, callback) return signal:Connect(callback) end")
        .eval()?;
    let connection: Value = connector.call((signal, callback))?;
    let mut result = MultiValue::new();
    result.push_back(connection);
    Ok(result)
}

fn bind_to_message_parallel(
    _lua: &Lua,
    _world: &WorldRef,
    _actor: &str,
    _args: MultiValue,
) -> Result<MultiValue> {
    Err(error(
        "BindToMessageParallel requires a parallel Luau scheduler, which is unsupported",
    ))
}

fn signal_key(topic: &[u8]) -> String {
    let mut key = String::with_capacity("ActorMessage:".len() + topic.len() * 2);
    key.push_str("ActorMessage:");
    key.push_str(&hex(topic));
    key
}

fn enqueue(queue: &BusRef, target: &str, topic: &[u8], arguments: Vec<Json>) -> Result<()> {
    if topic.len() > MAX_TOPIC_BYTES || arguments.len() > MAX_ARGUMENTS {
        return Err(error("Actor message exceeds its topic or argument limit"));
    }
    let total = serde_json::to_vec(&arguments)
        .map_err(|e| error(e.to_string()))?
        .len();
    if total > MAX_MESSAGE_BYTES {
        return Err(error("Actor message exceeds 64 KiB"));
    }
    let mut queue = queue.borrow_mut();
    if queue.messages.len() >= MAX_MESSAGES {
        return Err(error("Actor message queue is full"));
    }
    queue.messages.push_back(Message {
        target: target.to_owned(),
        topic: topic.to_vec(),
        arguments,
        age: 0,
    });
    Ok(())
}

fn encode_value(
    lua: &Lua,
    ctx: &WorldRef,
    actor_ctx: &ActorContext,
    value: &Value,
    bytes_left: &mut usize,
    items_left: &mut usize,
    ancestors: &mut HashSet<usize>,
    depth: usize,
) -> Result<Json> {
    if depth > MAX_MESSAGE_DEPTH || *items_left == 0 {
        return Err(error("Actor message nesting or item limit exceeded"));
    }
    *items_left -= 1;
    match value {
        Value::Nil | Value::Boolean(_) | Value::Integer(_) | Value::Number(_) => {
            if let Value::Number(number) = value {
                if !number.is_finite() {
                    return Err(error("Actor message numbers must be finite"));
                }
            }
            values::to_json(lua, value)
        }
        Value::String(string) => {
            let raw = string.as_bytes();
            debit(bytes_left, raw.len())?;
            match std::str::from_utf8(&raw) {
                Ok(text) => Ok(Json::String(text.to_owned())),
                Err(_) => Ok(json!({"$bytes_hex": hex(&raw)})),
            }
        }
        Value::Buffer(buffer) => {
            let raw = buffer.to_vec();
            debit(bytes_left, raw.len())?;
            Ok(json!({"$buffer_hex":hex(&raw)}))
        }
        Value::Table(table) => {
            let identity = table.to_pointer() as usize;
            if !ancestors.insert(identity) {
                return Err(error("cyclic Actor message tables are unsupported"));
            }
            let mut entries = Vec::new();
            for pair in table.clone().pairs::<Value, Value>() {
                if entries.len() >= MAX_MESSAGE_ITEMS {
                    ancestors.remove(&identity);
                    return Err(error("Actor message table item limit exceeded"));
                }
                let (key, value) = pair?;
                let key_json = match key {
                    Value::String(key) => {
                        let raw = key.as_bytes();
                        debit(bytes_left, raw.len())?;
                        match std::str::from_utf8(&raw) {
                            Ok(text) => Json::String(text.to_owned()),
                            Err(_) => json!({"$bytes_hex":hex(&raw)}),
                        }
                    }
                    Value::Integer(key) => json!(key),
                    Value::Number(key) if key.is_finite() => json!(key),
                    _ => {
                        ancestors.remove(&identity);
                        return Err(error(
                            "Actor message table keys must be strings or finite numbers",
                        ));
                    }
                };
                entries.push(Json::Array(vec![
                    key_json,
                    encode_value(
                        lua,
                        ctx,
                        actor_ctx,
                        &value,
                        bytes_left,
                        items_left,
                        ancestors,
                        depth + 1,
                    )?,
                ]));
            }
            ancestors.remove(&identity);
            Ok(json!({"$remote_map":entries}))
        }
        Value::UserData(userdata) => {
            if let Some(id) = world::instance_id(value) {
                if !world::instance_belongs_to(value, ctx) {
                    return Err(error(
                        "Actor messages cannot copy an Instance from another VM",
                    ));
                }
                if let Some(&ch_id) = actor_ctx.local_comm.borrow().by_instance.get(&id) {
                    return Ok(json!({"$comm_channel": ch_id}));
                }
                return Ok(json!({"$ref":id}));
            }
            if let Some(reference) =
                shared_tables::capture_reference(value, &actor_ctx.shared_tables)?
            {
                return Ok(reference);
            }
            values::to_json(lua, &Value::UserData(userdata.clone()))
        }
        Value::Function(_) | Value::Thread(_) => {
            Err(error("Actor messages cannot copy functions or threads"))
        }
        _ => values::to_json(lua, value),
    }
}

fn debit(bytes: &mut usize, size: usize) -> Result<()> {
    *bytes = bytes
        .checked_sub(size)
        .ok_or_else(|| error("Actor message exceeds 64 KiB"))?;
    Ok(())
}

fn decode_value(
    lua: &Lua,
    world: &WorldRef,
    actor_ctx: &ActorContext,
    value: &Json,
) -> Result<Value> {
    if let Some(ch_id) = value.get("$comm_channel").and_then(Json::as_u64) {
        return ensure_local_comm_instance(lua, world, actor_ctx, ch_id);
    }
    if let Some(id) = value.get("$ref").and_then(Json::as_str) {
        return world::instance(lua, world, id);
    }
    if let Some(entries) = value.get("$remote_map").and_then(Json::as_array) {
        if entries.len() > MAX_MESSAGE_ITEMS {
            return Err(error("Actor message table item limit exceeded"));
        }
        let table = lua.create_table_with_capacity(0, entries.len())?;
        for pair in entries {
            let pair = pair
                .as_array()
                .filter(|pair| pair.len() == 2)
                .ok_or_else(|| error("invalid Actor message map entry"))?;
            let key = decode_value(lua, world, actor_ctx, &pair[0])?;
            if matches!(key, Value::Nil) {
                return Err(error("Actor message table key is nil"));
            }
            table.raw_set(key, decode_value(lua, world, actor_ctx, &pair[1])?)?;
        }
        return Ok(Value::Table(table));
    }
    values::from_json(lua, value)
}

fn refs_ready(value: &Json, world: &WorldRef, actor_ctx: &ActorContext) -> bool {
    if let Some(ch_id) = value.get("$comm_channel").and_then(Json::as_u64) {
        return actor_ctx.comm_channels.exists(ch_id);
    }
    if let Some(id) = value.get("$ref").and_then(Json::as_str) {
        return world
            .borrow()
            .nodes
            .get(id)
            .is_some_and(|node| !node.destroyed);
    }
    if let Some(id) = value.get("$shared_table_ref").and_then(Json::as_u64) {
        return actor_ctx.shared_tables.find(id).is_some();
    }
    match value {
        Json::Array(items) => items
            .iter()
            .all(|item| refs_ready(item, world, actor_ctx)),
        Json::Object(fields) => fields
            .values()
            .all(|item| refs_ready(item, world, actor_ctx)),
        _ => true,
    }
}

fn hex(bytes: &[u8]) -> String {
    const DIGITS: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        out.push(DIGITS[(byte >> 4) as usize] as char);
        out.push(DIGITS[(byte & 15) as usize] as char);
    }
    out
}

#[allow(dead_code)]
fn unhex(value: &str) -> Result<Vec<u8>> {
    if value.len() % 2 != 0 || value.len() > MAX_MESSAGE_BYTES * 2 {
        return Err(error("invalid Actor message byte string"));
    }
    value
        .as_bytes()
        .chunks_exact(2)
        .map(|pair| {
            let high = (pair[0] as char).to_digit(16);
            let low = (pair[1] as char).to_digit(16);
            match (high, low) {
                (Some(high), Some(low)) => Ok(((high << 4) | low) as u8),
                _ => Err(error("invalid Actor message byte string")),
            }
        })
        .collect()
}

#[allow(dead_code)]
fn actor_has_runnable_source(root_world: &WorldRef, actor_id: &str) -> bool {
    let world = root_world.borrow();
    runnable_actor_ids_in(&world).contains(actor_id)
}

#[allow(dead_code)]
fn actor_has_runnable_source_in(world: &world::World, actor_id: &str) -> bool {
    runnable_actor_ids_in(world).contains(actor_id)
}

fn cached_actor_ids_in_order<'a>(
    runtime: &'a mut ActorRuntime,
    root_world: &WorldRef,
    world: &world::World,
) -> &'a [String] {
    let node_count = world.nodes.len();
    let cache_matches = runtime.actor_topology_cache.as_ref().is_some_and(|cache| {
        cache.sequence == world.sequence
            && cache.actor_runnable_revision == world.actor_runnable_revision
            && cache.joint_topology_revision == world.joint_topology_revision
            && cache.node_count == node_count
            && cache
                .world
                .upgrade()
                .is_some_and(|cached| Rc::ptr_eq(&cached, root_world))
    });
    if !cache_matches {
        #[cfg(test)]
        {
            runtime.topology_scan_count = runtime.topology_scan_count.saturating_add(1);
        }
        let actor_ids_in_order = if world.nodes.first_live_id_of_class("Actor").is_none()
            && world.nodes.class_ids("Actor").is_empty()
        {
            Vec::new()
        } else {
            let raw = world.nodes.class_ids("Actor");
            if raw.len() <= 1 {
                raw
            } else {
                world
                    .header_order()
                    .filter(|id| world.nodes.class_name(id) == Some("Actor"))
                    .map(str::to_owned)
                    .collect()
            }
        };
        runtime.actor_topology_cache = Some(ActorTopologyCache {
            world: Rc::downgrade(root_world),
            sequence: world.sequence,
            actor_runnable_revision: world.actor_runnable_revision,
            joint_topology_revision: world.joint_topology_revision,
            node_count,
            actor_ids_in_order,
        });
    }
    &runtime
        .actor_topology_cache
        .as_ref()
        .unwrap()
        .actor_ids_in_order
}

fn cached_runnable_actor_ids<'a>(
    runtime: &'a mut ActorRuntime,
    root_world: &WorldRef,
    world: &world::World,
) -> &'a HashSet<String> {
    let node_count = world.nodes.len();
    let cache_matches = runtime.runnable_source_cache.as_ref().is_some_and(|cache| {
        cache.revision == world.actor_runnable_revision
            && cache.node_count == node_count
            && cache
                .world
                .upgrade()
                .is_some_and(|cached| Rc::ptr_eq(&cached, root_world))
    });
    if !cache_matches {
        let actor_ids = runnable_actor_ids_in(world);
        runtime.runnable_source_cache = Some(RunnableSourceCache {
            world: Rc::downgrade(root_world),
            revision: world.actor_runnable_revision,
            node_count,
            actor_ids,
        });
        #[cfg(test)]
        {
            runtime.runnable_source_scan_count = runtime.runnable_source_scan_count.saturating_add(1);
        }
    }
    &runtime.runnable_source_cache.as_ref().unwrap().actor_ids
}

fn runnable_actor_ids_in(world: &world::World) -> HashSet<String> {
    if world
        .snapshot
        .get("initial_replication_complete")
        .and_then(Json::as_bool)
        == Some(false)
        || world.nodes.first_live_id_of_class("Actor").is_none()
    {
        return HashSet::new();
    }
    let catalog = world
        .snapshot
        .get("script_sources")
        .and_then(Json::as_object);
    let catalog_has_code = |entry: &Json| {
        entry.get("source").and_then(Json::as_str).is_some()
            || entry
                .get("bytecode_hex")
                .and_then(Json::as_str)
                .is_some_and(|hex| !hex.is_empty())
    };
    let mut runnable = HashSet::new();
    let script_ids = world.nodes.class_ids_any(&["LocalScript", "Script"]);
    for script_id in script_ids {
        let parent_cursor = world.nodes.with_node(&script_id, |node| {
            if node.destroyed
                || !matches!(node.class_name.as_str(), "LocalScript" | "Script")
                || world::node_property(node, "Disabled").and_then(|v| v.as_bool()) == Some(true)
                || world::node_property(node, "Enabled").and_then(|v| v.as_bool()) == Some(false)
            {
                return None;
            }
            if node.class_name == "Script" {
                let run_context = world::node_property(node, "RunContext");
                let client_run_context = run_context.as_ref().and_then(|value| {
                    value.as_i64().or_else(|| {
                        value
                            .get("$enum")
                            .and_then(|item| item.get("value"))
                            .and_then(Json::as_i64)
                    })
                }) == Some(2);
                if !client_run_context {
                    return None;
                }
            }
            let received_has_source = world::node_property(node, "Source").is_some_and(|value| {
                value.as_str().is_some_and(|s| !s.is_empty())
                    || value
                        .get("$bytes_hex")
                        .and_then(Json::as_str)
                        .is_some_and(|hex| !hex.is_empty())
            });
            let has_source = node
                .local_overrides
                .get("Source")
                .and_then(Json::as_str)
                .is_some()
                || (!node.server_owned
                    && node
                        .properties
                        .get("Source")
                        .and_then(Json::as_str)
                        .is_some())
                || received_has_source
                || catalog.is_some_and(|entries| {
                    entries.get(&node.id).is_some_and(catalog_has_code)
                        || node
                            .projected
                            .as_ref()
                            .and_then(|p| entries.get(p.id()))
                            .is_some_and(catalog_has_code)
                });
            if !has_source {
                return None;
            }
            node.parent.clone()
        });
        let Some(mut cursor) = parent_cursor.flatten().map(Some) else {
            continue;
        };
        let mut nearest_actor = None;
        for _ in 0..=world.nodes.len() {
            let Some(parent_id) = cursor else { break };
            let Some(parent_class) = world.nodes.class_name(&parent_id) else {
                break;
            };
            if parent_class == "Actor" && world.nodes.is_live(&parent_id) {
                nearest_actor = Some(parent_id);
                break;
            }
            cursor = world.nodes.parent(&parent_id).flatten();
        }
        if let Some(actor_id) = nearest_actor {
            runnable.insert(actor_id);
        }
    }
    runnable
}

impl ActorVm {
    fn new(
        actor_id: &str,
        generation: u64,
        root_world: &WorldRef,
        pool: SharedTableRegistry,
        queue: BusRef,
        comm_channels: CommChannelRegistry,
        memory_limit: usize,
    ) -> Result<Self> {
        let lua = Lua::new();
        lua.set_memory_limit(memory_limit.max(1))?;
        let initial_cursor = root_mutation_count(root_world);
        let world = Rc::new(RefCell::new(root_world.borrow().fork_for_actor(actor_id)));
        let scheduler = Rc::new(RefCell::new(scheduler::Scheduler::new()));
        scheduler::install(&lua, &scheduler)?;
        super::install_bindings(&lua, &world)?;
        // install_bindings installs all engine APIs. The shared-table pool is
        // replaced with the session's registry before any Actor script starts.
        shared_tables::install(&lua, &world, pool.clone())?;
        install_context_with_comm(
            &lua,
            &world,
            Some(actor_id.to_owned()),
            generation,
            pool,
            queue,
            comm_channels,
        )?;
        super::lifecycle::set_actor_id(&lua, Some(actor_id.to_owned()))?;
        let has_connections_fn: Function = lua
            .load("return function(signal) return #signal:GetConnections() > 0 end")
            .eval()?;
        let started = Instant::now();
        Ok(Self {
            id: actor_id.to_owned(),
            script_catalog_generation: None,
            generation,
            lua,
            has_connections_fn,
            world,
            scheduler,
            jobs: HashMap::new(),
            next_job: 1,
            started,
            last_step: started,
            last_synced_root_mutation_cursor: initial_cursor,
            output: String::new(),
            task_errors: Vec::new(),
        })
    }

    fn start_source(&mut self, name: &str, source: &str, timeout: Duration) -> Result<u64> {
        if source.len() > 100 * 1024 * 1024 {
            return Err(error("Actor script source exceeds 100 MiB"));
        }
        let function = integrity::load_source(&self.lua, name, source)?;
        let budget = scheduler::TaskPolicy::new(
            timeout
                .min(Duration::from_millis(5))
                .max(Duration::from_millis(1)),
            timeout.max(Duration::from_millis(1)),
            true,
        )?;
        let thread =
            scheduler::enqueue_with_policy(&self.lua, function, MultiValue::new(), budget)?;
        let id = self.next_job;
        self.next_job = self
            .next_job
            .checked_add(1)
            .ok_or_else(|| error("Actor script job id exhausted"))?;
        self.jobs.insert(
            id,
            ScriptJob {
                id,
                thread: Some(thread),
                state: "running".to_owned(),
                error: None,
                timed_out: false,
            },
        );
        Ok(id)
    }

    fn has_message_listener(&self, topic: &[u8]) -> Result<bool> {
        let signal = signals::signal(&self.lua, &self.world, &self.id, &signal_key(topic))?;
        self.has_connections_fn.call(signal)
    }

    fn receive(&mut self, message: &Message) -> Result<bool> {
        let actor_ctx = context(&self.lua)?;
        if !message
            .arguments
            .iter()
            .all(|value| refs_ready(value, &self.world, &actor_ctx))
        {
            return Ok(false);
        }
        if !self.has_message_listener(&message.topic)? {
            return Ok(false);
        }
        let mut args = MultiValue::new();
        for value in &message.arguments {
            args.push_back(decode_value(&self.lua, &self.world, &actor_ctx, value)?);
        }
        signals::fire(
            &self.lua,
            &self.world,
            &self.id,
            &signal_key(&message.topic),
            args,
        )?;
        Ok(true)
    }

    fn advance(&mut self, budget: Duration) -> Result<Json> {
        let now = Instant::now();
        let elapsed = now.duration_since(self.last_step).as_secs_f64();
        self.last_step = now;
        super::services::tick(&self.lua, &self.world)?;
        super::service_requests::tick(&self.lua, &self.world)?;
        super::input::step(&self.lua, &self.world, now, self.started)?;
        let generation = self.world.borrow().script_catalog_generation.clone();
        if !self.script_catalog_generation.as_ref().is_some_and(|previous| std::sync::Arc::ptr_eq(previous, &generation)) {
            let catalog = self.world.borrow().snapshot.get("script_sources").cloned()
                .unwrap_or_else(|| Json::Object(Map::new()));
            super::lifecycle::update_sources(&self.lua, &json!({"script_sources":catalog}))?;
            self.script_catalog_generation = Some(generation);
        }
        let script_runtime = super::lifecycle::reconcile(&self.lua, &self.world)?;
        super::remotes::cleanup_destroyed_instances(&self.lua, &self.world)?;
        super::remotes::dispatch_client_invocations(&self.lua, &self.world)?;
        let report = super::frame_phases::step(
            &self.lua, &self.world, &self.scheduler, self.started, elapsed, budget,
        )?;
        super::host_io_bindings::pump(&self.lua)?;
        super::services::tick(&self.lua, &self.world)?;
        self.task_errors.extend(report.errors);
        if self.task_errors.len() > 64 {
            let remove = self.task_errors.len() - 64;
            self.task_errors.drain(0..remove);
        }
        let mut completed = Vec::new();
        for job in self.jobs.values_mut() {
            let Some(thread) = &job.thread else { continue };
            if let Some(outcome) = scheduler::take_outcome(&self.scheduler, thread) {
                match outcome {
                    scheduler::TaskOutcome::Completed(_) => job.state = "completed".to_owned(),
                    scheduler::TaskOutcome::Error(reason) => {
                        job.state = "failed".to_owned();
                        job.error = Some(reason);
                    }
                    scheduler::TaskOutcome::TimedOut(reason) => {
                        job.state = "failed".to_owned();
                        job.error = Some(reason);
                        job.timed_out = true;
                    }
                    scheduler::TaskOutcome::Cancelled => job.state = "cancelled".to_owned(),
                    scheduler::TaskOutcome::Yielded(_) => continue,
                }
                completed.push(job.id);
                job.thread = None;
            }
        }
        let errors = std::mem::take(&mut self.task_errors);
        let mut output = String::new();
        for (kind, line) in super::source_helpers::drain_console(&self.lua) {
            let prefix = if kind == "warn" { "WARN: " } else { "" };
            if output
                .len()
                .saturating_add(prefix.len())
                .saturating_add(line.len())
                > 64 * 1024
            {
                break;
            }
            output.push_str(prefix);
            output.push_str(&line);
            output.push('\n');
        }
        self.output.push_str(&output);
        if self.output.len() > 64 * 1024 {
            self.output.truncate(64 * 1024);
        }
        let statuses = self
            .jobs
            .values()
            .map(|job| {
                let mut row = json!({"job_id":job.id,"state":job.state,"timed_out":job.timed_out});
                if let Some(error) = &job.error {
                    row["error"] = json!(error);
                }
                row
            })
            .collect::<Vec<_>>();
        let state = if self.jobs.values().any(|job| job.state == "running") {
            "running"
        } else if self.jobs.values().any(|job| job.state == "failed") {
            "failed"
        } else if self.jobs.values().any(|job| job.state == "completed") {
            "completed"
        } else {
            "ready"
        };
        let effects = Json::Object(std::mem::take(&mut self.world.borrow_mut().effects));
        let mutations = effects
            .get("mutations")
            .cloned()
            .unwrap_or_else(|| Json::Array(Vec::new()));
        let mut status = json!({
            "actor_id":self.id,
            "runtime_instance_generation":self.generation,
            "vm_instantiated":true,
            "state":state,
            "pending_tasks":report.ready+report.sleeping+report.waiting,
            "resumed_tasks":report.resumed,
            "completed_tasks":completed,
            "task_errors":errors,
            "scripts":statuses,
            "script_runtime":script_runtime,
            "mutations":mutations,
            "output":output,
            "world_effects":effects,
            "vm_memory_bytes":self.lua.used_memory()
        });
        let (thread_integrity, protected_integrity) = integrity::report(&self.lua)?;
        status["runtime_thread_integrity"] = thread_integrity;
        status["runtime_protected_integrity"] = protected_integrity;
        if let Some(object) = effects.as_object() {
            for key in [
                "movement_intents",
                "remote_server_events",
                "remote_server_calls",
                "remote_client_replies",
                "active_remote_server_requests",
                "animation_intents",
                "text_service_requests",
                "chat_requests",
            ] {
                if let Some(value) = object.get(key) {
                    status[key] = value.clone();
                }
            }
        }
        Ok(status)
    }
}

impl Drop for ActorVm {
    fn drop(&mut self) {
        if let Ok(ctx) = context(&self.lua) {
            ctx.comm_channels.unsubscribe_vm(self.generation);
        }
        super::host_io_bindings::close(&self.lua);
    }
}

fn root_mutation_count(root_world: &WorldRef) -> usize {
    root_world
        .borrow()
        .effects
        .get("mutations")
        .and_then(Json::as_array)
        .map_or(0, Vec::len)
}

fn sync_actor_from_root(actor_vm: &Rc<RefCell<ActorVm>>, root_world: &WorldRef) -> Result<()> {
    let current_len = root_mutation_count(root_world);
    let last_cursor = actor_vm.borrow().last_synced_root_mutation_cursor;
    let start = if current_len < last_cursor {
        0
    } else {
        last_cursor
    };
    let journal = if start < current_len {
        root_world
            .borrow()
            .effects
            .get("mutations")
            .and_then(Json::as_array)
            .map(|rows| rows[start..current_len].to_vec())
            .unwrap_or_default()
    } else {
        Vec::new()
    };
    {
        let actor = actor_vm.borrow();
        super::actor_shadow::sync_peer(&actor.lua, &actor.world, root_world, &journal)?;
    }
    actor_vm.borrow_mut().last_synced_root_mutation_cursor = current_len;
    Ok(())
}

fn merge_actor_world_effects(
    root_lua: &Lua,
    root_world: &WorldRef,
    runtime: &RuntimeRef,
    actor_id: &str,
    actor_vm: &Rc<RefCell<ActorVm>>,
) -> Result<()> {
    let (actor_world, effects) = {
        let actor = actor_vm.borrow();
        let effects = std::mem::take(&mut actor.world.borrow_mut().effects);
        (actor.world.clone(), effects)
    };
    let has_movement = effects
        .get("movement_intents")
        .and_then(Json::as_array)
        .is_some_and(|rows| !rows.is_empty());
    let journal = effects
        .get("mutations")
        .and_then(Json::as_array)
        .cloned()
        .unwrap_or_default();
    if journal.is_empty() && !has_movement {
        return Ok(());
    }
    let mut movement_trace = super::actor_shadow::MergeReport::default();
    movement_trace
        .mutation_cursors
        .push(root_mutation_count(root_world));
    if !journal.is_empty() {
        let root_cursor = root_mutation_count(root_world);
        if let Ok(report) = super::actor_shadow::merge_actor_journal_traced(
            root_lua,
            root_world,
            &actor_world,
            actor_id,
            &journal,
            has_movement,
        ) {
            movement_trace = report;
            let new_root_len = root_mutation_count(root_world);
            actor_vm.borrow_mut().last_synced_root_mutation_cursor = new_root_len;
            let peers = {
                let guard = runtime.borrow();
                guard
                    .actor_order
                    .iter()
                    .filter(|peer_id| peer_id.as_str() != actor_id)
                    .filter_map(|peer_id| guard.actors.get(peer_id).cloned())
                    .collect::<Vec<_>>()
            };
            if !peers.is_empty() {
                let committed = root_world
                    .borrow()
                    .effects
                    .get("mutations")
                    .and_then(Json::as_array)
                    .map(|rows| rows[root_cursor..new_root_len].to_vec())
                    .unwrap_or_default();
                for peer in peers {
                    {
                        let peer_ref = peer.borrow();
                        super::actor_shadow::sync_peer(
                            &peer_ref.lua,
                            &peer_ref.world,
                            root_world,
                            &committed,
                        )?;
                    }
                    peer.borrow_mut().last_synced_root_mutation_cursor = new_root_len;
                }
            }
        }
    }
    if has_movement {
        let mut status = json!({
            "actor_id": actor_id,
            "mutations": journal,
        });
        if let Some(intents) = effects.get("movement_intents") {
            status["movement_intents"] = intents.clone();
        }
        let _ = super::actor_movement::forward(
            root_lua,
            root_world,
            actor_id,
            &status,
            &movement_trace,
        );
    }
    Ok(())
}

fn drain_comm_channels_for_vm(lua: &Lua, world: &WorldRef) -> Result<usize> {
    let Some(ctx) = lua.app_data_ref::<ActorContext>().map(|c| c.clone()) else {
        return Ok(0);
    };
    if !ctx.comm_channels.has_pending_for(ctx.vm_id) {
        return Ok(0);
    }
    let messages = ctx.comm_channels.drain_for(ctx.vm_id);
    let mut delivered = 0usize;
    for (channel_id, raw_args) in messages {
        if !raw_args
            .iter()
            .all(|v| refs_ready(v, world, &ctx))
        {
            continue;
        }
        let instance_val = ensure_local_comm_instance(lua, world, &ctx, channel_id)?;
        let Some(be_id) = world::instance_id(&instance_val) else {
            continue;
        };
        let mut decoded = MultiValue::with_capacity(raw_args.len());
        for item in &raw_args {
            decoded.push_back(decode_value(lua, world, &ctx, item)?);
        }
        signals::fire(lua, world, &be_id, "Event", decoded)?;
        delivered += 1;
    }
    Ok(delivered)
}

fn pump_comm_channels_from_root(root_lua: &Lua, root_world: &WorldRef) -> Result<()> {
    let Some(runtime) = root_lua.app_data_ref::<RuntimeRef>().map(|r| r.clone()) else {
        drain_comm_channels_for_vm(root_lua, root_world)?;
        return Ok(());
    };
    {
        let mut guard = runtime.borrow_mut();
        if guard.pumping_comm {
            return Ok(());
        }
        guard.pumping_comm = true;
    }
    let result = (|| -> Result<()> {
        for _ in 0..MAX_COMM_SYNC_ROUNDS {
            let actors_with_pending = {
                let guard = runtime.borrow();
                if !guard.comm_channels.has_any_pending() {
                    break;
                }
                guard
                    .actor_order
                    .iter()
                    .filter_map(|id| {
                        let vm = guard.actors.get(id)?;
                        let gen = vm.borrow().generation;
                        guard
                            .comm_channels
                            .has_pending_for(gen)
                            .then(|| (id.clone(), vm.clone()))
                    })
                    .collect::<Vec<_>>()
            };
            let mut progressed = false;
            for (actor_id, actor_vm) in actors_with_pending {
                if !root_world.borrow().nodes.is_live(&actor_id) {
                    continue;
                }
                sync_actor_from_root(&actor_vm, root_world)?;
                {
                    let state = runtime.borrow();
                    let actor_ref = actor_vm.borrow();
                    set_actor_memory_allowance(root_lua, &state, &actor_id, &actor_ref)?;
                }
                let delivered = {
                    let actor_ref = actor_vm.borrow();
                    let n = drain_comm_channels_for_vm(&actor_ref.lua, &actor_ref.world)?;
                    if n > 0 {
                        let report = scheduler::step(
                            &actor_ref.lua,
                            &actor_ref.scheduler,
                            Instant::now(),
                            Duration::from_millis(25),
                        );
                        drop(actor_ref);
                        if !report.errors.is_empty() {
                            let mut actor_mut = actor_vm.borrow_mut();
                            actor_mut.task_errors.extend(report.errors);
                            if actor_mut.task_errors.len() > 64 {
                                let remove = actor_mut.task_errors.len() - 64;
                                actor_mut.task_errors.drain(0..remove);
                            }
                        }
                    }
                    n
                };
                if delivered > 0 {
                    progressed = true;
                    merge_actor_world_effects(
                        root_lua,
                        root_world,
                        &runtime,
                        &actor_id,
                        &actor_vm,
                    )?;
                }
            }
            if drain_comm_channels_for_vm(root_lua, root_world)? > 0 {
                progressed = true;
            }
            if !progressed {
                break;
            }
        }
        Ok(())
    })();
    runtime.borrow_mut().pumping_comm = false;
    result
}

fn run_on_actor_impl(lua: &Lua, args: MultiValue) -> Result<MultiValue> {
    if args.len() < 2 {
        return Err(error("run_on_actor expects an Actor Instance and script source"));
    }
    if args.len().saturating_sub(2) > MAX_ARGUMENTS {
        return Err(error("run_on_actor has too many arguments"));
    }
    let (world, caller_ctx) = ensure_context_and_world(lua)?;
    let actor_val = args.get(0).cloned().unwrap_or(Value::Nil);
    if !world::instance_belongs_to(&actor_val, &world) {
        return Err(error("run_on_actor expects an Actor Instance from this world"));
    }
    let target_actor_id = world::instance_id(&actor_val)
        .ok_or_else(|| error("run_on_actor expects an Actor Instance"))?;
    if !world.borrow().nodes.is_live(&target_actor_id)
        || !world::is_a(&world, &target_actor_id, "Actor")
    {
        return Err(error("run_on_actor requires a live Actor Instance"));
    }
    let source_bytes = match args.get(1) {
        Some(Value::String(s)) => s.as_bytes().to_vec(),
        _ => return Err(error("run_on_actor expects a string script chunk")),
    };
    if source_bytes.len() > 100 * 1024 * 1024 {
        return Err(error("Actor script source exceeds 100 MiB"));
    }

    let mut bytes = MAX_MESSAGE_BYTES;
    let mut items = MAX_MESSAGE_ITEMS;
    let mut ancestors = HashSet::new();
    let mut encoded_args = Vec::with_capacity(args.len().saturating_sub(2));
    for extra in args.iter().skip(2) {
        encoded_args.push(encode_value(
            lua,
            &world,
            &caller_ctx,
            extra,
            &mut bytes,
            &mut items,
            &mut ancestors,
            0,
        )?);
    }

    if let Some(current_actor) = &caller_ctx.actor_id {
        if current_actor != &target_actor_id {
            return Err(error(
                "run_on_actor across sibling Actor VMs must be invoked from the root VM",
            ));
        }
        let function = integrity::load_source_bytes(lua, "=run_on_actor", &source_bytes)?;
        super::closures::mark_executor_closure(lua, &function)?;
        let env = super::source_helpers::executor_job_environment(lua)?;
        if !function.set_environment(env)? {
            return Err(error("could not set Actor chunk environment"));
        }
        let mut decoded_args = MultiValue::with_capacity(encoded_args.len());
        for item in &encoded_args {
            decoded_args.push_back(decode_value(lua, &world, &caller_ctx, item)?);
        }
        return function.call::<MultiValue>(decoded_args);
    }

    let runtime = runtime_ref(lua)?;
    let existed_before = runtime.borrow().actors.contains_key(&target_actor_id);
    let actor_vm = ensure_actor_inner(
        lua,
        &runtime,
        &world,
        &caller_ctx.shared_tables,
        &target_actor_id,
    )?;
    if existed_before {
        sync_actor_from_root(&actor_vm, &world)?;
    }
    {
        let state = runtime.borrow();
        let actor_ref = actor_vm.borrow();
        set_actor_memory_allowance(lua, &state, &target_actor_id, &actor_ref)?;
    }

    let (outcome, encoded_return) = {
        let actor_ref = actor_vm.borrow();
        let actor_ctx = context(&actor_ref.lua)?;
        let function = integrity::load_source_bytes(&actor_ref.lua, "=run_on_actor", &source_bytes)?;
        super::closures::mark_executor_closure(&actor_ref.lua, &function)?;
        let env = super::source_helpers::executor_job_environment(&actor_ref.lua)?;
        if !function.set_environment(env.clone())? {
            return Err(error("could not set Actor chunk environment"));
        }
        let mut decoded_args = MultiValue::with_capacity(encoded_args.len());
        for item in &encoded_args {
            decoded_args.push_back(decode_value(&actor_ref.lua, &actor_ref.world, &actor_ctx, item)?);
        }
        let policy = scheduler::TaskPolicy::new(
            Duration::from_millis(50),
            Duration::from_millis(2000),
            true,
        )?;
        let thread = scheduler::enqueue_with_policy(
            &actor_ref.lua,
            function,
            decoded_args,
            policy,
        )?;
        super::source_helpers::set_thread_environment(&actor_ref.lua, &thread, env)?;
        let _report = scheduler::step(
            &actor_ref.lua,
            &actor_ref.scheduler,
            Instant::now(),
            Duration::from_millis(50),
        );
        let outcome = scheduler::take_outcome(&actor_ref.scheduler, &thread);
        let encoded_return = if let Some(scheduler::TaskOutcome::Completed(ref tuple)) = outcome {
            if tuple.is_empty() {
                Some(Vec::new())
            } else {
                let mut ret_bytes = MAX_MESSAGE_BYTES;
                let mut ret_items = MAX_MESSAGE_ITEMS;
                let mut ret_ancestors = HashSet::new();
                tuple
                    .iter()
                    .map(|val| {
                        encode_value(
                            &actor_ref.lua,
                            &actor_ref.world,
                            &actor_ctx,
                            val,
                            &mut ret_bytes,
                            &mut ret_items,
                            &mut ret_ancestors,
                            0,
                        )
                    })
                    .collect::<Result<Vec<_>>>()
                    .ok()
            }
        } else {
            None
        };
        (outcome.map(|o| (o, None)).unwrap_or_else(|| (scheduler::TaskOutcome::Yielded(MultiValue::new()), Some(thread))), encoded_return)
    };

    if let (_, Some(yielded_thread)) = outcome {
        let mut actor_mut = actor_vm.borrow_mut();
        let job_id = actor_mut.next_job;
        actor_mut.next_job = actor_mut
            .next_job
            .checked_add(1)
            .ok_or_else(|| error("Actor script job id exhausted"))?;
        actor_mut.jobs.insert(
            job_id,
            ScriptJob {
                id: job_id,
                thread: Some(yielded_thread),
                state: "running".to_owned(),
                error: None,
                timed_out: false,
            },
        );
    }

    merge_actor_world_effects(lua, &world, &runtime, &target_actor_id, &actor_vm)?;
    pump_comm_channels_from_root(lua, &world)?;

    match outcome.0 {
        scheduler::TaskOutcome::Error(err_msg) | scheduler::TaskOutcome::TimedOut(err_msg) => {
            Err(error(err_msg))
        }
        scheduler::TaskOutcome::Cancelled => Err(error("Actor task was cancelled")),
        scheduler::TaskOutcome::Completed(_) => {
            let mut out = MultiValue::new();
            if let Some(items) = encoded_return {
                for item in &items {
                    if refs_ready(item, &world, &caller_ctx) {
                        out.push_back(decode_value(lua, &world, &caller_ctx, item)?);
                    } else {
                        out.push_back(Value::Nil);
                    }
                }
            }
            Ok(out)
        }
        scheduler::TaskOutcome::Yielded(_) => Ok(MultiValue::new()),
    }
}

/// Start source in an already-created isolated Actor VM. The local source
/// lifecycle calls this only for scripts below that Actor in the instance tree.
pub fn start_source(
    root_lua: &Lua,
    root_world: &WorldRef,
    shared_tables: &SharedTableRegistry,
    actor_id: &str,
    script_name: &str,
    source: &str,
    timeout: Duration,
) -> Result<u64> {
    let runtime = runtime_ref(root_lua)?;
    let actor = ensure_actor_inner(root_lua, &runtime, root_world, shared_tables, actor_id)?;
    {
        let state = runtime.borrow();
        let actor_ref = actor.borrow();
        set_actor_memory_allowance(root_lua, &state, actor_id, &actor_ref)?;
    }
    let id = actor
        .borrow_mut()
        .start_source(script_name, source, timeout)?;
    Ok(id)
}

pub fn ensure_actor(
    root_lua: &Lua,
    root_world: &WorldRef,
    shared_tables: &SharedTableRegistry,
    actor_id: &str,
) -> Result<()> {
    let runtime = runtime_ref(root_lua)?;
    ensure_actor_inner(root_lua, &runtime, root_world, shared_tables, actor_id).map(|_| ())
}

/// Set the aggregate memory budget for the root state plus all Actor states.
/// Session code should use this alongside its root-state allocator cap. Actor
/// VMs receive only the currently available remainder before compilation or a
/// scheduler resume, so idle Actor states do not each receive the full cap.
pub fn set_memory_limit(root_lua: &Lua, bytes: usize) -> Result<()> {
    if bytes == 0 {
        return Err(error("Actor runtime memory limit must be positive"));
    }
    let runtime = runtime_ref(root_lua)?;
    let mut state = runtime.borrow_mut();
    let previous_limit = state.memory_limit;
    state.memory_limit = Some(bytes);
    let used = root_lua
        .used_memory()
        .saturating_add(actor_memory_used(&state));
    if used > bytes {
        state.memory_limit = previous_limit;
        return Err(error(
            "current Lua states exceed the aggregate memory limit",
        ));
    }
    Ok(())
}

pub(super) fn has_live_vms(root_lua: &Lua) -> bool {
    runtime_ref(root_lua).is_ok_and(|runtime| !runtime.borrow().actors.is_empty())
}

/// Total bytes currently used by isolated Actor Lua states.
pub fn memory_used(root_lua: &Lua) -> usize {
    runtime_ref(root_lua)
        .map(|runtime| actor_memory_used(&runtime.borrow()))
        .unwrap_or(0)
}

fn actor_memory_used(runtime: &ActorRuntime) -> usize {
    runtime
        .actors
        .values()
        .map(|actor| actor.borrow().lua.used_memory())
        .fold(0usize, usize::saturating_add)
}

fn available_actor_memory(root_lua: &Lua, runtime: &ActorRuntime, exclude: Option<&str>) -> usize {
    let Some(limit) = runtime.memory_limit else {
        return ACTOR_MEMORY_BYTES;
    };
    let others = runtime
        .actors
        .iter()
        .filter(|(id, _)| exclude != Some(id.as_str()))
        .map(|(_, actor)| actor.borrow().lua.used_memory())
        .fold(0usize, usize::saturating_add);
    limit
        .saturating_sub(root_lua.used_memory())
        .saturating_sub(others)
}

fn set_actor_memory_allowance(
    root_lua: &Lua,
    runtime: &ActorRuntime,
    actor_id: &str,
    actor: &ActorVm,
) -> Result<()> {
    let used = actor.lua.used_memory();
    let allowance = available_actor_memory(root_lua, runtime, Some(actor_id));
    if allowance < used {
        return Err(error(
            "Actor runtime reached its aggregate Lua memory limit",
        ));
    }
    actor.lua.set_memory_limit(allowance.max(1))?;
    Ok(())
}

fn ensure_actor_inner(
    root_lua: &Lua,
    runtime: &RuntimeRef,
    root_world: &WorldRef,
    shared_tables: &SharedTableRegistry,
    actor_id: &str,
) -> Result<Rc<RefCell<ActorVm>>> {
    if !world::is_a(root_world, actor_id, "Actor") {
        return Err(error("Actor VM requires a live Actor instance"));
    }
    if let Some(actor) = runtime.borrow().actors.get(actor_id).cloned() {
        return Ok(actor);
    }
    if runtime.borrow().actors.len() >= MAX_ACTORS {
        return Err(error("Actor VM limit exceeded"));
    }
    let (queue, comm_channels) = {
        let guard = runtime.borrow();
        (guard.queue.clone(), guard.comm_channels.clone())
    };
    let memory_limit = available_actor_memory(root_lua, &runtime.borrow(), None);
    if memory_limit == 0 {
        return Err(error(
            "Actor runtime reached its aggregate Lua memory limit",
        ));
    }
    let generation = {
        let mut state = runtime.borrow_mut();
        let generation = state
            .next_actor_generation
            .checked_add(1)
            .ok_or_else(|| error("Actor VM generation counter exhausted"))?;
        state.next_actor_generation = generation;
        generation
    };
    let actor = Rc::new(RefCell::new(ActorVm::new(
        actor_id,
        generation,
        root_world,
        shared_tables.clone(),
        queue,
        comm_channels,
        memory_limit,
    )?));
    let mut runtime = runtime.borrow_mut();
    runtime.actor_order.push(actor_id.to_owned());
    runtime.actors.insert(actor_id.to_owned(), actor.clone());
    Ok(actor)
}

pub fn queue_handle(root_lua: &Lua) -> Result<ActorQueueHandle> {
    Ok(runtime_ref(root_lua)?.borrow().queue.clone())
}

/// Reconcile Actor instances, deliver ready messages, then step each isolated
/// VM serially within `budget`. No OS threads or fake parallel callbacks.
pub fn step(
    root_lua: &Lua,
    root_world: &WorldRef,
    shared_tables: &SharedTableRegistry,
    budget: Duration,
) -> Result<Json> {
    step_with_received(root_lua, root_world, shared_tables, budget, &[])
}

pub(super) fn step_with_received(
    root_lua: &Lua,
    root_world: &WorldRef,
    shared_tables: &SharedTableRegistry,
    budget: Duration,
    received_changes: &[&Json],
) -> Result<Json> {
    let runtime = runtime_ref(root_lua)?;
    {
        let world = root_world.borrow();
        let mut guard = runtime.borrow_mut();
        let has_any_live_actor = cached_actor_ids_in_order(&mut guard, root_world, &world)
            .iter()
            .any(|id| world.nodes.is_live(id));
        if !has_any_live_actor
            && guard.actors.is_empty()
            && guard.queue.borrow().messages.is_empty()
            && !guard.comm_channels.has_any_pending()
        {
            guard.actor_order.clear();
            if guard.actor_order.capacity() > 16 {
                guard.actor_order.shrink_to(16);
            }
            return Ok(Json::Array(Vec::new()));
        }
    }

    let stage = Instant::now();
    let (live_ids, to_ensure) = {
        let world = root_world.borrow();
        let mut guard = runtime.borrow_mut();
        let live_ids: Vec<String> = cached_actor_ids_in_order(&mut guard, root_world, &world)
            .iter()
            .filter(|id| world.nodes.is_live(id))
            .cloned()
            .collect();
        let has_uninstantiated = live_ids.iter().any(|id| !guard.actors.contains_key(id));
        let to_ensure = if has_uninstantiated {
            let _ = cached_runnable_actor_ids(&mut guard, root_world, &world);
            let guard_ref: &ActorRuntime = &guard;
            let runnable = &guard_ref.runnable_source_cache.as_ref().unwrap().actor_ids;
            live_ids
                .iter()
                .filter(|id| !guard_ref.actors.contains_key(*id) && runnable.contains(*id))
                .cloned()
                .collect::<Vec<_>>()
        } else {
            Vec::new()
        };
        (live_ids, to_ensure)
    };

    for actor_id in &to_ensure {
        ensure_actor(root_lua, root_world, shared_tables, actor_id)?;
    }

    runtime
        .borrow_mut()
        .stage_timings
        .entry("discover")
        .or_default()
        .observe(stage);

    let (queue, actor_map, queue_empty) = {
        let mut guard = runtime.borrow_mut();
        if guard.actor_order != live_ids {
            guard.actor_order.clone_from(&live_ids);
        }
        guard.actors.retain(|id, _| live_ids.contains(id));
        if guard.actors.capacity() > 16 && guard.actors.len().saturating_mul(4) < guard.actors.capacity() {
            let target = guard.actors.len().saturating_mul(2).max(16);
            guard.actors.shrink_to(target);
        }
        let queue_empty = {
            let mut bus = guard.queue.borrow_mut();
            if !bus.messages.is_empty() {
                let before = bus.messages.len();
                bus.messages
                    .retain(|message| live_ids.contains(&message.target));
                bus.dropped = bus
                    .dropped
                    .saturating_add((before - bus.messages.len()) as u64);
            }
            if bus.messages.capacity() > 64
                && bus.messages.len().saturating_mul(4) < bus.messages.capacity()
            {
                let target = bus.messages.len().saturating_mul(2).max(32);
                bus.messages.shrink_to(target);
            }
            bus.messages.is_empty()
        };
        (guard.queue.clone(), guard.actors.clone(), queue_empty)
    };

    if actor_map.is_empty() && queue_empty {
        let statuses = live_ids
            .iter()
            .map(|id| {
                json!({
                    "actor_id": id,
                    "vm_instantiated": false,
                    "state": "dormant",
                    "pending_tasks": 0,
                    "resumed_tasks": 0,
                    "completed_tasks": [],
                    "task_errors": [],
                    "scripts": [],
                    "output": ""
                })
            })
            .collect::<Vec<_>>();
        return Ok(Json::Array(statuses));
    }

    let stage = Instant::now();
    if !actor_map.is_empty() {
        let root_mutations_len = root_world
            .borrow()
            .effects
            .get("mutations")
            .and_then(Json::as_array)
            .map_or(0, Vec::len);
        if received_changes.is_empty() && root_mutations_len == 0 {
            for actor in actor_map.values() {
                {
                    let actor_ref = actor.borrow();
                    super::actor_shadow::sync_peer(&actor_ref.lua, &actor_ref.world, root_world, &[])?;
                }
                actor.borrow_mut().last_synced_root_mutation_cursor = 0;
            }
        } else {
            let mut journal =
                Vec::with_capacity(received_changes.len().saturating_add(root_mutations_len));
            journal.extend(received_changes.iter().map(|row| (*row).clone()));
            if let Some(rows) = root_world
                .borrow()
                .effects
                .get("mutations")
                .and_then(Json::as_array)
            {
                journal.extend(rows.iter().cloned());
            }
            for actor in actor_map.values() {
                {
                    let actor_ref = actor.borrow();
                    super::actor_shadow::sync_peer(
                        &actor_ref.lua,
                        &actor_ref.world,
                        root_world,
                        &journal,
                    )?;
                }
                actor.borrow_mut().last_synced_root_mutation_cursor = root_mutations_len;
            }
        }
    }
    runtime
        .borrow_mut()
        .stage_timings
        .entry("sync_world")
        .or_default()
        .observe(stage);

    let stage = Instant::now();
    if !queue_empty {
        let mut incoming = std::mem::take(&mut queue.borrow_mut().messages);
        let mut waiting = VecDeque::new();
        while let Some(mut message) = incoming.pop_front() {
            let Some(actor) = actor_map.get(&message.target).cloned() else {
                message.age = message.age.saturating_add(1);
                if message.age > MAX_MESSAGE_AGE {
                    let mut bus = queue.borrow_mut();
                    bus.dropped = bus.dropped.saturating_add(1);
                } else {
                    waiting.push_back(message);
                }
                continue;
            };
            let delivered = actor.borrow_mut().receive(&message)?;
            if !delivered {
                message.age = message.age.saturating_add(1);
                if message.age > MAX_MESSAGE_AGE {
                    let mut bus = queue.borrow_mut();
                    bus.dropped = bus.dropped.saturating_add(1);
                } else {
                    waiting.push_back(message);
                }
            }
        }
        let mut bus = queue.borrow_mut();
        waiting.append(&mut bus.messages);
        if waiting.capacity() > 64 && waiting.len().saturating_mul(4) < waiting.capacity() {
            let target = waiting.len().saturating_mul(2).max(32);
            waiting.shrink_to(target);
        }
        bus.messages = waiting;
    }

    runtime.borrow_mut().stage_timings.entry("messages").or_default().observe(stage);
    let stage = Instant::now();
    let vm_order = live_ids
        .iter()
        .filter(|id| actor_map.contains_key(*id))
        .cloned()
        .collect::<Vec<_>>();
    let count = vm_order.len().max(1);
    let per_vm_slice = if vm_order.is_empty() {
        Duration::ZERO
    } else {
        budget / count as u32
    };
    let mut carry = if vm_order.is_empty() {
        Duration::ZERO
    } else {
        budget.saturating_sub(per_vm_slice * count as u32)
    };
    let start = {
        let mut runtime = runtime.borrow_mut();
        let start = if vm_order.is_empty() {
            0
        } else {
            runtime.next_cursor % vm_order.len()
        };
        runtime.next_cursor = if vm_order.is_empty() {
            0
        } else {
            (start + 1) % vm_order.len()
        };
        start
    };
    let mut statuses_by_actor = HashMap::new();
    for offset in 0..vm_order.len() {
        let index = (start + offset) % vm_order.len();
        let actor_id = &vm_order[index];
        let actor = &actor_map[actor_id];
        {
            let state = runtime.borrow();
            let actor_ref = actor.borrow();
            set_actor_memory_allowance(root_lua, &state, actor_id, &actor_ref)?;
            drain_comm_channels_for_vm(&actor_ref.lua, &actor_ref.world)?;
        }
        super::movement::limit_actor_intents(&actor.borrow().lua,
            super::movement::remaining_intents(root_lua,root_world));
        let slice = per_vm_slice.saturating_add(carry);
        let advance_started = Instant::now();
        let mut status = actor.borrow_mut().advance(slice)?;
        carry = slice.saturating_sub(advance_started.elapsed());
        let has_movement=status["movement_intents"].as_array().is_some_and(|rows|!rows.is_empty());
        let mut movement_trace=super::actor_shadow::MergeReport::default();
        movement_trace.mutation_cursors.push(root_world.borrow().effects.get("mutations")
            .and_then(Json::as_array).map_or(0,Vec::len));
        let journal = status
            .get("mutations")
            .and_then(Json::as_array)
            .cloned()
            .unwrap_or_default();
        if !journal.is_empty() {
            let root_cursor = root_world.borrow().effects.get("mutations")
                .and_then(Json::as_array).map_or(0, Vec::len);
            // Clone the handle so the actor isn't borrowed for the whole match
            // (the Ok arm updates it).
            let actor_world = actor.borrow().world.clone();
            match super::actor_shadow::merge_actor_journal_traced(
                root_lua,
                root_world,
                &actor_world,
                actor_id,
                &journal,
                has_movement,
            ) {
                Ok(report) => {
                    status["shadow_sync"] = json!({
                        "applied":report.applied,
                        "conflicts":report.conflicts
                    });
                    movement_trace=report;
                    let new_root_len = root_mutation_count(root_world);
                    actor.borrow_mut().last_synced_root_mutation_cursor = new_root_len;
                    let committed = if vm_order.len() > 1 {
                        root_world.borrow().effects.get("mutations")
                            .and_then(Json::as_array).map(|rows|rows[root_cursor..new_root_len].to_vec()).unwrap_or_default()
                    } else { Vec::new() };
                    for peer_id in &vm_order {
                        if peer_id == actor_id {
                            continue;
                        }
                        let peer = &actor_map[peer_id];
                        {
                            let peer_ref = peer.borrow();
                            super::actor_shadow::sync_peer(
                                &peer_ref.lua,
                                &peer_ref.world,
                                root_world,
                                &committed,
                            )?;
                        }
                        peer.borrow_mut().last_synced_root_mutation_cursor = new_root_len;
                    }
                }
                Err(error) => {
                    status["shadow_merge_error"] = json!(error.to_string());
                }
            }
        }
        if has_movement {
            let report=super::actor_movement::forward(root_lua,root_world,actor_id,&status,&movement_trace);
            status["movement_forwarding"]=report;
        }
        super::actor_shadow::strip_internal_fields(&mut status);
        statuses_by_actor.insert(actor_id.clone(), status);
    }
    pump_comm_channels_from_root(root_lua, root_world)?;
    runtime.borrow_mut().stage_timings.entry("advance").or_default().observe(stage);
    let statuses =
        live_ids
            .iter()
            .map(|id| {
                statuses_by_actor.remove(id).unwrap_or_else(||json!({
        "actor_id":id,"vm_instantiated":false,"state":"dormant","pending_tasks":0,
        "resumed_tasks":0,"completed_tasks":[],"task_errors":[],"scripts":[],"output":""
    }))
            })
            .collect::<Vec<_>>();
    Ok(Json::Array(statuses))
}

/// Host-only Actor queue and pool diagnostics, kept separate from the legacy
/// `actor_runtime` response which is an array of Actor rows.
pub fn diagnostics(root_lua: &Lua) -> Result<Json> {
    let runtime = runtime_ref(root_lua)?;
    let runtime = runtime.borrow();
    let queue = runtime.queue.borrow();
    Ok(json!({
        "actor_count":runtime.actor_order.len(),
        "stage_timings":runtime.stage_timings,
        "vm_count":runtime.actors.len(),
        "queued_messages":queue.messages.len(),
        "dropped_messages":queue.dropped,
        "scheduler":"serial_round_robin",
        "actor_memory_bytes":actor_memory_used(&runtime),
        "aggregate_memory_limit_bytes":runtime.memory_limit
    }))
}

/// Return the exact Actor message drops recorded by the shared message bus.
pub fn dropped_messages(root_lua: &Lua) -> Result<u64> {
    let runtime = runtime_ref(root_lua)?;
    let queue = runtime.borrow().queue.clone();
    let dropped = queue.borrow().dropped;
    Ok(dropped)
}

#[cfg(test)]
mod fast_path_tests {
    use super::*;

    #[test]
    fn actor_pump_skips_topology_and_script_scans_when_world_is_unchanged() {
        let mut nodes = vec![
            json!({"id":"game","class_name":"DataModel","name":"game","parent":null,"properties":{}}),
            json!({"id":"workspace","class_name":"Workspace","name":"Workspace","parent":"game","properties":{}}),
            json!({"id":"bg_script","class_name":"LocalScript","name":"Bg","parent":"workspace","properties":{"Source":"return 1"}}),
        ];
        for i in 0..300 {
            nodes.push(json!({"id":format!("p{i}"),"class_name":"Part","name":"Part","parent":"workspace","properties":{"Anchored":true}}));
        }
        let snapshot = json!({
            "version": 1,
            "sequence": 1,
            "services": {"Workspace": "workspace"},
            "nodes": nodes
        });
        let world = Rc::new(RefCell::new(
            world::World::from_snapshot(&snapshot, None).unwrap(),
        ));
        let root = Lua::new();
        scheduler::install(&root, &Rc::new(RefCell::new(scheduler::Scheduler::new()))).unwrap();
        super::super::install_bindings(&root, &world).unwrap();
        let pool = SharedTableRegistry::default();
        shared_tables::install(&root, &world, pool.clone()).unwrap();
        install(&root, &world, pool.clone()).unwrap();

        for _ in 0..32 {
            assert!(!has_planned_vm(&root, &world));
            let res = step(&root, &world, &pool, Duration::from_millis(10)).unwrap();
            assert_eq!(res.as_array().unwrap().len(), 0);
        }
        {
            let rt = runtime_ref(&root).unwrap();
            let guard = rt.borrow();
            assert_eq!(
                guard.topology_scan_count, 1,
                "zero-actor world must cache topology across pumps"
            );
            assert_eq!(
                guard.runnable_source_scan_count, 0,
                "zero-actor world must not scan scripts for Actor ownership"
            );
        }

        // Adding a dormant Actor refreshes topology once, then stays cached across idle pumps.
        world::apply_delta_with_lua(
            &root,
            &world,
            &json!({
                "version": 1,
                "delta": true,
                "sequence": 3,
                "actions": [
                    {"kind":"create","sequence":2,"node":{"id":"worker","class_name":"Actor","name":"Worker","parent":"workspace","attributes_known":true,"attributes":{},"properties":{}}},
                    {"kind":"create","sequence":3,"node":{"id":"worker_ls","class_name":"LocalScript","name":"WorkerScript","parent":"worker","attributes_known":true,"attributes":{},"properties":{"Disabled":true,"Source":"workspace.Worker:SetAttribute('Started', true)"}}}
                ]
            }),
            None,
        )
        .unwrap();

        for _ in 0..32 {
            assert!(!has_planned_vm(&root, &world));
            let res = step(&root, &world, &pool, Duration::from_millis(10)).unwrap();
            assert_eq!(res.as_array().unwrap().len(), 1);
            assert_eq!(res[0]["state"], "dormant");
        }
        {
            let rt = runtime_ref(&root).unwrap();
            let guard = rt.borrow();
            assert_eq!(guard.topology_scan_count, 2);
            assert_eq!(guard.runnable_source_scan_count, 1);
        }

        // Enabling the Actor's script bumps actor_runnable_revision and boots the Actor VM.
        world::set_property(&root, &world, "worker_ls", "Disabled", json!(false)).unwrap();
        assert!(has_planned_vm(&root, &world));
        let res = step(&root, &world, &pool, Duration::from_millis(30)).unwrap();
        assert_eq!(res[0]["vm_instantiated"], true);
        let started: Value = root
            .load("return workspace.Worker:GetAttribute('Started')")
            .eval()
            .unwrap();
        assert_eq!(started, Value::Boolean(true));
    }
}

#[cfg(test)]
#[path = "actors_tests.rs"]
mod tests;

#[cfg(test)]
#[path = "actor_fairness_tests.rs"]
mod fairness_tests;
