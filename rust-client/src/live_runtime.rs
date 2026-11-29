//! the official vm lives on a rust thread and gets live deltas in order.
//! receiving packets must never wait for a vm call on the transport executor.
use crate::engine_world_projection::ProjectionContext;
use crate::engine_world_view::{SharedProjectedWorldView, SharedWorldView};
use crate::runtime_owner::{successful, Runtime};
use crate::session_integrity::SessionIntegrityObserver;
use rove_client_core::{
    runtime_delta::RuntimeDeltaNormalizer,
    runtime_snapshot::{build_runtime_snapshot_from_view_selecting, RuntimeSnapshotMetadata},
    session::{SessionCore, SessionRecord},
    world::WorldView,
};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{
    collections::{HashMap, HashSet, VecDeque},
    fs::File,
    io::Read,
    path::Path,
    sync::{atomic::{AtomicU64, Ordering}, Arc, Condvar, Mutex},
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

const MAX_SOURCE: usize = 100 * 1024 * 1024;
// Ordinary batches retain at most 2 MiB of accounted JSON. One larger valid
// record is allowed only in an empty queue; all following records wait.
const QUEUE_BYTES: usize = 2 * 1024 * 1024;
const MAX_RECORD_BYTES: usize = 32 * 1024 * 1024;
const QUEUE_RECORDS: usize = 256;
// Shared frames pin immutable COW index versions in addition to their compact
// JSON. Bound that version backlog independently of the JSON byte allowance.
const SHARED_QUEUE_RECORDS: usize = 4;
const BATCH_BYTES: usize = 4 * 1024 * 1024;
const LARGE_SHARED_BYTES: usize = 256 * 1024;
const MAILBOX_SHRINK_MIN_CAPACITY: usize = 16;
const MAILBOX_IDLE_CAPACITY: usize = 8;

pub struct RuntimeConfig {
    source: String,
    memory: u32,
    pub(crate) pinned_session_code: bool,
    animation_backend: Option<Arc<dyn crate::animation_assets::AnimationBackend>>,
    pub(crate) dashboard: Option<crate::dashboard::DashboardControl>,
}
impl RuntimeConfig {
    #[cfg(test)]
    pub(crate) fn owned_fixture(source: &str) -> Self {
        Self {
            source: source.into(),
            pinned_session_code: false,
            memory: 32,
            animation_backend: None,
            dashboard: None,
        }
    }
    pub fn from_file(path: &Path, memory: u32) -> Result<Self, String> {
        if !(8..=1536).contains(&memory) {
            return Err("Lua memory limit must be 8..512 MiB".into());
        }
        let file = File::open(path).map_err(|_| "script file unavailable")?;
        let metadata = file.metadata().map_err(|_| "script metadata unavailable")?;
        if !metadata.is_file() || metadata.len() > MAX_SOURCE as u64 {
            return Err("script must be a regular file of at most 100 MiB".into());
        }
        let mut bytes = Vec::new();
        file.take(MAX_SOURCE as u64 + 1)
            .read_to_end(&mut bytes)
            .map_err(|_| "script read failed")?;
        if bytes.len() > MAX_SOURCE {
            return Err("script exceeds 100 MiB".into());
        }
        let source = String::from_utf8(bytes).map_err(|_| "script must be UTF-8")?;
        Ok(Self { source, memory, pinned_session_code: false, animation_backend: None, dashboard: None })
    }
    pub fn interactive(memory: u32, dashboard: crate::dashboard::DashboardControl) -> Result<Self, String> {
        if !(8..=1536).contains(&memory) { return Err("Lua memory limit must be 8..512 MiB".into()); }
        Ok(Self { source: String::new(), memory, pinned_session_code: false, animation_backend: None, dashboard: Some(dashboard) })
    }
    pub fn with_animation_backend(mut self, backend: Arc<dyn crate::animation_assets::AnimationBackend>) -> Self {
        self.animation_backend = Some(backend);
        self
    }
}

#[allow(dead_code)]
enum Frame {
    Init(Value),
    Delta(Value),
    SharedInit(Value, SharedProjectedWorldView),
    SharedDelta(Value, SharedProjectedWorldView),
    PackedShared {
        initialization: bool,
        bytes: Box<[u8]>,
        view: SharedProjectedWorldView,
        charge: usize,
    },
}
impl Frame {
    fn charge(&self) -> usize {
        match self {
            Self::Init(v) | Self::Delta(v) | Self::SharedInit(v, _) | Self::SharedDelta(v, _) => {
                estimated_bytes(v)
            }
            Self::PackedShared { charge, .. } => *charge,
        }
    }
    fn shared(&self) -> bool {
        matches!(
            self,
            Self::SharedInit(..) | Self::SharedDelta(..) | Self::PackedShared { .. }
        )
    }
    // Large queued headers that actually sit behind in-flight VM work collapse
    // their JSON maps into a tight byte slice until the VM owner applies them.
    fn pack(self, charge: usize) -> Result<Self, String> {
        if charge < LARGE_SHARED_BYTES {
            return Ok(self);
        }
        let (initialization, value, view) = match self {
            Self::SharedInit(value, view) => (true, value, view),
            Self::SharedDelta(value, view) => (false, value, view),
            other => return Ok(other),
        };
        let mut bytes = serde_json::to_vec(&value).map_err(|_| "VM header encoding failed")?;
        drop(value);
        bytes.shrink_to_fit();
        Ok(Self::PackedShared {
            initialization,
            bytes: bytes.into_boxed_slice(),
            view,
            charge,
        })
    }
    fn into_parts(self) -> Result<(bool, Value, Option<SharedProjectedWorldView>), String> {
        Ok(match self {
            Self::Init(value) => (true, value, None),
            Self::Delta(value) => (false, value, None),
            Self::SharedInit(value, view) => (true, value, Some(view)),
            Self::SharedDelta(value, view) => (false, value, Some(view)),
            Self::PackedShared {
                initialization,
                bytes,
                view,
                ..
            } => {
                let value =
                    serde_json::from_slice(&bytes).map_err(|_| "VM header decoding failed")?;
                drop(bytes);
                (initialization, value, Some(view))
            }
        })
    }
}
struct Queued {
    frame: Frame,
    charge: usize,
}
#[derive(Default)]
struct QueueState {
    records: VecDeque<Queued>,
    bytes: usize,
    peak_bytes: usize,
    large_shared_inflight: bool,
    closed: bool,
    failed: bool,
}
#[derive(Default)]
struct Mailbox {
    state: Mutex<QueueState>,
    changed: Condvar,
}
impl Mailbox {
    fn push(&self, mut frame: Frame) -> Result<(), String> {
        let charge = frame.charge();
        let record_limit = if frame.shared() {
            SHARED_QUEUE_RECORDS
        } else {
            QUEUE_RECORDS
        };
        if charge > MAX_RECORD_BYTES {
            return Err("VM update exceeds bounded queue capacity".into());
        }
        let mut state = self.state.lock().map_err(|_| "VM queue poisoned")?;
        if state.closed || state.failed {
            return Err("VM owner stopped".into());
        }
        // Fast path: when the queue is empty and no large shared frame is
        // currently in flight on the VM thread, hand the `Value` directly to
        // the consumer without `serde_json::to_vec` -> `from_slice` round-trips
        // or temporary double-RAM buffers.
        if !state.records.is_empty() || state.large_shared_inflight {
            if charge >= LARGE_SHARED_BYTES
                && matches!(frame, Frame::SharedInit(..) | Frame::SharedDelta(..))
            {
                drop(state);
                frame = frame.pack(charge)?;
                state = self.state.lock().map_err(|_| "VM queue poisoned")?;
            }
            while !state.closed
                && !state.failed
                && !state.records.is_empty()
                && (state.records.len() >= record_limit
                    || charge > QUEUE_BYTES.saturating_sub(state.bytes))
            {
                state = self.changed.wait(state).map_err(|_| "VM queue poisoned")?;
            }
            if state.closed || state.failed {
                return Err("VM owner stopped".into());
            }
        }
        state.bytes += charge;
        state.peak_bytes = state.peak_bytes.max(state.bytes);
        state.records.push_back(Queued { frame, charge });
        self.changed.notify_all();
        Ok(())
    }
    #[cfg(test)]
    fn next(&self) -> Result<Option<Vec<Frame>>, String> {
        Ok(self
            .next_queued_with_wait(Duration::from_millis(20))?
            .map(|batch| batch.into_iter().map(|queued| queued.frame).collect()))
    }
    fn next_queued_with_wait(&self, wait: Duration) -> Result<Option<Vec<Queued>>, String> {
        let mut state = self.state.lock().map_err(|_| "VM queue poisoned")?;
        if state.records.is_empty() && !state.closed && !state.failed {
            let pair = self
                .changed
                .wait_timeout(state, wait)
                .map_err(|_| "VM queue poisoned")?;
            state = pair.0;
        }
        if state.failed {
            return Err("VM queue stopped after failure".into());
        }
        if state.records.is_empty() {
            if state.records.capacity() > MAILBOX_SHRINK_MIN_CAPACITY {
                state.records.shrink_to(MAILBOX_IDLE_CAPACITY);
            }
            return Ok(if state.closed { None } else { Some(vec![]) });
        }
        let first = state.records.pop_front().unwrap();
        state.large_shared_inflight = first.frame.shared() && first.charge >= LARGE_SHARED_BYTES;
        state.bytes -= first.charge;
        let mut bytes = first.charge;
        let mut batch = vec![first];
        while let Some(next) = state.records.front() {
            if batch.len() >= 64
                || next.charge > BATCH_BYTES.saturating_sub(bytes)
                || !batchable_queued(batch.last().unwrap(), next)
            {
                break;
            }
            let next = state.records.pop_front().unwrap();
            state.bytes -= next.charge;
            bytes += next.charge;
            batch.push(next);
        }
        if state.records.capacity() > MAILBOX_SHRINK_MIN_CAPACITY
            && state.records.len() <= SHARED_QUEUE_RECORDS
        {
            state.records.shrink_to(MAILBOX_IDLE_CAPACITY);
        }
        self.changed.notify_all();
        Ok(Some(batch))
    }
    fn next_shared_compatible(&self, delta: &Value) -> Result<bool, String> {
        let state = self.state.lock().map_err(|_| "VM queue poisoned")?;
        Ok(!state.failed
            && delta.get("local_player").is_none()
            && state.records.front().is_some_and(|next| {
                next.charge < LARGE_SHARED_BYTES
                    && matches!(&next.frame, Frame::SharedDelta(value, _)
                        if value.get("local_player").is_none()
                            && value.get("initial_replication_complete") == delta.get("initial_replication_complete"))
            }))
    }

    fn wait_for_large_update(&self) -> Result<(), String> {
        let mut state = self.state.lock().map_err(|_| "VM queue poisoned")?;
        while !state.closed && !state.failed && (state.large_shared_inflight
            || state.records.iter().any(|record| record.frame.shared() && record.charge >= LARGE_SHARED_BYTES)) {
            state = self.changed.wait(state).map_err(|_| "VM queue poisoned")?;
        }
        if state.closed || state.failed { return Err("VM owner stopped".into()); }
        Ok(())
    }
    fn release_batch(&self) {
        if let Ok(mut state) = self.state.lock() {
            state.large_shared_inflight = false;
            self.changed.notify_all();
        }
    }
    fn close(&self) {
        if let Ok(mut state) = self.state.lock() {
            state.closed = true;
            self.changed.notify_all();
        }
    }
    fn finish(&self, failed: bool) -> (usize, usize) {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        state.closed = true;
        state.failed = failed;
        let result = (state.peak_bytes, state.records.len());
        state.records = VecDeque::new();
        state.bytes = 0;
        self.changed.notify_all();
        result
    }
}
// Drain already queued receipts before another expensive Actor/frame step.
// Only four immutable views remain queued; this does not enlarge that backlog.
// The host separately bounds deferred notifications to 2048 rows / 4 MiB.
#[derive(Default)]
struct SharedDrainBudget {
    started: Option<Instant>,
    deferred: usize,
}
impl SharedDrainBudget {
    fn permits(&self, now: Instant) -> bool {
        self.deferred < 31 && self.started.is_none_or(|start| now.duration_since(start) < Duration::from_millis(32))
    }
    fn observe(&mut self, deferred: bool, now: Instant) {
        if deferred {
            self.started.get_or_insert(now);
            self.deferred += 1;
        } else {
            *self = Self::default();
        }
    }
}

struct BatchCompletion<'a>(&'a Mailbox);
impl Drop for BatchCompletion<'_> {
    fn drop(&mut self) { self.0.release_batch(); }
}

fn estimated_bytes(value: &Value) -> usize {
    // Conservative queue accounting, not process RSS. Iterative with an inline
    // cursor array so ordinary nested deltas neither recurse nor heap-allocate.
    #[derive(Clone)]
    enum Iter<'a> {
        Array(std::slice::Iter<'a, Value>),
        Object(serde_json::map::Iter<'a>),
    }
    const INLINE_DEPTH: usize = 16;

    let mut total = 128usize;
    let first = match value {
        Value::String(v) => return total.saturating_add(v.len()),
        Value::Array(v) if !v.is_empty() => Iter::Array(v.iter()),
        Value::Object(v) if !v.is_empty() => Iter::Object(v.iter()),
        _ => return total,
    };

    let mut inline: [Option<Iter<'_>>; INLINE_DEPTH] = [const { None }; INLINE_DEPTH];
    let mut overflow: Vec<Iter<'_>> = Vec::new();
    inline[0] = Some(first);
    let mut depth = 1usize;

    while depth > 0 {
        let child = if depth <= INLINE_DEPTH {
            let iter = inline[depth - 1].as_mut().unwrap();
            match iter {
                Iter::Array(values) => match values.next() {
                    Some(v) => {
                        total = total.saturating_add(128);
                        v
                    }
                    None => {
                        inline[depth - 1] = None;
                        depth -= 1;
                        continue;
                    }
                },
                Iter::Object(entries) => match entries.next() {
                    Some((k, v)) => {
                        total = total.saturating_add(k.len() + 192);
                        v
                    }
                    None => {
                        inline[depth - 1] = None;
                        depth -= 1;
                        continue;
                    }
                },
            }
        } else {
            let iter = overflow.last_mut().unwrap();
            match iter {
                Iter::Array(values) => match values.next() {
                    Some(v) => {
                        total = total.saturating_add(128);
                        v
                    }
                    None => {
                        overflow.pop();
                        depth -= 1;
                        continue;
                    }
                },
                Iter::Object(entries) => match entries.next() {
                    Some((k, v)) => {
                        total = total.saturating_add(k.len() + 192);
                        v
                    }
                    None => {
                        overflow.pop();
                        depth -= 1;
                        continue;
                    }
                },
            }
        };

        match child {
            Value::String(s) => {
                total = total.saturating_add(s.len());
            }
            Value::Array(arr) if !arr.is_empty() => {
                if depth < INLINE_DEPTH {
                    inline[depth] = Some(Iter::Array(arr.iter()));
                } else {
                    overflow.push(Iter::Array(arr.iter()));
                }
                depth += 1;
            }
            Value::Object(map) if !map.is_empty() => {
                if depth < INLINE_DEPTH {
                    inline[depth] = Some(Iter::Object(map.iter()));
                } else {
                    overflow.push(Iter::Object(map.iter()));
                }
                depth += 1;
            }
            _ => {}
        }
    }
    total
}
fn mergeable(left: &Frame, right: &Frame) -> bool {
    // A shared frame must retain its own final world revision; using the latest
    // view for an earlier create could expose values from future events.
    let (Frame::Delta(a), Frame::Delta(b)) = (left, right) else {
        return false;
    };
    // Keep session-binding and initial-world barriers at their own boundaries.
    !a.as_object()
        .is_some_and(|v| v.contains_key("local_player"))
        && !b
            .as_object()
            .is_some_and(|v| v.contains_key("local_player"))
        && a.get("initial_replication_complete") == b.get("initial_replication_complete")
}
fn batchable(left: &Frame, right: &Frame) -> bool {
    if cfg!(feature = "rust-host") {
        if let (Frame::SharedDelta(a, _), Frame::SharedDelta(b, _)) = (left, right) {
            // Never combine identity/load barriers or a large packed receipt.
            return a.get("local_player").is_none() && b.get("local_player").is_none()
                && a.get("initial_replication_complete") == b.get("initial_replication_complete");
        }
    }
    mergeable(left, right)
}
fn batchable_queued(left: &Queued, right: &Queued) -> bool {
    if (left.frame.shared() && left.charge >= LARGE_SHARED_BYTES)
        || (right.frame.shared() && right.charge >= LARGE_SHARED_BYTES)
    {
        return false;
    }
    batchable(&left.frame, &right.frame)
}
fn merge(frames: Vec<Frame>) -> Result<(Frame, usize), String> {
    let count = frames.len();
    let mut frames = frames.into_iter();
    let mut combined = frames.next().ok_or("empty VM batch")?;
    for frame in frames {
        if !mergeable(&combined, &frame) {
            return Err("VM batch crossed a metadata barrier".into());
        }
        let (Frame::Delta(ref mut a), Frame::Delta(mut b)) = (&mut combined, frame) else {
            return Err("VM batch contains initialization".into());
        };
        let previous = a["sequence"].as_u64().ok_or("missing VM sequence")?;
        let sequence = b["sequence"].as_u64().ok_or("missing VM sequence")?;
        if sequence < previous {
            return Err("VM update sequence moved backwards".into());
        }
        let incoming = b["actions"].as_array_mut().ok_or("missing VM actions")?;
        if incoming
            .first()
            .and_then(|v| v["sequence"].as_u64())
            .is_some_and(|v| v <= previous)
        {
            return Err("VM action sequence overlaps prior batch".into());
        }
        a["actions"]
            .as_array_mut()
            .ok_or("missing VM actions")?
            .append(incoming);
        a["sequence"] = json!(sequence);
    }
    Ok((combined, count))
}

fn compact_node_object(
    object: &mut serde_json::Map<String, Value>,
    shared: &crate::engine_world_projection::ProjectedNode,
) -> Result<(), String> {
    if object.get("class_name").and_then(Value::as_str) != Some(shared.class_name()) {
        return Err("shared VM node class differs from normalized record".into());
    }
    for key in ["properties", "origins", "property_revisions"] {
        object.remove(key);
    }
    // All other metadata, including attributes/tags/script state, stays in the
    // ordered header until those consumers also use their shared sections.
    object.insert("_rust_shared_node".into(), Value::Bool(true));
    Ok(())
}

fn compact_node(node: &mut Value, view: &SharedProjectedWorldView) -> Result<bool, String> {
    let object = node.as_object_mut().ok_or("VM node must be an object")?;
    let id = object
        .get("id")
        .and_then(Value::as_str)
        .ok_or("VM node id missing")?;
    let Some(shared) = view.lookup_node(id) else {
        if object.contains_key("_rust_shared_node") {
            return Err("shared VM node is absent from the projected world".into());
        }
        // Synthetic DataModel/services retain their normal native storage.
        return Ok(false);
    };
    compact_node_object(object, &shared)?;
    Ok(true)
}

/// Marks a startup snapshot whose VM builds every received node from the
/// projected view; `compact_snapshot` empties `nodes` once it has verified
/// the service headers kept for runtime-delta binding.
const VIEW_NODES_MARKER: &str = "_rust_view_nodes";

/// Build the VM startup snapshot for a received world that the VM will also
/// read through a projected view of this same revision. Nodes are produced
/// one at a time instead of materializing the whole world as JSON, and the
/// 20000-node document cap does not apply.
///
/// With the Rust host, only the DataModel and service-root headers are kept
/// (`RuntimeDeltaNormalizer::bind_snapshot_services` reads them); the host
/// builds every node from the projected view, so startup holds no per-node
/// JSON and the 8 MiB startup-document limit no longer bounds world size.
/// Other hosts keep a compact header per node. Either way
/// `compact_snapshot` must still run against the projected view.
pub fn shared_startup_snapshot(
    schema: &rove_client_core::schema::Schema,
    world: &rove_client_core::world::WorldView,
    metadata: &RuntimeSnapshotMetadata<'_>,
) -> Result<Value, String> {
    let view_nodes = cfg!(feature = "rust-host");
    let mut snapshot = build_runtime_snapshot_from_view_selecting(
        schema,
        world,
        metadata,
        !cfg!(feature = "rust-host"),
        |node, service_root| {
            let object = node.as_object_mut().ok_or("VM node must be an object")?;
            let id = object.get("id").and_then(Value::as_str).ok_or("VM node id missing")?;
            if world.read_only_node(id).is_none() {
                return Ok(true);
            }
            if view_nodes
                && !service_root
                && object.get("class_name").and_then(Value::as_str) != Some("DataModel")
            {
                return Ok(false);
            }
            for key in ["properties", "origins", "property_revisions"] {
                object.remove(key);
            }
            object.insert("_rust_shared_node".into(), Value::Bool(true));
            Ok(true)
        },
    )?;
    if view_nodes {
        snapshot
            .as_object_mut()
            .ok_or("VM snapshot must be an object")?
            .insert(VIEW_NODES_MARKER.into(), Value::Bool(true));
    }
    Ok(snapshot)
}

/// Replace received property sections in an already normalized snapshot with
/// trusted headers for the exact matching immutable Rust world revision.
pub fn compact_snapshot(
    snapshot: &mut Value,
    view: &SharedProjectedWorldView,
) -> Result<usize, String> {
    if snapshot.get("sequence").and_then(Value::as_u64) != Some(view.sequence()) {
        return Err("VM snapshot and shared world revisions differ".into());
    }
    #[cfg(feature = "rust-host")]
    if let Some(metadata) = snapshot.as_object_mut() {
        // The shared projection already retains property types. These legacy
        // C++ catalogs have no Rust host consumer; keep event signatures,
        // which Rust interactions actually use, in the startup document.
        metadata.remove("class_property_types");
        metadata.remove("class_events");
    }
    let nodes = snapshot
        .get_mut("nodes")
        .and_then(Value::as_array_mut)
        .ok_or("VM snapshot nodes missing")?;
    let mut compacted = 0;
    for node in nodes.iter_mut() {
        compacted += usize::from(compact_node(node, view)?);
    }
    let view_nodes = snapshot
        .as_object_mut()
        .and_then(|object| object.remove(VIEW_NODES_MARKER))
        .is_some();
    if view_nodes {
        // Every received node, including the verified headers above, is
        // built by the host from the projected view.
        snapshot["nodes"] = Value::Array(Vec::new());
        return Ok(view.node_count());
    }
    Ok(compacted)
}

/// Compact creates only when their final record also represents the state at
/// that ordered action. Repeated mutations preserve their full JSON fallback.
pub fn compact_delta(delta: &mut Value, view: &SharedProjectedWorldView) -> Result<usize, String> {
    compact_delta_with_candidates(delta, view, &[])
}

/// Validate headers emitted without property copies by the shared normalizer.
/// A candidate that cannot bind its exact final create record is an error.
pub fn compact_delta_with_candidates(
    delta: &mut Value,
    view: &SharedProjectedWorldView,
    candidates: &[String],
) -> Result<usize, String> {
    if delta.get("sequence").and_then(Value::as_u64) != Some(view.sequence()) {
        return Err("VM delta and shared world revisions differ".into());
    }
    let mut pending = if candidates.is_empty() {
        HashSet::new()
    } else {
        let set: HashSet<&str> = candidates.iter().map(String::as_str).collect();
        if set.len() != candidates.len() {
            return Err("shared create candidates contain duplicate IDs".into());
        }
        set
    };
    let actions = delta
        .get_mut("actions")
        .and_then(Value::as_array_mut)
        .ok_or("VM delta actions missing")?;
    let single_mutation = {
        let actions_ref = actions.as_slice();
        let has_create = actions_ref
            .iter()
            .any(|action| action.get("kind").and_then(Value::as_str) == Some("create"));
        if !has_create {
            if !pending.is_empty() {
                return Err("shared create candidates have no matching action".into());
            }
            return Ok(0);
        }
        let mut mutations = HashMap::<&str, usize>::with_capacity(actions_ref.len());
        for action in actions_ref {
            if matches!(
                action.get("kind").and_then(Value::as_str),
                Some("create" | "set" | "remove")
            ) {
                if let Some(id) = action
                    .get("id")
                    .and_then(Value::as_str)
                    .or_else(|| action.get("node")?.get("id")?.as_str())
                {
                    *mutations.entry(id).or_default() += 1;
                }
            }
        }
        actions_ref
            .iter()
            .map(|action| {
                action.get("kind").and_then(Value::as_str) == Some("create")
                    && action
                        .get("node")
                        .and_then(|node| node.get("id"))
                        .and_then(Value::as_str)
                        .is_some_and(|id| mutations.get(id) == Some(&1))
            })
            .collect::<Vec<bool>>()
    };
    let mut compacted = 0;
    for (idx, action) in actions.iter_mut().enumerate() {
        if action.get("kind").and_then(Value::as_str) != Some("create") {
            continue;
        }
        let is_single = single_mutation[idx];
        let sequence = action.get("sequence").and_then(Value::as_u64);
        let node = action.get_mut("node").ok_or("VM create node missing")?;
        let object = node.as_object_mut().ok_or("VM node must be an object")?;
        let id = object
            .get("id")
            .and_then(Value::as_str)
            .ok_or("VM create id missing")?;
        // A create followed by set/remove/recreate must expose its original
        // intermediate values during events. It receives a shared final handle
        // only once all ordered actions have finished in the native world.
        if pending.remove(id) {
            let shared = view
                .lookup_node(id)
                .ok_or("shared create candidate node is missing")?;
            if !is_single
                || sequence.is_none()
                || shared.raw().created_sequence() != sequence
                || object.get("class_name").and_then(Value::as_str) != Some(shared.class_name())
                || ["properties", "origins", "property_revisions"]
                    .iter()
                    .any(|key| object.contains_key(*key))
            {
                return Err("shared create candidate does not match its final record".into());
            }
            compact_node_object(object, &shared)?;
            compacted += 1;
            continue;
        }
        if !object.get("properties").is_some_and(Value::is_object) {
            return Err("create without property data is not a shared candidate".into());
        }
        if is_single {
            compacted += usize::from(compact_node(node, view)?);
        }
    }
    if !pending.is_empty() {
        return Err("shared create candidates have no matching action".into());
    }
    Ok(compacted)
}

/// Projection state stays with the live receive owner. Compact ordered deltas
/// and immutable per-frame views cross into the VM thread; native nodes retain
/// only individual Rust records, never the complete historical world view.
#[derive(Default)]
struct RemoteServerState {
    calls: Vec<Value>,
    results: Vec<Value>,
    active: HashSet<u64>,
}

const MAX_REMOTE_PHYSICS_POSES: usize = 256;

/// Coalesced server-authoritative pose from an `ID_PHYSICS` (`133`/`231`) packet
/// for a remote player's character root or server-simulated unanchored part.
#[derive(Clone, Debug, PartialEq)]
pub struct RemotePhysicsPoseUpdate {
    pub id: String,
    pub position: [f64; 3],
    pub rotation: [f64; 9],
    pub linear_velocity: [f64; 3],
    pub angular_velocity: [f64; 3],
    pub reference_id: Option<String>,
}

/// Preserve the next causal update while coalescing newer predictions. A
/// single latest-value slot can starve forever when the receive owner stays
/// one world revision ahead of the VM. Two slots bound memory without moving
/// the revision barrier of the update the consumer is trying to reach.
#[derive(Default)]
struct PhysicsFeedbackQueue {
    next: Option<(u64, Value)>,
    latest: Option<(u64, Value)>,
    submitted: u64,
    coalesced: u64,
    deferred: u64,
    stale_character: u64,
    move_to_events: VecDeque<(u64, String, Value)>,
    move_to_cursor: u64,
    remote_poses: std::collections::BTreeMap<String, RemotePhysicsPoseUpdate>,
    remote_poses_submitted: u64,
    remote_poses_coalesced: u64,
}
impl PhysicsFeedbackQueue {
    fn push(&mut self, sequence: u64, mut feedback: Value) -> Result<(), String> {
        if let Some(result) = feedback.get("move_to_result") {
            let command = result["sequence"].as_u64().filter(|n| *n > 0)
                .ok_or("Invalid physics MoveTo result sequence")?;
            if !result["reached"].is_boolean() {
                return Err("Invalid physics MoveTo result".into());
            }
            let humanoid = feedback["humanoid_id"].as_str().filter(|id| id.len() <= 1024)
                .ok_or("Invalid physics MoveTo Humanoid")?;
            if command > self.move_to_cursor {
                if self.move_to_events.len() >= 256 {
                    return Err("Physics completion event queue limit exceeded".into());
                }
                self.move_to_events.push_back((sequence, humanoid.into(), result.clone()));
                self.move_to_cursor = command;
            }
            feedback.as_object_mut().unwrap().remove("move_to_result");
        }
        self.submitted += 1;
        if self.next.is_none() {
            self.next = Some((sequence, feedback));
        } else if self.next.as_ref().is_some_and(|(minimum, _)| *minimum == sequence)
            && self.latest.is_none()
        {
            self.next = Some((sequence, feedback));
            self.coalesced += 1;
        } else {
            self.coalesced += u64::from(self.latest.is_some());
            self.latest = Some((sequence, feedback));
        }
        Ok(())
    }
    fn take_ready(&mut self, sequence: u64) -> Option<Value> {
        let item = if self.latest.as_ref().is_some_and(|(minimum, _)| *minimum <= sequence) {
            // Both updates are visible; only the newest full pose is needed.
            self.coalesced += u64::from(self.next.take().is_some());
            self.latest.take()
        } else if self.next.as_ref().is_some_and(|(minimum, _)| *minimum <= sequence) {
            let item = self.next.take();
            self.next = self.latest.take();
            item
        } else {
            self.deferred += u64::from(self.next.is_some());
            None
        };
        let (revision, mut feedback) = item?;
        let mut events = Vec::new();
        while self.move_to_events.front().is_some_and(|(minimum, _, _)| *minimum <= revision) {
            let (_, humanoid, result) = self.move_to_events.pop_front().unwrap();
            // A replaced character must not receive its predecessor's event.
            if feedback["humanoid_id"].as_str() == Some(humanoid.as_str()) {
                events.push(result);
            }
        }
        if self.move_to_events.is_empty() && self.move_to_events.capacity() > 8 {
            self.move_to_events.shrink_to(0);
        }
        if !events.is_empty() {
            feedback["move_to_finished"] = Value::Array(events);
        }
        Some(feedback)
    }
    fn push_remote_poses(&mut self, poses: Vec<RemotePhysicsPoseUpdate>) {
        for pose in poses {
            if pose.id.is_empty()
                || pose.id.len() > 256
                || !pose
                    .position
                    .iter()
                    .all(|v| v.is_finite() && v.abs() <= 1.0e9)
                || !pose.rotation.iter().all(|v| v.is_finite())
                || !pose
                    .linear_velocity
                    .iter()
                    .all(|v| v.is_finite() && v.abs() <= 1.0e9)
                || !pose
                    .angular_velocity
                    .iter()
                    .all(|v| v.is_finite() && v.abs() <= 1.0e9)
            {
                continue;
            }
            self.remote_poses_submitted += 1;
            if let Some(existing) = self.remote_poses.get_mut(&pose.id) {
                *existing = pose;
                self.remote_poses_coalesced += 1;
            } else if self.remote_poses.len() < MAX_REMOTE_PHYSICS_POSES {
                self.remote_poses.insert(pose.id.clone(), pose);
            } else {
                self.remote_poses_coalesced += 1;
            }
        }
    }
    fn take_remote_poses(&mut self) -> Vec<RemotePhysicsPoseUpdate> {
        std::mem::take(&mut self.remote_poses)
            .into_values()
            .collect()
    }
}

/// One session's latest validated time-sync echo. NaN means no measurement;
/// cloning shares the current session, while a fresh default starts unknown.
#[derive(Clone)]
pub(crate) struct SessionRtt(Arc<AtomicU64>);
impl Default for SessionRtt {
    fn default() -> Self { Self(Arc::new(AtomicU64::new(f64::NAN.to_bits()))) }
}
impl SessionRtt {
    pub(crate) fn observe(&self, millis: f64) {
        if millis.is_finite() && millis >= 0.0 {
            self.0.store(millis.to_bits(), Ordering::Relaxed);
        }
    }
    fn statistics(&self) -> Option<Value> {
        let millis = f64::from_bits(self.0.load(Ordering::Relaxed));
        millis.is_finite().then(|| json!({"network_rtt_ms":millis,"source":"session_time_sync_echo"}))
    }
}

pub struct LiveRuntime {
    stage_timings: std::collections::BTreeMap<&'static str, crate::stage_timing::StageTiming>,
    mailbox: Arc<Mailbox>,
    owner: Option<JoinHandle<Value>>,
    normalizer: Option<RuntimeDeltaNormalizer>,
    projection: Option<Arc<ProjectionContext>>,
    class_parents: Value,
    job_id: String,
    initialized: bool,
    local_player: Option<String>,
    initial_ready: bool,
    submitted: u64,
    last_submitted_sequence: u64,
    no_op_receipts: u64,
    compacted_nodes: u64,
    remote_client_replies: Arc<Mutex<Vec<Value>>>,
    remote_server_events: Arc<Mutex<Vec<Value>>>,
    movement_intents: Arc<Mutex<Vec<Value>>>,
    physics_feedback: Arc<Mutex<PhysicsFeedbackQueue>>,
    remote_server: Arc<Mutex<RemoteServerState>>,
    integrity: Arc<Mutex<Option<SessionIntegrityObserver>>>,
    session_rtt: SessionRtt,
    last_session_stats: Option<Value>,
}
impl LiveRuntime {
    /// Backpressure before decoding the next packet prevents two large JSON
    /// transactions from overlapping across the world and VM owner threads.
    pub(crate) fn wait_for_update_capacity(&self) -> Result<(), String> {
        self.mailbox.wait_for_large_update()
    }

    pub fn new(config: RuntimeConfig, job_id: String) -> Result<Self, String> {
        Self::with_optional_integrity(config, job_id, None)
    }
    pub fn new_with_integrity(
        config: RuntimeConfig,
        job_id: String,
        observer: SessionIntegrityObserver,
    ) -> Result<Self, String> {
        Self::with_optional_integrity(config, job_id, Some(observer))
    }
    fn with_optional_integrity(
        config: RuntimeConfig,
        job_id: String,
        observer: Option<SessionIntegrityObserver>,
    ) -> Result<Self, String> {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap();
        let class_parents = crate::runtime_sources::load_class_parents(root)
            .map_err(|_| "pinned class metadata unavailable")?;
        let mailbox = Arc::new(Mailbox::default());
        let queue = mailbox.clone();
        let integrity = Arc::new(Mutex::new(observer));
        let integrity_for_vm = integrity.clone();
        let remote_client_replies = Arc::new(Mutex::new(Vec::new()));
        let replies_for_vm = remote_client_replies.clone();
        let remote_server_events = Arc::new(Mutex::new(Vec::new()));
        let events_for_vm = remote_server_events.clone();
        let movement_intents = Arc::new(Mutex::new(Vec::new()));
        let movement_for_vm = movement_intents.clone();
        let physics_feedback = Arc::new(Mutex::new(PhysicsFeedbackQueue::default()));
        let physics_for_vm = physics_feedback.clone();
        let remote_server = Arc::new(Mutex::new(RemoteServerState::default()));
        let server_for_vm = remote_server.clone();
        let owner = thread::Builder::new()
            .name("rove-live-vm".into())
            .spawn(move || {
                let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    vm_loop(
                        &queue,
                        config,
                        &integrity_for_vm,
                        &replies_for_vm,
                        &events_for_vm,
                        &movement_for_vm,
                        &physics_for_vm,
                        &server_for_vm,
                    )
                }))
                .unwrap_or_else(|_| json!({"ok":false,"error":"VM owner panicked"}));
                let failed = result["ok"] != true;
                let (peak, pending) = queue.finish(failed);
                let mut result = result;
                result["queue_peak_accounted_bytes"] = json!(peak);
                result["unapplied_queue_records"] = json!(pending);
                result
            })
            .map_err(|_| "VM owner thread unavailable")?;
        Ok(Self {
            stage_timings: Default::default(),
            mailbox,
            owner: Some(owner),
            normalizer: None,
            projection: None,
            class_parents,
            job_id,
            initialized: false,
            local_player: None,
            initial_ready: false,
            submitted: 0,
            last_submitted_sequence: 0,
            no_op_receipts: 0,
            compacted_nodes: 0,
            remote_client_replies,
            remote_server_events,
            movement_intents,
            physics_feedback,
            remote_server,
            integrity,
            session_rtt: SessionRtt::default(),
            last_session_stats: None,
        })
    }
    pub(crate) fn session_rtt(&self) -> SessionRtt { self.session_rtt.clone() }
    pub fn set_integrity(&mut self, observer: SessionIntegrityObserver) {
        if let Ok(mut slot) = self.integrity.lock() {
            *slot = Some(observer);
        }
    }
    pub fn take_remote_client_replies(&mut self) -> Vec<Value> {
        self.remote_client_replies
            .lock()
            .map(|mut replies| std::mem::take(&mut *replies))
            .unwrap_or_default()
    }
    pub fn take_remote_server_events(&mut self) -> Vec<Value> {
        self.remote_server_events
            .lock()
            .map(|mut events| std::mem::take(&mut *events))
            .unwrap_or_default()
    }
    /// Coalesce predicted state separately from received world deltas. The VM
    /// consumes it only after applying the corresponding received received revision.
    pub fn queue_physics_feedback(&mut self, sequence: u64, feedback: Value) -> Result<(), String> {
        let mut pending = self
            .physics_feedback
            .lock()
            .map_err(|_| "Physics feedback queue poisoned")?;
        // Transport-only receipts advance the raw world sequence without a
        // VM delta. Waiting for that skipped sequence would strand feedback.
        pending.push(sequence.min(self.last_submitted_sequence), feedback)
    }

    /// Coalesce server-replicated `ID_PHYSICS` (`133`/`231`) poses for remote
    /// players and unanchored parts so the Luau VM observes live world motion
    /// without overwriting script-authored local teleports.
    pub fn queue_remote_physics_poses(
        &mut self,
        poses: Vec<RemotePhysicsPoseUpdate>,
    ) -> Result<(), String> {
        if poses.is_empty() {
            return Ok(());
        }
        let mut pending = self
            .physics_feedback
            .lock()
            .map_err(|_| "Physics feedback queue poisoned")?;
        pending.push_remote_poses(poses);
        Ok(())
    }

    pub fn take_movement_intents(&mut self) -> Result<Vec<Value>, String> {
        self.movement_intents
            .lock()
            .map(|mut intents| crate::movement_queue::take_batch(&mut intents))
            .map_err(|_| "Movement intent queue poisoned".into())
    }
    pub fn take_remote_server_calls(&mut self) -> Result<Vec<Value>, String> {
        self.remote_server
            .lock()
            .map(|mut state| std::mem::take(&mut state.calls))
            .map_err(|_| "Remote server state poisoned".into())
    }
    pub fn queue_remote_server_results(&mut self, results: Vec<Value>) -> Result<(), String> {
        let mut state = self
            .remote_server
            .lock()
            .map_err(|_| "Remote server state poisoned")?;
        if state.results.len() + results.len() > 512 {
            return Err("RemoteFunction result queue limit exceeded".into());
        }
        state.results.extend(results);
        Ok(())
    }
    pub fn active_remote_server_requests(&mut self) -> Result<HashSet<u64>, String> {
        self.remote_server
            .lock()
            .map(|state| state.active.clone())
            .map_err(|_| "Remote server state poisoned".into())
    }
    pub fn class_parents(&self) -> &Value {
        &self.class_parents
    }
    pub fn observe(
        &mut self,
        core: &SessionCore,
        previous: Option<WorldView>,
        record: &SessionRecord,
        ready: bool,
        local_player: Option<String>,
    ) -> Result<(), String> {
        let ready = ready && local_player.is_some();
        let session_stats = self.session_rtt.statistics();
        if !self.initialized {
            if record.packet_kind != 129 {
                return Err("first VM world record must be globals".into());
            }
            drop(previous);
            let world = core.world_view().ok_or("initial world unavailable")?;
            let schema = core.schema().ok_or("initial schema unavailable")?;
            let mut snapshot = shared_startup_snapshot(
                schema,
                &world,
                &RuntimeSnapshotMetadata {
                    job_id: Some(&self.job_id),
                    class_parents: Some(&self.class_parents),
                    local_player: local_player.as_deref(),
                    initial_replication_complete: Some(ready),
                    session_stats: session_stats.as_ref(),
                    ..Default::default()
                },
            )?;
            drop(world);
            let mut normalizer = RuntimeDeltaNormalizer::new(schema)?;
            normalizer.bind_snapshot_services(&snapshot)?;
            let projection = ProjectionContext::from_normalizer(&normalizer);
            let view = SharedWorldView::projected(
                core.world_view()
                    .ok_or("initial shared world unavailable")?,
                projection.clone(),
            );
            // Headless sessions have no device probe. Publish the desktop
            // keyboard/mouse capability snapshot so PlayerMouse and input APIs
            // report real device support instead of collapsing to disabled.
            snapshot.as_object_mut().unwrap().insert(
                "input_capabilities".into(),
                json!({"KeyboardEnabled":true,"MouseEnabled":true,"TouchEnabled":false,
                       "GamepadEnabled":false,"AccelerometerEnabled":false,
                       "GyroscopeEnabled":false,"VREnabled":false}),
            );
            self.compacted_nodes += compact_snapshot(&mut snapshot, &view)? as u64;
            let sequence = snapshot["sequence"]
                .as_u64()
                .ok_or("VM initialization sequence missing")?;
            self.mailbox.push(Frame::SharedInit(snapshot, view))?;
            self.last_submitted_sequence = sequence;
            self.projection = Some(projection);
            self.normalizer = Some(normalizer);
            self.initialized = true;
        } else {
            let post_view = core
                .world_view()
                .ok_or("updated shared world unavailable")?;
            let stage = Instant::now();
            let normalized = self
                .normalizer
                .as_mut()
                .ok_or("VM normalizer missing")?
                .normalize_for_shared_view_worker(
                    previous.as_ref().ok_or("previous world view unavailable")?,
                    &post_view,
                    record,
                    ready,
                )?;
            self.stage_timings.entry("normalize").or_default().observe(stage);
            // The delta and post-view own everything the VM needs. Release
            // the old root before compaction or a bounded mailbox wait.
            drop(previous);
            let mut delta = normalized.worker_delta;
            let stats_changed = session_stats != self.last_session_stats;
            if stats_changed {
                if let Some(stats) = &session_stats { delta["session_stats"] = stats.clone(); }
            }
            if self.local_player != local_player {
                delta["local_player"] = json!(local_player);
            }
            if ready == self.initial_ready {
                delta
                    .as_object_mut()
                    .unwrap()
                    .remove("initial_replication_complete");
            }
            if delta["actions"].as_array().is_some_and(Vec::is_empty)
                && ready == self.initial_ready
                && self.local_player == local_player
                && !stats_changed
            {
                self.no_op_receipts += 1;
                return Ok(());
            }
            let view = SharedWorldView::projected(
                post_view,
                self.projection
                    .as_ref()
                    .ok_or("VM projection missing")?
                    .clone(),
            );
            self.compacted_nodes +=
                compact_delta_with_candidates(&mut delta, &view, &normalized.compact_create_ids)?
                    as u64;
            let sequence = delta["sequence"]
                .as_u64()
                .ok_or("VM delta sequence missing")?;
            let stage = Instant::now();
            self.mailbox.push(Frame::SharedDelta(delta, view))?;
            self.stage_timings.entry("mailbox_push").or_default().observe(stage);
            self.last_submitted_sequence = sequence;
        }
        self.local_player = local_player;
        self.last_session_stats = session_stats;
        self.initial_ready = ready;
        self.submitted += 1;
        Ok(())
    }
    pub fn finish(mut self) -> Value {
        self.mailbox.close();
        let mut report = self
            .owner
            .take()
            .unwrap()
            .join()
            .unwrap_or_else(|_| json!({"ok":false,"error":"VM owner join failed"}));
        report["updates_submitted"] = json!(self.submitted);
        report["delivery_stage_timings"] = json!(self.stage_timings);
        report["no_op_receipts"] = json!(self.no_op_receipts);
        report["compacted_received_nodes"] = json!(self.compacted_nodes);
        report
    }
}
impl Drop for LiveRuntime {
    fn drop(&mut self) {
        self.mailbox.close();
        if let Some(owner) = self.owner.take() {
            let _ = owner.join();
        }
    }
}

fn observe_integrity_response(
    slot: &Arc<Mutex<Option<SessionIntegrityObserver>>>,
    response: &Value,
) {
    let Ok(guard) = slot.lock() else { return };
    let Some(observer) = guard.as_ref() else {
        return;
    };
    observer.observe_vm_response("root", response);
    if let Some(actors) = response.get("actor_runtime").and_then(Value::as_array) {
        for actor in actors {
            let Some(id) = actor.get("actor_id").and_then(Value::as_str) else {
                continue;
            };
            if actor.get("vm_instantiated").and_then(Value::as_bool) == Some(true) {
                // Actor IDs can be reused after a VM is destroyed. The native
                // generation belongs to that actual World, not to a reply count.
                let Some(generation) = actor
                    .get("runtime_instance_generation")
                    .and_then(Value::as_u64)
                else {
                    observer.observe_vm_response("actor_missing_generation", &Value::Null);
                    continue;
                };
                observer.observe_vm_response(&format!("actor:{id}:{generation}"), actor);
            }
        }
    }
}

fn forward_remote_values(
    vm: &mut Runtime,
    shared: &Arc<Mutex<Vec<Value>>>,
    kind: &str,
    take: fn(&mut Runtime) -> Vec<Value>,
) -> Result<(), String> {
    let mut pending = shared
        .lock()
        .map_err(|_| format!("Remote {kind} queue poisoned"))?;
    let values = take(vm);
    if pending.len() + values.len() > 512 {
        return Err(format!("Remote {kind} queue limit exceeded"));
    }
    pending.extend(values);
    Ok(())
}

fn forward_remote_client_replies(
    vm: &mut Runtime,
    remote_client_replies: &Arc<Mutex<Vec<Value>>>,
) -> Result<(), String> {
    forward_remote_values(
        vm,
        remote_client_replies,
        "client reply",
        Runtime::take_remote_client_replies,
    )
}

fn forward_remote_server_events(
    vm: &mut Runtime,
    remote_server_events: &Arc<Mutex<Vec<Value>>>,
) -> Result<(), String> {
    forward_remote_values(
        vm,
        remote_server_events,
        "server event",
        Runtime::take_remote_server_events,
    )
}

fn forward_movement_intents(
    vm: &mut Runtime,
    movement_intents: &Arc<Mutex<Vec<Value>>>,
) -> Result<(), String> {
    let mut pending = movement_intents
        .lock()
        .map_err(|_| "Movement intent queue poisoned")?;
    // Leave overflow on the VM owner until the physics thread makes room.
    // Draining first and then checking capacity would lose accepted commands.
    let available = crate::movement_queue::PENDING_LIMIT.saturating_sub(pending.len());
    pending.extend(vm.take_movement_intents_up_to(available));
    Ok(())
}

fn forward_remote_server_calls(
    vm: &mut Runtime,
    remote_server: &Arc<Mutex<RemoteServerState>>,
) -> Result<(), String> {
    let calls = vm.take_remote_server_calls();
    let active = vm.active_remote_server_requests().into_iter().collect();
    let mut state = remote_server
        .lock()
        .map_err(|_| "Remote server state poisoned")?;
    if state.calls.len() + calls.len() > 512 {
        return Err("RemoteFunction call queue limit exceeded".into());
    }
    state.active = active;
    state.calls.extend(calls);
    Ok(())
}

fn forward_remote_io(
    vm: &mut Runtime,
    remote_client_replies: &Arc<Mutex<Vec<Value>>>,
    remote_server_events: &Arc<Mutex<Vec<Value>>>,
    movement_intents: &Arc<Mutex<Vec<Value>>>,
    remote_server: &Arc<Mutex<RemoteServerState>>,
) -> Result<(), String> {
    forward_remote_client_replies(vm, remote_client_replies)?;
    forward_remote_server_events(vm, remote_server_events)?;
    forward_movement_intents(vm, movement_intents)?;
    forward_remote_server_calls(vm, remote_server)
}

fn deliver_remote_server_results(
    vm: &mut Runtime,
    remote_server: &Arc<Mutex<RemoteServerState>>,
    timeout_ms: u32,
) -> Result<Option<Value>, String> {
    let results = {
        let mut state = remote_server
            .lock()
            .map_err(|_| "Remote server state poisoned")?;
        std::mem::take(&mut state.results)
    };
    if results.is_empty() {
        return Ok(None);
    }
    vm.complete_remote_server_results(results, timeout_ms)
        .map(Some)
}

#[cfg(feature = "rust-host")]
mod remote_pose_apply {
    use super::RemotePhysicsPoseUpdate;
    use crate::rust_host::{
        actors,
        joint_graph::{Graph, Scope},
        lua_api::Lua,
        world::{self, NodeData, WorldRef},
    };
    use serde_json::{json, Value};
    use std::time::{SystemTime, UNIX_EPOCH};

    const REMOTE_POSE_REV_KEY: &str = "__RemotePhysicsLocalRevision";
    const REMOTE_POSE_META_KEY: &str = "__RemotePhysicsMeta";
    const MAX_REBASED_LIMBS: usize = 64;
    const SYNC_KEYS: &[&str] = &[
        "CFrame",
        "Position",
        "Orientation",
        "Rotation",
        "AssemblyLinearVelocity",
        "AssemblyAngularVelocity",
        REMOTE_POSE_REV_KEY,
        REMOTE_POSE_META_KEY,
    ];

    fn now_seconds() -> f64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0.0, |d| d.as_secs_f64())
    }

    fn wire_selector_matrix(selector: u64) -> Option<[f64; 9]> {
        if !(1..=36).contains(&selector) {
            return None;
        }
        let code = (selector - 1) as usize;
        let axes: [[f64; 3]; 6] = [
            [1.0, 0.0, 0.0],
            [0.0, 1.0, 0.0],
            [0.0, 0.0, 1.0],
            [-1.0, 0.0, 0.0],
            [0.0, -1.0, 0.0],
            [0.0, 0.0, -1.0],
        ];
        let first = axes[code / 6];
        let second = axes[code % 6];
        let dot = first[0] * second[0] + first[1] * second[1] + first[2] * second[2];
        if dot != 0.0 {
            return None;
        }
        let cross = [
            first[1] * second[2] - first[2] * second[1],
            first[2] * second[0] - first[0] * second[2],
            first[0] * second[1] - first[1] * second[0],
        ];
        Some([
            first[0], second[0], cross[0], first[1], second[1], cross[1], first[2], second[2],
            cross[2],
        ])
    }

    fn parse_cframe_json(value: &Value) -> Option<([f64; 3], [f64; 9])> {
        let raw = value.get("$cframe").unwrap_or(value);
        let p = raw.get("position").and_then(Value::as_array)?;
        if p.len() != 3 {
            return None;
        }
        let mut pos = [0.0; 3];
        for (dst, src) in pos.iter_mut().zip(p) {
            *dst = src.as_f64().filter(|n| n.is_finite())?;
        }
        if let Some(r) = raw.get("rotation").and_then(Value::as_array) {
            if r.len() != 9 {
                return None;
            }
            let mut rot = [0.0; 9];
            for (dst, src) in rot.iter_mut().zip(r) {
                *dst = src.as_f64().filter(|n| n.is_finite())?;
            }
            return Some((pos, rot));
        }
        if let Some(id) = raw
            .get("rotation_id")
            .or_else(|| raw.get("rotation_selector"))
            .and_then(Value::as_u64)
        {
            if let Some(rot) = wire_selector_matrix(id) {
                return Some((pos, rot));
            }
        }
        None
    }

    fn decode_node_cframe(ctx: &WorldRef, id: &str) -> Option<([f64; 3], [f64; 9])> {
        let cf = world::get_property(ctx, id, "CFrame").ok()?;
        parse_cframe_json(&cf)
    }

    fn euler_angles(rotation: [f64; 9], yxz: bool) -> [f64; 3] {
        let (x, y, z) = if yxz {
            let x = (-rotation[5]).clamp(-1.0, 1.0).asin();
            if x.cos().abs() > 1e-7 {
                (
                    x,
                    rotation[2].atan2(rotation[8]),
                    rotation[3].atan2(rotation[4]),
                )
            } else {
                (x, (-rotation[6]).atan2(rotation[0]), 0.0)
            }
        } else {
            let y = rotation[2].clamp(-1.0, 1.0).asin();
            if y.cos().abs() > 1e-7 {
                (
                    (-rotation[5]).atan2(rotation[8]),
                    y,
                    (-rotation[1]).atan2(rotation[0]),
                )
            } else {
                (rotation[7].atan2(rotation[4]), y, 0.0)
            }
        };
        [x.to_degrees(), y.to_degrees(), z.to_degrees()]
    }

    fn mul_mat3(a: [f64; 9], b: [f64; 9]) -> [f64; 9] {
        let mut out = [0.0; 9];
        for i in 0..3 {
            for j in 0..3 {
                out[i * 3 + j] =
                    a[i * 3] * b[j] + a[i * 3 + 1] * b[3 + j] + a[i * 3 + 2] * b[6 + j];
            }
        }
        out
    }

    fn transpose_mat3(m: [f64; 9]) -> [f64; 9] {
        [m[0], m[3], m[6], m[1], m[4], m[7], m[2], m[5], m[8]]
    }

    fn mat3_vec3(m: [f64; 9], v: [f64; 3]) -> [f64; 3] {
        [
            m[0] * v[0] + m[1] * v[1] + m[2] * v[2],
            m[3] * v[0] + m[4] * v[1] + m[5] * v[2],
            m[6] * v[0] + m[7] * v[1] + m[8] * v[2],
        ]
    }

    fn cross(a: [f64; 3], b: [f64; 3]) -> [f64; 3] {
        [
            a[1] * b[2] - a[2] * b[1],
            a[2] * b[0] - a[0] * b[2],
            a[0] * b[1] - a[1] * b[0],
        ]
    }

    fn is_descendant_in_world(ctx: &WorldRef, id: &str, ancestor: &str) -> bool {
        if id == ancestor {
            return true;
        }
        let w = ctx.borrow();
        let mut cur = w.nodes.live_parent(id);
        for _ in 0..64 {
            let Some(p) = cur else {
                return false;
            };
            if p == ancestor {
                return true;
            }
            cur = w.nodes.live_parent(&p);
        }
        false
    }

    fn model_has_explicit_pivot(
        data: &NodeData,
        _: Option<&crate::engine_world_projection::ProjectedNode>,
    ) -> bool {
        data.local_overrides.contains_key("WorldPivot")
            || data
                .local_overrides
                .contains_key(world::EXPLICIT_PIVOT)
    }

    fn needs_pin_inspection(
        data: &NodeData,
        _: Option<&crate::engine_world_projection::ProjectedNode>,
    ) -> bool {
        data.local_overrides.contains_key("CFrame")
            && data
                .local_overrides
                .get(REMOTE_POSE_REV_KEY)
                .and_then(Value::as_u64)
                != Some(data.local_revision)
    }

    /// True if a script explicitly pinned this part's CFrame (or its parent
    /// Model's pivot via `PivotTo` / `MoveTo`), while tolerating in-VM
    /// velocity dead-reckoning steps between network packets.
    fn is_script_pinned(ctx: &WorldRef, id: &str, now_secs: f64) -> bool {
        {
            let w = ctx.borrow();
            if let Some(parent) = w.nodes.live_parent(id) {
                if w.nodes.class_name(&parent) == Some("Model")
                    && w.nodes.local_data_matches(&parent, model_has_explicit_pivot)
                {
                    return true;
                }
            }
            if !w.nodes.local_data_matches(id, needs_pin_inspection) {
                return false;
            }
        }
        let w = ctx.borrow();
        w.nodes
            .with_node(id, |node| {
                let Some(meta) = node
                    .local_overrides
                    .get(REMOTE_POSE_META_KEY)
                    .and_then(Value::as_array)
                    .filter(|arr| arr.len() == 7)
                else {
                    // CFrame override exists without remote-physics metadata: script-authored!
                    return true;
                };
                let mut m = [0.0; 7];
                for (dst, src) in m.iter_mut().zip(meta) {
                    let Some(val) = src.as_f64().filter(|n| n.is_finite()) else {
                        return true;
                    };
                    *dst = val;
                }
                let [px, py, pz, vx, vy, vz, ts] = m;
                let speed_sq = vx * vx + vy * vy + vz * vz;
                if speed_sq < 1e-6 {
                    // Stationary remote part had its CFrame modified locally -> script teleport!
                    return true;
                }
                let Some((cur_pos, _)) = node
                    .local_overrides
                    .get("CFrame")
                    .and_then(parse_cframe_json)
                else {
                    return true;
                };
                let dt = (now_secs - ts).clamp(0.0, 0.5);
                let exp_x = px + vx * dt;
                let exp_z = pz + vz * dt;
                let horiz_err = (cur_pos[0] - exp_x).hypot(cur_pos[2] - exp_z);
                let speed_xz = vx.hypot(vz);
                if horiz_err > speed_xz * 0.05 + 0.5 || (cur_pos[1] - (py + vy * dt)).abs() > 8.0 {
                    return true;
                }
                false
            })
            .unwrap_or(false)
    }

    fn is_live_server_basepart(ctx: &WorldRef, id: &str) -> bool {
        let live_and_server = {
            let w = ctx.borrow();
            w.nodes.is_live(id)
                && w.nodes
                    .with_node(id, |n| n.server_owned)
                    .unwrap_or(false)
        };
        live_and_server && world::is_a(ctx, id, "BasePart") && !world::is_a(ctx, id, "Terrain")
    }

    fn is_unanchored(ctx: &WorldRef, id: &str) -> bool {
        world::get_property(ctx, id, "Anchored")
            .ok()
            .and_then(|v| v.as_bool())
            != Some(true)
    }

    fn collect_character_limbs(ctx: &WorldRef, root_id: &str) -> Vec<String> {
        let mut limbs = Vec::new();
        let mut seen = std::collections::HashSet::from([root_id.to_owned()]);
        if let Ok(graph) = Graph::build(ctx, Scope::Rigid) {
            if let Ok(connected) = graph.connected(root_id, true) {
                for id in connected {
                    if limbs.len() >= MAX_REBASED_LIMBS {
                        break;
                    }
                    if seen.insert(id.clone()) {
                        limbs.push(id);
                    }
                }
            }
        }
        let parent_model = {
            let w = ctx.borrow();
            w.nodes
                .live_parent(root_id)
                .filter(|p| w.nodes.class_name(p) == Some("Model"))
        };
        if let Some(model_id) = parent_model {
            let children = {
                let w = ctx.borrow();
                let kids = w.live_children(&model_id);
                let is_character = kids
                    .iter()
                    .any(|k| w.nodes.class_name(k) == Some("Humanoid"))
                    || w.nodes.class_ids("Player").iter().any(|pid| {
                        w.nodes
                            .with_node(pid, |p| {
                                world::node_property(p, "Character")
                                    .and_then(|v| {
                                        v.get("$ref").and_then(Value::as_str).map(str::to_owned)
                                    })
                                    .as_deref()
                                    == Some(model_id.as_str())
                            })
                            .unwrap_or(false)
                    });
                if is_character {
                    kids
                } else {
                    Vec::new()
                }
            };
            for child_id in children {
                if limbs.len() >= MAX_REBASED_LIMBS {
                    break;
                }
                if seen.contains(&child_id) {
                    continue;
                }
                if is_live_server_basepart(ctx, &child_id) && is_unanchored(ctx, &child_id) {
                    seen.insert(child_id.clone());
                    limbs.push(child_id);
                }
            }
        }
        limbs
    }

    #[allow(clippy::too_many_arguments)]
    fn write_engine_part_pose(
        ctx: &WorldRef,
        id: &str,
        pos: [f64; 3],
        rot: [f64; 9],
        linear: [f64; 3],
        angular: [f64; 3],
        now_secs: f64,
        touched: &mut Vec<String>,
    ) -> Result<(), String> {
        let rev = ctx.borrow().nodes.local_revision(id).unwrap_or(0);
        let fields = [
            ("CFrame", json!({"$cframe": {"position": pos, "rotation": rot}})),
            ("Position", json!({"$vector3": pos})),
            ("Orientation", json!({"$vector3": euler_angles(rot, true)})),
            ("Rotation", json!({"$vector3": euler_angles(rot, false)})),
            ("AssemblyLinearVelocity", json!({"$vector3": linear})),
            ("AssemblyAngularVelocity", json!({"$vector3": angular})),
            (REMOTE_POSE_REV_KEY, json!(rev)),
            (
                REMOTE_POSE_META_KEY,
                json!([pos[0], pos[1], pos[2], linear[0], linear[1], linear[2], now_secs]),
            ),
        ];
        for (key, value) in fields {
            world::set_engine_property(ctx, id, key, value, None).map_err(|e| e.to_string())?;
        }
        touched.push(id.to_owned());
        Ok(())
    }

    pub(super) fn apply(
        lua: &Lua,
        ctx: &WorldRef,
        poses: &[RemotePhysicsPoseUpdate],
    ) -> Result<usize, String> {
        let now_secs = now_seconds();
        let local_player = ctx
            .borrow()
            .snapshot
            .get("local_player")
            .and_then(Value::as_str)
            .map(str::to_owned);
        let local_char = local_player.as_deref().and_then(|pid| {
            world::get_property(ctx, pid, "Character")
                .ok()
                .and_then(|v| v.get("$ref").and_then(Value::as_str).map(str::to_owned))
        });

        let mut roots_applied = 0usize;
        let mut touched_ids = Vec::new();

        for pose in poses {
            if !is_live_server_basepart(ctx, &pose.id) {
                continue;
            }
            if local_char
                .as_deref()
                .is_some_and(|own_char| is_descendant_in_world(ctx, &pose.id, own_char))
            {
                continue;
            }
            if is_script_pinned(ctx, &pose.id, now_secs) {
                continue;
            }
            let (world_pos, world_rot) = if let Some(ref_id) = pose.reference_id.as_deref() {
                let Some((ref_pos, ref_rot)) = decode_node_cframe(ctx, ref_id) else {
                    continue;
                };
                let rel = mat3_vec3(ref_rot, pose.position);
                (
                    [
                        ref_pos[0] + rel[0],
                        ref_pos[1] + rel[1],
                        ref_pos[2] + rel[2],
                    ],
                    mul_mat3(ref_rot, pose.rotation),
                )
            } else {
                (pose.position, pose.rotation)
            };
            if !world_pos.iter().all(|v| v.is_finite()) || !world_rot.iter().all(|v| v.is_finite())
            {
                continue;
            }

            let old_root = decode_node_cframe(ctx, &pose.id);
            let limbs = if old_root.is_some() {
                collect_character_limbs(ctx, &pose.id)
            } else {
                Vec::new()
            };

            write_engine_part_pose(
                ctx,
                &pose.id,
                world_pos,
                world_rot,
                pose.linear_velocity,
                pose.angular_velocity,
                now_secs,
                &mut touched_ids,
            )?;
            roots_applied += 1;

            if let Some((old_pos, old_rot)) = old_root {
                let delta_rot = mul_mat3(world_rot, transpose_mat3(old_rot));
                for limb_id in limbs {
                    if !is_live_server_basepart(ctx, &limb_id)
                        || !is_unanchored(ctx, &limb_id)
                        || is_script_pinned(ctx, &limb_id, now_secs)
                    {
                        continue;
                    }
                    let Some((limb_pos, limb_rot)) = decode_node_cframe(ctx, &limb_id) else {
                        continue;
                    };
                    let offset = [
                        limb_pos[0] - old_pos[0],
                        limb_pos[1] - old_pos[1],
                        limb_pos[2] - old_pos[2],
                    ];
                    let rotated_offset = mat3_vec3(delta_rot, offset);
                    let next_pos = [
                        world_pos[0] + rotated_offset[0],
                        world_pos[1] + rotated_offset[1],
                        world_pos[2] + rotated_offset[2],
                    ];
                    let next_rot = mul_mat3(delta_rot, limb_rot);
                    let omega_r = cross(pose.angular_velocity, rotated_offset);
                    let limb_linear = [
                        pose.linear_velocity[0] + omega_r[0],
                        pose.linear_velocity[1] + omega_r[1],
                        pose.linear_velocity[2] + omega_r[2],
                    ];
                    if !next_pos.iter().all(|v| v.is_finite())
                        || !next_rot.iter().all(|v| v.is_finite())
                        || !limb_linear.iter().all(|v| v.is_finite())
                    {
                        continue;
                    }
                    write_engine_part_pose(
                        ctx,
                        &limb_id,
                        next_pos,
                        next_rot,
                        limb_linear,
                        pose.angular_velocity,
                        now_secs,
                        &mut touched_ids,
                    )?;
                }
            }
        }

        if !touched_ids.is_empty() {
            world::refresh_derived_properties(lua).map_err(|e| e.to_string())?;
            if actors::memory_used(lua) > 0 {
                let snapshots = touched_ids
                    .iter()
                    .map(|id| {
                        let vals = SYNC_KEYS
                            .iter()
                            .filter_map(|key| {
                                world::get_property(ctx, id, key)
                                    .ok()
                                    .map(|v| (*key, v))
                            })
                            .collect::<Vec<_>>();
                        (id.as_str(), vals)
                    })
                    .collect::<Vec<_>>();
                actors::for_each_actor(lua, |_, actor_lua, actor_world, _| {
                    for (id, vals) in &snapshots {
                        if !actor_world.borrow().nodes.is_live(id)
                            || !world::is_a(actor_world, id, "BasePart")
                        {
                            continue;
                        }
                        for (key, value) in vals {
                            world::set_engine_property(actor_world, id, key, value.clone(), None)?;
                        }
                    }
                    world::refresh_derived_properties(actor_lua)
                })
                .map_err(|e| e.to_string())?;
            }
        }

        Ok(roots_applied)
    }
}

fn deliver_remote_physics_poses(
    vm: &mut Runtime,
    pending: &Arc<Mutex<PhysicsFeedbackQueue>>,
) -> Result<u64, String> {
    let poses = {
        let mut slot = pending
            .lock()
            .map_err(|_| "Physics feedback queue poisoned")?;
        slot.take_remote_poses()
    };
    if poses.is_empty() {
        return Ok(0);
    }
    #[cfg(feature = "rust-host")]
    {
        Ok(vm
            .with_host_world(|lua, ctx| remote_pose_apply::apply(lua, ctx, &poses))?
            .unwrap_or(0) as u64)
    }
    #[cfg(not(feature = "rust-host"))]
    {
        let _ = vm;
        Ok(0)
    }
}

fn deliver_physics_feedback(
    vm: &mut Runtime,
    pending: &Arc<Mutex<PhysicsFeedbackQueue>>,
    sequence: u64,
) -> Result<bool, String> {
    let item = {
        let mut slot = pending
            .lock()
            .map_err(|_| "Physics feedback queue poisoned")?;
        slot.take_ready(sequence)
    };
    let Some(feedback) = item else {
        return Ok(false);
    };
    let mut feedback = feedback;
    let poses = feedback
        .as_object_mut()
        .and_then(|value| value.remove("engine_poses"));
    let mut command = json!({"op":"physics_feedback","feedback":feedback,"timeout_ms":10});
    if let Some(poses) = poses {
        command["engine_poses"] = poses;
    }
    let response = vm.call(command)?;
    successful(&response)?;
    if response["engine_pose_result"]["status"] == "stale_character" {
        pending.lock().map_err(|_| "Physics feedback queue poisoned")?.stale_character += 1;
        return Ok(false);
    }
    Ok(true)
}

fn vm_loop(
    queue: &Mailbox,
    config: RuntimeConfig,
    integrity: &Arc<Mutex<Option<SessionIntegrityObserver>>>,
    remote_client_replies: &Arc<Mutex<Vec<Value>>>,
    remote_server_events: &Arc<Mutex<Vec<Value>>>,
    movement_intents: &Arc<Mutex<Vec<Value>>>,
    physics_feedback: &Arc<Mutex<PhysicsFeedbackQueue>>,
    remote_server: &Arc<Mutex<RemoteServerState>>,
) -> Value {
    // A yielded authored job resumes inside update/poll requests. Keep its
    // execution slice consistent with submission; a 5 ms maintenance request
    // otherwise terminates legitimate work such as cloning a live Instance.
    // This VM thread remains separate from the network receive owner.
    const VM_SLICE_MS: u32 = 50;
    let mut dashboard = config.dashboard.clone().map(crate::dashboard::DashboardPump::new);
    let source_hash = format!("{:x}", Sha256::digest(config.source.as_bytes()));
    let mut source = Some(config.source);
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap();
    let mut script_catalog = crate::script_catalog::Catalog::new(root, config.pinned_session_code);
    let mut vm = None::<Runtime>;
    let mut job = None;
    let mut submission_error = None;
    let mut ready = false;
    let mut bound = false;
    let mut packets_applied = 0;
    let mut batches = 0;
    let mut initializations = 0;
    let mut shared_frames = 0;
    let mut physics_feedback_applied = 0u64;
    let mut remote_physics_poses_applied = 0u64;
    let mut sequence = 0u64;
    let mut shared_drain = SharedDrainBudget::default();
    let mut stage_timings = std::collections::BTreeMap::<&'static str, crate::stage_timing::StageTiming>::new();
    let result = (|| -> Result<(), String> {
        while let Some(batch) = queue.next_queued_with_wait(
            vm.as_ref()
                .map_or(Duration::from_millis(20), Runtime::idle_poll_interval),
        )? {
            crate::memory_maintenance::between_batches();
            let _completion = (!batch.is_empty()).then(|| BatchCompletion(queue));
            if let Some(vm) = vm.as_mut() {
                if let Some(dashboard) = dashboard.as_mut() {
                    dashboard.poll(vm, ready && bound)?;
                }
                if let Some(response) =
                    deliver_remote_server_results(vm, remote_server, VM_SLICE_MS)?
                {
                    shared_drain.observe(false, Instant::now());
                    observe_integrity_response(integrity, &response);
                    forward_remote_io(
                        vm,
                        remote_client_replies,
                        remote_server_events,
                        movement_intents,
                        remote_server,
                    )?;
                    successful(&response)?;
                }
            }
            if batch.is_empty() {
                if let Some(vm) = vm.as_mut() {
                    physics_feedback_applied +=
                        u64::from(deliver_physics_feedback(vm, physics_feedback, sequence)?);
                    remote_physics_poses_applied +=
                        deliver_remote_physics_poses(vm, physics_feedback)?;
                    let response = vm.poll_with_budget(VM_SLICE_MS)?;
                    shared_drain.observe(false, Instant::now());
                    observe_integrity_response(integrity, &response);
                    forward_remote_io(
                        vm,
                        remote_client_replies,
                        remote_server_events,
                        movement_intents,
                        remote_server,
                    )?;
                    successful(&response)?;
                }
                continue;
            }
            let frames = if batch
                .first()
                .is_some_and(|queued| matches!(queued.frame, Frame::SharedDelta(..)))
            {
                batch
                    .into_iter()
                    .map(|queued| (queued.frame, 1usize, queued.charge))
                    .collect::<Vec<_>>()
            } else {
                let first_charge = batch[0].charge;
                let (merged, count) =
                    merge(batch.into_iter().map(|queued| queued.frame).collect())?;
                vec![(merged, count, first_charge)]
            };
            let frame_count = frames.len();
            for (frame_index, (frame, count, frame_charge)) in frames.into_iter().enumerate() {
            let final_frame = frame_index + 1 == frame_count;
            let continuable_shared =
                matches!(&frame, Frame::SharedDelta(..)) && frame_charge < LARGE_SHARED_BYTES;
            let (initialization, mut value, view) = frame.into_parts()?;
            if let Some(view) = view.as_ref() {
                if let Some(catalog) = script_catalog.update(view, &value, initialization)? {
                    value["script_sources"] = catalog;
                }
            }
            if initialization && config.pinned_session_code {
                value["builtin_player_scripts"] = crate::runtime_sources::load_builtin_player_scripts(root)
                    .map_err(|e|e.to_string())?;
            }
            shared_frames += usize::from(view.is_some());
            if initialization {
                let snapshot = value;
                if vm.is_some() {
                    return Err("duplicate VM initialization".into());
                }
                ready = snapshot["initial_replication_complete"] == true;
                bound = snapshot["local_player"].is_string();
                sequence = snapshot["sequence"].as_u64().unwrap_or(0);
                vm = Some(Runtime::with_animation_backend(snapshot, config.memory,
                    config.animation_backend.clone().unwrap_or_else(crate::animation_assets::default_backend), view.as_ref())?);
                initializations += 1;
            } else {
                let delta = value;
                ready |= delta["initial_replication_complete"] == true;
                if delta.get("local_player").is_some() {
                    bound = delta["local_player"].is_string();
                }
                sequence = delta["sequence"]
                    .as_u64()
                    .ok_or("VM delta sequence missing")?;
                let mut command = json!({"op":"update","timeout_ms":VM_SLICE_MS});
                let more_shared = continuable_shared && delta.get("local_player").is_none()
                    && (!final_frame || queue.next_shared_compatible(&delta)?);
                if cfg!(feature = "rust-host") && more_shared && shared_drain.permits(Instant::now()) {
                    command["defer_script_step"] = json!(true);
                }
                command["delta"] = delta;
                let runtime = vm.as_mut().ok_or("VM update before initialization")?;
                let stage = Instant::now();
                let response = match view.as_ref() {
                    Some(view) => runtime.call_with_shared_world(command, view)?,
                    None => runtime.call(command)?,
                };
                stage_timings.entry("vm_update").or_default().observe(stage);
                shared_drain.observe(response["script_step_deferred"] == true, stage);
                if response["script_step_deferred"] != true {
                    observe_integrity_response(integrity, &response);
                }
                forward_remote_io(
                    vm.as_mut().unwrap(),
                    remote_client_replies,
                    remote_server_events,
                    movement_intents,
                    remote_server,
                )?;
                successful(&response)?;
                batches += 1;
            }
            packets_applied += count;
            physics_feedback_applied += u64::from(deliver_physics_feedback(
                vm.as_mut().unwrap(),
                physics_feedback,
                sequence,
            )?);
            remote_physics_poses_applied +=
                deliver_remote_physics_poses(vm.as_mut().unwrap(), physics_feedback)?;
            if final_frame && ready && bound {
                if let Some(source) = source.take() {
                    let mut command = json!({"op":"execute","timeout_ms":VM_SLICE_MS,
                        "resume_across_frames":true});
                    command["source"] = json!(source);
                    let response = vm.as_mut().unwrap().call(command)?;
                    shared_drain.observe(false, Instant::now());
                    observe_integrity_response(integrity, &response);
                    forward_remote_io(
                        vm.as_mut().unwrap(),
                        remote_client_replies,
                        remote_server_events,
                        movement_intents,
                        remote_server,
                    )?;
                    job = response["job_id"].as_u64();
                    if response["state_lost"] == true {
                        return Err("authored script lost the VM state".into());
                    }
                    if job.is_none() && response["ok"] == false {
                        // A compile/ordinary Lua error belongs to this script,
                        // not the live receive owner. Continue applying data.
                        submission_error = Some(response);
                    } else if job.is_none() {
                        return Err("submitted source has no job id".into());
                    }
                }
            }
            }
        }
        // The last delta may leave the authored coroutine ready after its
        // slice ends. Closing the receive queue must not discard that work.
        // Drain only runnable work, with a bounded grace period; don't wait
        // for timers, user input, or a server reply after the queue closes.
        if let (Some(vm), Some(job)) = (vm.as_mut(), job) {
            let deadline = Instant::now() + Duration::from_millis(100);
            while Instant::now() < deadline
                && vm.status(job).ok().is_some_and(|status| {
                    status["completed"] != true && status["scheduler_state"] == "ready"
                })
            {
                let response = vm.poll_with_budget(5)?;
                successful(&response)?;
                observe_integrity_response(integrity, &response);
                forward_remote_io(vm, remote_client_replies, remote_server_events,
                    movement_intents, remote_server)?;
            }
        }
        Ok(())
    })();
    let mut report = json!({"ok":result.is_ok(),"initialized":vm.is_some(),"source_sha256":source_hash,
        "source_completed_successfully":false,
        "source_submitted":job.is_some(),"snapshot_initializations":initializations,"updates_applied":packets_applied,
        "shared_world_frames_applied":shared_frames,"physics_feedback_applied":physics_feedback_applied,
        "update_batches":batches,"last_applied_sequence":sequence,"initial_replication_complete":ready,
        "local_player_bound":bound,"engine_logic_still_native":!cfg!(feature = "rust-host"),
        "engine_host":if cfg!(feature = "rust-host") { "rust" } else { "legacy_cpp" }});
    report["script_catalog"] = script_catalog.report();
    report["vm_stage_timings"] = json!(stage_timings);
    report["remote_physics_poses_applied"] = json!(remote_physics_poses_applied);
    if let Ok(queue) = physics_feedback.lock() {
        report["physics_feedback_submitted"] = json!(queue.submitted);
        report["physics_feedback_coalesced"] = json!(queue.coalesced);
        report["physics_feedback_deferred"] = json!(queue.deferred);
        report["physics_feedback_stale_character"] = json!(queue.stale_character);
        report["physics_move_to_events_pending"] = json!(queue.move_to_events.len());
        report["physics_feedback_pending"] = json!(usize::from(queue.next.is_some()) + usize::from(queue.latest.is_some()));
        report["remote_physics_poses_submitted"] = json!(queue.remote_poses_submitted);
        report["remote_physics_poses_coalesced"] = json!(queue.remote_poses_coalesced);
        report["remote_physics_poses_pending"] = json!(queue.remote_poses.len());
    }
    if let Some(vm) = vm.as_mut() {
        if let Some(job) = job {
            let status = vm
                .status(job)
                .unwrap_or_else(|_| json!({"ok":false,"error":"script result unavailable"}));
            report["source_completed_successfully"] =
                json!(status["ok"] == true && status["completed"] == true);
            report["script_result"] = status;
        } else if let Some(error) = submission_error {
            report["script_result"] = error;
        }
        report["runtime"] = vm.summary();
        // Preserve the bounded event history, including actual script test
        // output. Process completion alone is not a compatibility result.
        report["events"] = vm.events(0);
        report["remote_client_replies"] = json!(remote_client_replies.lock().unwrap().clone());
        vm.close();
    }
    // Native diagnostics can contain script text/instance ids. Keep details in
    // this local report; the bot's formatter selects only numeric outcomes.
    if let Err(error) = result {
        report["error"] = json!(error);
    }
    report
}

#[cfg(test)]
mod tests {
    #[test]
    fn session_echo_statistics_reach_luau_without_invented_defaults() {
        use super::*;
        let sample = SessionRtt::default();
        let other_session = SessionRtt::default();
        assert!(sample.statistics().is_none());
        sample.observe(f64::NAN);
        sample.observe(-1.0);
        assert!(sample.statistics().is_none());
        let mut vm = Runtime::new(json!({"version":1,"sequence":0,"nodes":[],"services":{}}),32).unwrap();
        let initial = vm.execute_control("local s=stats(); ping=s.Network.ServerStatsItem['Data Ping']; assert(s.Network==s.Network); assert(ping:IsA('StatsItem')); assert(#s:GetChildren()==1); assert(not pcall(Instance.new,'StatsItem')); return pcall(function() return ping:GetValue() end)".into(),100).unwrap();
        assert_eq!(initial["values"][0],false);
        for millis in [28.375, 41.25] {
            sample.observe(millis);
            let delta = json!({"version":1,"delta":true,"sequence":0,"actions":[],"session_stats":sample.statistics().unwrap()});
            successful(&vm.call(json!({"op":"update","timeout_ms":100,"delta":delta})).unwrap()).unwrap();
            let result = vm.execute_control("return ping:GetValue(),ping:GetValueString(),#stats().Network.ServerStatsItem:GetChildren()".into(),100).unwrap();
            assert_eq!(result["values"],json!([millis,format!("{millis:.3} ms"),1.]));
        }
        assert!(other_session.statistics().is_none());
        assert_eq!(sample.clone().statistics(),sample.statistics());
    }

    #[test]
    fn shared_drain_has_time_and_record_limits() {
        use super::*;
        let now = Instant::now();
        let mut budget = SharedDrainBudget::default();
        assert!(budget.permits(now));
        for _ in 0..31 { budget.observe(true, now); }
        assert!(!budget.permits(now));
        budget.observe(false, now);
        budget.observe(true, now);
        assert!(budget.permits(now + Duration::from_millis(31)));
        assert!(!budget.permits(now + Duration::from_millis(32)));
        budget.observe(false, now + Duration::from_millis(32));
        assert!(budget.permits(now + Duration::from_millis(32)));
    }

    #[test]
    fn continuing_receive_drain_keeps_binding_barriers() {
        use super::*;
        let queue = Mailbox::default();
        // An ordinary/non-shared record cannot continue a shared drain.
        queue.push(Frame::Delta(json!({"sequence":2}))).unwrap();
        assert!(!queue.next_shared_compatible(&json!({"sequence":1})).unwrap());
        assert!(!queue.next_shared_compatible(&json!({"local_player":"1:2"})).unwrap());
        queue.next().unwrap();
        let view = fixture_shared_view(&json!({"version":1,"sequence":0,"nodes":[]}));
        queue.push(Frame::SharedDelta(json!({"sequence":2,"actions":[]}),view.clone())).unwrap();
        assert!(queue.next_shared_compatible(&json!({"sequence":1})).unwrap());
        assert!(!queue.next_shared_compatible(&json!({"sequence":1,"initial_replication_complete":true})).unwrap());
        queue.next().unwrap();
        queue.push(Frame::SharedDelta(json!({"sequence":3,"local_player":"1:2"}),view.clone())).unwrap();
        assert!(!queue.next_shared_compatible(&json!({"sequence":2})).unwrap());
        queue.next().unwrap();
        queue.push(Frame::SharedDelta(json!({"sequence":4,"large":"x".repeat(LARGE_SHARED_BYTES)}),view)).unwrap();
        assert!(!queue.next_shared_compatible(&json!({"sequence":3})).unwrap());
    }

    use super::*;
    #[test]
    fn movement_backpressure_preserves_commands_until_physics_drains_them() {
        let snapshot = json!({"version":1,"sequence":0,
            "services":{"Workspace":"workspace"},"nodes":[
                {"id":"game","class_name":"DataModel","name":"Game","properties":{}},
                {"id":"workspace","class_name":"Workspace","name":"Workspace","parent":"game","properties":{}},
                {"id":"hum","class_name":"Humanoid","name":"Humanoid","parent":"workspace","properties":{}}
            ]});
        let view = fixture_shared_view(&snapshot);
        let mut vm = Runtime::new_with_shared_world(snapshot, 32, &view).unwrap();
        let queue = Arc::new(Mutex::new(Vec::new()));
        for _ in 0..3 {
            let result = vm.execute_control(
                "local h=workspace.Humanoid; for i=1,200 do h:Move(Vector3.new(1,0,0)) end".into(),
                100,
            ).unwrap();
            successful(&result).unwrap();
            forward_movement_intents(&mut vm, &queue).unwrap();
        }
        assert_eq!(queue.lock().unwrap().len(), 512);
        // This call used to drain the VM before reporting an overflow error.
        forward_movement_intents(&mut vm, &queue).unwrap();
        assert_eq!(queue.lock().unwrap().len(), 512);
        let mut observed = crate::movement_queue::take_batch(&mut queue.lock().unwrap());
        assert_eq!(observed.len(), 256);
        forward_movement_intents(&mut vm, &queue).unwrap();
        assert_eq!(queue.lock().unwrap().len(), 344);
        let next = crate::movement_queue::take_batch(&mut queue.lock().unwrap());
        assert_eq!(next.len(), 256);
        observed.extend(next);
        let last = crate::movement_queue::take_batch(&mut queue.lock().unwrap());
        assert_eq!(last.len(), 88);
        observed.extend(last);
        assert_eq!(observed.len(), 600);
        for (index, intent) in observed.iter().enumerate() {
            assert_eq!(intent["sequence"], index + 1);
            assert_eq!(intent["kind"], "Move");
        }
        assert!(vm.take_movement_intents().is_empty());
        assert!(queue.lock().unwrap().is_empty());
    }

    #[test]
    fn dashboard_commands_reach_the_live_vm_owner() {
        let control = crate::dashboard::DashboardControl::new();
        let config = RuntimeConfig::interactive(32, control.clone()).unwrap();
        let engine = LiveRuntime::new(config, "dashboard-fixture".into()).unwrap();
        let mut snapshot: Value = serde_json::from_str(include_str!(
            "../../tools/fixtures/rust-rewrite/compact/snapshot.json")).unwrap();
        snapshot["initial_replication_complete"] = json!(true);
        engine.mailbox.push(Frame::Init(snapshot)).unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        while !control.ready() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(control.ready(), "live VM did not accept dashboard commands");
        control.execute("return 6*7, game:GetService('Players').LocalPlayer ~= nil".into()).unwrap();
        let mut observed = false;
        while !observed && Instant::now() < deadline {
            observed = control.drain_events().iter().any(|event|
                event["reply"]["values"] == json!([42.0, true]));
            std::thread::sleep(Duration::from_millis(5));
        }
        let report = engine.finish();
        assert!(observed, "dashboard job never completed: {report}");
        assert_eq!(report["ok"], true, "{report}");
        assert!(!control.ready());
    }
    fn fixture_shared_view(snapshot: &Value) -> SharedProjectedWorldView {
        fixture_shared_store(&rove_client_core::world::WorldStore::from_snapshot(snapshot).unwrap())
    }
    fn fixture_shared_store(
        store: &rove_client_core::world::WorldStore,
    ) -> SharedProjectedWorldView {
        let schema = rove_client_core::schema::Schema {
            version: 3,
            flags: 0,
            enums: vec![],
            classes: vec![],
            properties: vec![],
            events: vec![],
            strings: vec![],
            names: vec![],
            lr_types: vec![],
            parent_property_id: 0,
            decoded_bytes: 0,
        };
        let context = ProjectionContext::new(&schema, HashMap::new()).unwrap();
        SharedWorldView::projected(store.view(), context)
    }
    #[test]
    fn compact_candidates_require_the_exact_create_record_and_cannot_lose_fallback_data() {
        let mut store = rove_client_core::world::WorldStore::from_snapshot(
            &json!({"version":1,"sequence":0,"nodes":[]}),
        )
        .unwrap();
        let full = json!({"version":1,"delta":true,"sequence":7,"actions":[
            {"sequence":7,"kind":"create","node":{"id":"p","class_name":"Part","name":"p","properties":{"Transparency":0.2}}}
        ]});
        store.apply_delta(&full).unwrap();
        let view = fixture_shared_store(&store);
        let mut header = full.clone();
        header["actions"][0]["node"]
            .as_object_mut()
            .unwrap()
            .remove("properties");
        assert!(compact_delta(&mut header.clone(), &view).is_err());
        let ids = vec!["p".into()];
        assert_eq!(
            compact_delta_with_candidates(&mut header.clone(), &view, &ids).unwrap(),
            1
        );
        let mut wrong_sequence = header.clone();
        wrong_sequence["actions"][0]["sequence"] = json!(6);
        assert!(compact_delta_with_candidates(&mut wrong_sequence, &view, &ids).is_err());
        let mut wrong_class = header.clone();
        wrong_class["actions"][0]["node"]["class_name"] = json!("Folder");
        assert!(compact_delta_with_candidates(&mut wrong_class, &view, &ids).is_err());
        assert!(
            compact_delta_with_candidates(&mut header.clone(), &view, &["missing".into()]).is_err()
        );
        assert!(compact_delta_with_candidates(
            &mut header.clone(),
            &view,
            &["p".into(), "p".into()]
        )
        .is_err());
        assert!(compact_delta_with_candidates(&mut full.clone(), &view, &ids).is_err());
        compact_delta_with_candidates(&mut header, &view, &ids).unwrap();
        assert_eq!(header["actions"][0]["node"]["_rust_shared_node"], true);
    }
    #[test]
    fn compact_headers_keep_metadata_and_ordered_intermediate_create_values() {
        let raw = json!({"version":1,"sequence":5,"nodes":[
            {"id":"a","class_name":"Part","name":"a","properties":{"Transparency":0.9},
                "origins":{"Transparency":"received"},"property_revisions":{"Transparency":4}},
            {"id":"b","class_name":"Part","name":"b","properties":{"Transparency":0.2},
                "origins":{"Transparency":"received"},"property_revisions":{"Transparency":2},
                "attributes":{"score":7},"collection_tags":["tag"]}]});
        let view = fixture_shared_view(&raw);
        let mut snapshot = raw.clone();
        assert_eq!(compact_snapshot(&mut snapshot, &view).unwrap(), 2);
        assert!(snapshot["nodes"][1].get("properties").is_none());
        assert!(snapshot["nodes"][1].get("origins").is_none());
        assert_eq!(snapshot["nodes"][1]["attributes"], json!({"score":7}));
        assert_eq!(snapshot["nodes"][1]["collection_tags"], json!(["tag"]));
        let mut delta = json!({"sequence":5,"actions":[
            {"kind":"create","sequence":1,"node":{"id":"a","class_name":"Part","name":"a","properties":{"Transparency":0.1}}},
            {"kind":"create","sequence":2,"node":raw["nodes"][1]},
            {"kind":"set","sequence":3,"id":"a","fields":{"Transparency":0.9}},
            {"kind":"create","sequence":4,"node":{"id":"removed","class_name":"Part","name":"removed","properties":{}}},
            {"kind":"remove","sequence":5,"id":"removed"}]});
        assert_eq!(compact_delta(&mut delta, &view).unwrap(), 1);
        assert_eq!(
            delta["actions"][0]["node"]["properties"]["Transparency"],
            0.1
        );
        assert_eq!(delta["actions"][1]["node"]["_rust_shared_node"], true);
        assert!(delta["actions"][3]["node"]
            .get("_rust_shared_node")
            .is_none());
        delta["sequence"] = json!(6);
        assert!(compact_delta(&mut delta, &view).is_err());
    }
    #[test]
    fn shared_revisions_are_not_merged_and_have_a_separate_queue_bound() {
        let view = fixture_shared_view(&json!({"version":1,"nodes":[]}));
        let queue = Arc::new(Mailbox::default());
        let frame = || Frame::SharedDelta(json!({"sequence":1,"actions":[]}), view.clone());
        assert!(!mergeable(&frame(), &frame()));
        for _ in 0..SHARED_QUEUE_RECORDS {
            queue.push(frame()).unwrap();
        }
        let sender = queue.clone();
        let next = frame();
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        let thread = thread::spawn(move || {
            done_tx.send(sender.push(next)).unwrap();
        });
        assert!(done_rx.recv_timeout(Duration::from_millis(20)).is_err());
        let applied = queue.next().unwrap().unwrap().len();
        assert_eq!(applied, if cfg!(feature="rust-host") { SHARED_QUEUE_RECORDS } else {1});
        done_rx
            .recv_timeout(Duration::from_secs(1))
            .unwrap()
            .unwrap();
        thread.join().unwrap();
        queue.close();
        for _ in 0..SHARED_QUEUE_RECORDS + 1 - applied {
            assert_eq!(queue.next().unwrap().unwrap().len(), 1);
        }
        assert!(queue.next().unwrap().is_none());
    }
    #[test]
    fn packed_headers_preserve_values_and_backpressure_until_application_finishes() {
        let view = fixture_shared_view(&json!({"version":1,"sequence":1,"nodes":[]}));
        let value = json!({"version":1,"delta":true,"sequence":1,"actions":[],
            "text":"héllo\n\u{0000}".repeat(LARGE_SHARED_BYTES / 4),
            "values":[-0.0,1.2345678901234567,u64::MAX,null,{"nested":[true,false]}]});
        for initialization in [false, true] {
            let frame = if initialization { Frame::SharedInit(value.clone(),view.clone()) }
                else { Frame::SharedDelta(value.clone(),view.clone()) };
            let charge = frame.charge();
            let packed = frame.pack(charge).unwrap();
            assert!(matches!(&packed, Frame::PackedShared { .. }));
            assert_eq!(packed.charge(), charge, "packing must preserve conservative queue accounting");
            let (initial, decoded, pinned) = packed.into_parts().unwrap();
            assert_eq!(initial,initialization);
            assert_eq!(decoded,value);
            assert_eq!(decoded["values"][0].as_f64().unwrap().to_bits(),(-0.0f64).to_bits());
            assert_eq!(pinned.unwrap().sequence(),1);
        }
        let queue = Arc::new(Mailbox::default());
        queue.push(Frame::SharedDelta(value.clone(),view.clone())).unwrap();
        let waiter = queue.clone();
        let (tx,rx) = std::sync::mpsc::channel();
        let worker = thread::spawn(move || { tx.send(waiter.wait_for_large_update()).unwrap(); });
        assert!(rx.recv_timeout(Duration::from_millis(20)).is_err());
        let mut batch = queue.next().unwrap().unwrap();
        assert!(rx.recv_timeout(Duration::from_millis(20)).is_err(), "popping a frame must not release the in-flight budget");
        assert_eq!(batch.pop().unwrap().into_parts().unwrap().1,value);
        drop(BatchCompletion(&queue));
        rx.recv_timeout(Duration::from_secs(1)).unwrap().unwrap();
        worker.join().unwrap();
        queue.push(Frame::SharedDelta(value,view)).unwrap();
        let waiter = queue.clone();
        let (tx,rx) = std::sync::mpsc::channel();
        let worker = thread::spawn(move || { tx.send(waiter.wait_for_large_update()).unwrap(); });
        assert!(rx.recv_timeout(Duration::from_millis(20)).is_err());
        queue.close();
        assert!(rx.recv_timeout(Duration::from_secs(1)).unwrap().is_err());
        worker.join().unwrap();
        assert_eq!(queue.next().unwrap().unwrap().len(),1,"close must preserve accepted frames");
    }

    fn delta(sequence: u64) -> Frame {
        Frame::Delta(json!({"version":1,"delta":true,"sequence":sequence,
        "actions":[{"sequence":sequence,"kind":"set","id":"p","fields":{"Transparency":sequence}}]}))
    }
    #[test]
    fn batching_preserves_every_action_and_stops_at_session_boundaries() {
        let (Frame::Delta(value), count) = merge(vec![delta(1), delta(2), delta(3)]).unwrap()
        else {
            panic!()
        };
        assert_eq!(count, 3);
        assert_eq!(value["sequence"], 3);
        assert_eq!(
            value["actions"]
                .as_array()
                .unwrap()
                .iter()
                .map(|a| a["sequence"].as_u64().unwrap())
                .collect::<Vec<_>>(),
            vec![1, 2, 3]
        );
        assert!(merge(vec![delta(2), delta(1)]).is_err());
        let mut boundary = delta(2);
        if let Frame::Delta(value) = &mut boundary {
            value["local_player"] = json!("player");
        }
        assert!(merge(vec![delta(1), boundary]).is_err());
    }
    #[test]
    fn bounded_queue_closure_wakes_producers_and_preserves_queued_data() {
        let queue = Mailbox::default();
        queue.push(delta(1)).unwrap();
        queue.close();
        assert!(queue.push(delta(2)).is_err());
        assert_eq!(queue.next().unwrap().unwrap().len(), 1);
        assert!(queue.next().unwrap().is_none());
        assert!(queue
            .push(Frame::Delta(json!("x".repeat(MAX_RECORD_BYTES))))
            .is_err());
    }
    #[test]
    fn one_large_record_keeps_order_without_permitting_a_large_backlog() {
        let queue = Arc::new(Mailbox::default());
        queue
            .push(Frame::Delta(json!("x".repeat(QUEUE_BYTES))))
            .unwrap();
        let sender = queue.clone();
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        let thread = thread::spawn(move || {
            done_tx.send(sender.push(delta(2))).unwrap();
        });
        assert!(done_rx.recv_timeout(Duration::from_millis(20)).is_err());
        assert_eq!(queue.next().unwrap().unwrap().len(), 1);
        done_rx
            .recv_timeout(Duration::from_secs(1))
            .unwrap()
            .unwrap();
        thread.join().unwrap();
        queue.close();
        assert_eq!(queue.next().unwrap().unwrap().len(), 1);
        assert!(queue.next().unwrap().is_none());
        assert!(queue.finish(false).0 <= QUEUE_BYTES + 128);
    }
    #[test]
    fn full_queue_failure_releases_a_waiting_producer() {
        let queue = Arc::new(Mailbox::default());
        for i in 0..QUEUE_RECORDS {
            queue.push(delta(i as u64)).unwrap();
        }
        let sender = queue.clone();
        let (started_tx, started_rx) = std::sync::mpsc::channel();
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        let thread = thread::spawn(move || {
            started_tx.send(()).unwrap();
            let result = sender.push(delta(1000));
            done_tx.send(result).unwrap();
        });
        started_rx.recv_timeout(Duration::from_secs(1)).unwrap();
        assert!(done_rx.recv_timeout(Duration::from_millis(20)).is_err());
        assert_eq!(queue.finish(true).1, QUEUE_RECORDS);
        assert!(done_rx
            .recv_timeout(Duration::from_secs(1))
            .unwrap()
            .is_err());
        thread.join().unwrap();
    }
    #[test]
    fn late_session_binding_is_visible_to_luau_and_rejects_non_players() {
        let snapshot = json!({"version":1,"sequence":0,"services":{"Players":"players","Workspace":"workspace"},
            "nodes":[{"id":"game","class_name":"DataModel","name":"Game","properties":{}},
                {"id":"players","class_name":"Players","name":"Players","parent":"game","properties":{}},
                {"id":"workspace","class_name":"Workspace","name":"Workspace","parent":"game","properties":{}},
                {"id":"player","class_name":"Player","name":"Player","parent":"players","properties":{"UserId":42}}]});
        let mut vm = Runtime::new(snapshot, 32).unwrap();
        let source="local p=game:GetService('Players'); shared.changes=0; p:GetPropertyChangedSignal('LocalPlayer'):Connect(function() shared.changes+=1 end); return p.LocalPlayer==nil";
        assert_eq!(
            vm.execute_control(source.into(), 50).unwrap()["values"],
            json!([true])
        );
        let command = |binding: Value| {
            json!({"op":"update","timeout_ms":50,"delta":{
            "version":1,"delta":true,"sequence":0,"actions":[],"local_player":binding}})
        };
        successful(&vm.call(command(json!("player"))).unwrap()).unwrap();
        successful(&vm.call(command(json!("player"))).unwrap()).unwrap();
        assert_eq!(
            vm.execute_control(
                "return game:GetService('Players').LocalPlayer.UserId,shared.changes".into(),
                50
            )
            .unwrap()["values"],
            json!([42.0, 1.0])
        );
        assert_eq!(vm.call(command(json!("workspace"))).unwrap()["ok"], false);
        assert_eq!(vm.call(command(json!(7))).unwrap()["ok"], false);
        successful(&vm.call(command(Value::Null)).unwrap()).unwrap();
        assert_eq!(
            vm.execute_control(
                "return game:GetService('Players').LocalPlayer==nil,shared.changes".into(),
                50
            )
            .unwrap()["values"],
            json!([true, 2.0])
        );
    }

    #[test]
    fn real_luau_move_to_arrival_and_timeout_flow_through_prediction_and_feedback() {
        let snapshot = json!({"version":1,"sequence":1,"local_player":"1:2",
            "services":{"Players":"1:1","Workspace":"1:4"},"nodes":[
            {"id":"game","class_name":"DataModel","name":"Game","properties":{}},
            {"id":"1:1","class_name":"Players","name":"Players","parent":"game","properties":{}},
            {"id":"1:2","class_name":"Player","name":"Runner","parent":"1:1","properties":{"UserId":42,"Character":{"$ref":"1:3"}}},
            {"id":"1:3","class_name":"Model","name":"Runner","parent":"1:4","properties":{"PrimaryPart":{"$ref":"1:6"}}},
            {"id":"1:4","class_name":"Workspace","name":"Workspace","parent":"game","properties":{"Gravity":10}},
            {"id":"1:5","class_name":"Humanoid","name":"Humanoid","parent":"1:3","properties":{"WalkSpeed":16,"RootPart":{"$ref":"1:6"}}},
            {"id":"1:6","class_name":"Part","name":"HumanoidRootPart","parent":"1:3","received_creation_complete":true,"properties":{
                "CFrame":{"$cframe":{"position":[0,2,0],"rotation":[1,0,0,0,1,0,0,0,1]}},
                "Size":{"$vector3":[2,4,2]},"Anchored":false,"NetworkOwnerV3":7,"AssemblyRootPart":{"$ref":"1:6"}}}
        ]});
        let world = rove_client_core::world::WorldStore::from_snapshot(&snapshot).unwrap();
        let view = fixture_shared_view(&snapshot);
        let mut vm = Runtime::new_with_shared_world(snapshot, 32, &view).unwrap();
        let pending = Arc::new(Mutex::new(PhysicsFeedbackQueue::default()));
        let mut prediction = crate::live_physics::LocalPrediction::default();
        let parents = HashMap::from([("Part".into(), "BasePart".into())]);
        let result = vm.execute_control(
            "h=game:GetService('Players').LocalPlayer.Character.Humanoid; results={}; h.MoveToFinished:Connect(function(reached) table.insert(results,tostring(reached)) end); task.spawn(function() waited=h.MoveToFinished:Wait() end); h:MoveTo(Vector3.new(0,2,0))".into(),100).unwrap();
        successful(&result).unwrap();
        successful(&vm.poll_with_budget(100).unwrap()).unwrap();
        prediction.advance(&world.view(), &parents, "1:2", 42, 7, true,
            &vm.take_movement_intents(), 1.).unwrap().unwrap();
        pending.lock().unwrap().push(1, prediction.feedback().unwrap()).unwrap();
        assert!(deliver_physics_feedback(&mut vm, &pending, 1).unwrap());
        successful(&vm.poll_with_budget(100).unwrap()).unwrap();
        let result = vm.execute_control("return table.concat(results,','),waited".into(),100).unwrap();
        assert_eq!(result["values"], json!(["true",true]));
        successful(&vm.execute_control("h:MoveTo(Vector3.new(1000,2,0))".into(),100).unwrap()).unwrap();
        prediction.advance(&world.view(), &parents, "1:2", 42, 7, true,
            &vm.take_movement_intents(), 2.).unwrap().unwrap();
        prediction.advance(&world.view(), &parents, "1:2", 42, 7, true,
            &[], 10.).unwrap().unwrap();
        let feedback = prediction.feedback().unwrap();
        assert_eq!(feedback["move_to_result"]["reached"], false);
        pending.lock().unwrap().push(1, feedback.clone()).unwrap();
        pending.lock().unwrap().push(1, feedback).unwrap();
        assert!(deliver_physics_feedback(&mut vm, &pending, 1).unwrap());
        successful(&vm.poll_with_budget(100).unwrap()).unwrap();
        let result = vm.execute_control("return table.concat(results,',')".into(),100).unwrap();
        assert_eq!(result["values"], json!(["true,false"]));
        assert_eq!(prediction.report()["completed_move_to"], 1);
        assert_eq!(prediction.report()["expired_move_to"], 1);
    }

    #[test]
    fn move_to_events_survive_pose_coalescing_and_respect_revision_and_character() {
        let mut queue = PhysicsFeedbackQueue::default();
        let observation = |humanoid: &str, sequence, reached| json!({
            "humanoid_id":humanoid,"move_to_result":{"sequence":sequence,"reached":reached}
        });
        queue.push(10, observation("old", 1, true)).unwrap();
        queue.push(11, observation("old", 2, false)).unwrap();
        queue.push(12, observation("old", 3, true)).unwrap();
        assert!(queue.take_ready(9).is_none());
        assert_eq!(queue.take_ready(10).unwrap()["move_to_finished"],
            json!([{"sequence":1,"reached":true}]));
        assert!(queue.take_ready(11).is_none());
        assert_eq!(queue.take_ready(12).unwrap()["move_to_finished"],
            json!([{"sequence":2,"reached":false},{"sequence":3,"reached":true}]));
        queue.push(12, observation("old", 3, true)).unwrap();
        assert!(queue.take_ready(12).unwrap().get("move_to_finished").is_none());
        queue.push(13, observation("old", 4, true)).unwrap();
        queue.push(14, observation("new", 5, false)).unwrap();
        let feedback = queue.take_ready(14).unwrap();
        assert_eq!(feedback["humanoid_id"], "new");
        assert_eq!(feedback["move_to_finished"], json!([{"sequence":5,"reached":false}]));
        assert!(queue.move_to_events.is_empty());
    }

    #[test]
    fn move_to_event_backlog_is_bounded_and_overflow_preserves_accepted_results() {
        let mut queue = PhysicsFeedbackQueue::default();
        let observation = |sequence| json!({"humanoid_id":"h",
            "move_to_result":{"sequence":sequence,"reached":true}});
        for sequence in 1..=256 {
            queue.push(1, observation(sequence)).unwrap();
        }
        assert!(queue.push(1, observation(257)).is_err());
        assert_eq!(queue.move_to_cursor, 256);
        let results = queue.take_ready(1).unwrap();
        let results = results["move_to_finished"].as_array().unwrap();
        assert_eq!(results.len(), 256);
        for (index, event) in results.iter().enumerate() {
            assert_eq!(event["sequence"], index + 1);
        }
        queue.push(1, observation(257)).unwrap();
        assert_eq!(queue.take_ready(1).unwrap()["move_to_finished"],
            json!([{"sequence":257,"reached":true}]));
    }

    #[test]
    fn physics_feedback_does_not_starve_when_producer_stays_a_revision_ahead() {
        let mut queue = PhysicsFeedbackQueue::default();
        queue.push(10, json!({"x":10})).unwrap();
        for sequence in 11..100 {
            queue.push(sequence, json!({"x":sequence})).unwrap();
            assert_eq!(queue.take_ready(sequence - 1), Some(json!({"x":sequence - 1})));
        }
        assert_eq!(queue.take_ready(99), Some(json!({"x":99})));
        assert!(queue.next.is_none() && queue.latest.is_none());
    }

    #[test]
    fn physics_feedback_coalesces_bounded_backlog_without_exposing_future_pose() {
        let mut queue = PhysicsFeedbackQueue::default();
        for sequence in 10..1000 {
            queue.push(sequence, json!({"x":sequence})).unwrap();
        }
        assert_eq!(queue.take_ready(9), None);
        assert_eq!(queue.take_ready(10), Some(json!({"x":10})));
        assert_eq!(queue.take_ready(998), None);
        assert_eq!(queue.take_ready(999), Some(json!({"x":999})));
        assert!(queue.next.is_none() && queue.latest.is_none());
        assert_eq!(queue.coalesced, 988);
    }

    #[test]
    fn physics_feedback_waits_for_received_revision_and_updates_real_luau_reads() {
        let mut snapshot = json!({"version":1,"sequence":10,"local_player":"player",
            "services":{"Players":"players","Workspace":"workspace"},
            "nodes":[{"id":"players","class_name":"Players","properties":{}},
                {"id":"workspace","class_name":"Workspace","properties":{}},
                {"id":"player","class_name":"Player","parent":"players","properties":{"Character":{"$ref":"character"}}},
                {"id":"character","class_name":"Model","parent":"workspace","properties":{"PrimaryPart":{"$ref":"root"}}},
                {"id":"humanoid","class_name":"Humanoid","name":"Humanoid","parent":"character","properties":{}},
                {"id":"root","class_name":"Part","name":"HumanoidRootPart","parent":"character","properties":{}}
        ]});
        for node in snapshot["nodes"].as_array_mut().unwrap() {
            if node.get("name").is_none() {
                node["name"] = node["class_name"].clone();
            }
        }
        let mut vm = Runtime::new(snapshot, 32).unwrap();
        let pending = Arc::new(Mutex::new(PhysicsFeedbackQueue::default()));
        pending.lock().unwrap().push(
            10,
            json!({"humanoid_id":"humanoid",
            "state":{"name":"Freefall","value":5},"running_speed":5,
            "motion":{"root_id":"root","linear_velocity":[3,-4,4]},
            "engine_poses":{"character_id":"character","root_id":"root","frames":[
                {"id":"root","cframe":{"$cframe":{"position":[10,6,20],"rotation":[1,0,0,0,1,0,0,0,1]}}}]}}),
        ).unwrap();
        assert!(!deliver_physics_feedback(&mut vm, &pending, 9).unwrap());
        assert!(pending.lock().unwrap().next.is_some());
        assert!(deliver_physics_feedback(&mut vm, &pending, 10).unwrap());
        assert!(!deliver_physics_feedback(&mut vm, &pending, 10).unwrap());
        let result=vm.execute_control("local c=game:GetService('Players').LocalPlayer.Character; local v=c.HumanoidRootPart.AssemblyLinearVelocity; return c.Humanoid:GetState().Name,v.X,v.Y,v.Z,c.HumanoidRootPart.Position.Y".into(),50).unwrap();
        assert_eq!(result["values"], json!(["Freefall", 3., -4., 4., 6.]));
    }

    #[test]
    fn fixture_native_vm_reports_real_monotonic_observations_and_fresh_invocations() {
        let make_response = || {
            let snapshot: Value = serde_json::from_str(include_str!(
                "../../tools/fixtures/rust-rewrite/compact/snapshot.json"
            ))
            .unwrap();
            let mut runtime = Runtime::new(snapshot, 32).unwrap();
            let response = runtime
                .call(json!({"op":"execute","timeout_ms":50,"source":"return 7"}))
                .unwrap();
            runtime.close();
            response
        };
        let observer = SessionIntegrityObserver::new();
        let first = make_response();
        let second = make_response();
        for response in [&first, &second] {
            assert!(
                response["runtime_thread_integrity"]["checks"]
                    .as_u64()
                    .unwrap()
                    > 0
            );
            assert!(
                response["runtime_protected_integrity"]["constructions"]
                    .as_u64()
                    .unwrap()
                    > 0
            );
        }
        observer.observe_oneshot_response(&first);
        observer.observe_oneshot_response(&second);
        let report = observer.report();
        assert_eq!(report["observed_subset_available"], true);
        assert_eq!(report["wire_status_available"], true);
        assert_eq!(observer.wire_status(), Ok(0));
        assert_eq!(report["oneshot_worker_invocations"], 2);
        assert_eq!(
            report["script_thread_checks"],
            first["runtime_thread_integrity"]["checks"]
                .as_u64()
                .unwrap()
                + second["runtime_thread_integrity"]["checks"]
                    .as_u64()
                    .unwrap()
        );
        assert_eq!(
            report["protected_string_constructions"],
            first["runtime_protected_integrity"]["constructions"]
                .as_u64()
                .unwrap()
                + second["runtime_protected_integrity"]["constructions"]
                    .as_u64()
                    .unwrap()
        );
    }

    #[test]
    fn uncontended_large_shared_frame_skips_re_serialization_while_contended_packs() {
        let view = fixture_shared_view(&json!({"version":1,"sequence":1,"nodes":[]}));
        let large_delta = json!({
            "version": 1,
            "delta": true,
            "sequence": 1,
            "actions": [],
            "blob": "z".repeat(LARGE_SHARED_BYTES),
        });
        let queue = Mailbox::default();
        queue
            .push(Frame::SharedDelta(large_delta.clone(), view.clone()))
            .unwrap();
        assert!(matches!(
            &queue.state.lock().unwrap().records.front().unwrap().frame,
            Frame::SharedDelta(..)
        ));

        // While the first large frame is still queued, a second large frame
        // compacts to `PackedShared` so queued backlog maps do not accumulate.
        queue
            .push(Frame::SharedDelta(large_delta.clone(), view))
            .unwrap();
        assert!(matches!(
            &queue.state.lock().unwrap().records[1].frame,
            Frame::PackedShared { .. }
        ));

        // Large shared frames never batch together across `next()`.
        let first_batch = queue.next().unwrap().unwrap();
        assert_eq!(first_batch.len(), 1);
        assert!(matches!(&first_batch[0], Frame::SharedDelta(..)));
        drop(BatchCompletion(&queue));

        let second_batch = queue.next().unwrap().unwrap();
        assert_eq!(second_batch.len(), 1);
        assert!(matches!(&second_batch[0], Frame::PackedShared { .. }));
        assert_eq!(
            second_batch.into_iter().next().unwrap().into_parts().unwrap().1,
            large_delta
        );
    }

    #[test]
    fn mailbox_shrinks_vecdeque_capacity_after_burst_drains() {
        let queue = Mailbox::default();
        for i in 0..QUEUE_RECORDS {
            queue.push(delta(i as u64 + 1)).unwrap();
        }
        assert!(queue.state.lock().unwrap().records.capacity() >= QUEUE_RECORDS);
        while !queue.state.lock().unwrap().records.is_empty() {
            let batch = queue.next().unwrap().unwrap();
            assert!(!batch.is_empty());
        }
        assert!(
            queue.state.lock().unwrap().records.capacity() <= MAILBOX_SHRINK_MIN_CAPACITY,
            "mailbox VecDeque must release burst capacity once drained"
        );
    }

    #[test]
    fn iterative_estimated_bytes_matches_recursive_reference_across_depths() {
        fn recursive_ref(value: &Value) -> usize {
            128 + match value {
                Value::String(v) => v.len(),
                Value::Array(v) => v.iter().map(recursive_ref).sum(),
                Value::Object(v) => v
                    .iter()
                    .map(|(k, v)| k.len() + 64 + recursive_ref(v))
                    .sum(),
                _ => 0,
            }
        }

        let mut deep = json!({"leaf": "payload", "nums": [1, 2, 3], "empty_arr": [], "empty_obj": {}});
        for level in 0..24 {
            deep = json!({ format!("lvl_{level}"): [deep, null, true, "ok"] });
        }
        for sample in [
            json!(null),
            json!(false),
            json!(42),
            json!("hello world"),
            json!([]),
            json!({}),
            deep,
        ] {
            assert_eq!(estimated_bytes(&sample), recursive_ref(&sample));
        }
    }

    #[cfg(feature = "rust-host")]
    #[test]
    fn remote_physics_poses_update_live_players_and_parts_without_overwriting_local_pins() {
        let identity = [1.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 1.0];
        let snapshot = json!({
            "version": 1,
            "sequence": 5,
            "local_player": "1:2",
            "services": {"Players": "1:1", "Workspace": "1:4"},
            "nodes": [
                {"id": "game", "class_name": "DataModel", "name": "Game", "properties": {}},
                {"id": "1:1", "class_name": "Players", "name": "Players", "parent": "game", "properties": {}},
                {"id": "1:2", "class_name": "Player", "name": "Me", "parent": "1:1", "properties": {"UserId": 10, "Character": {"$ref": "1:3"}}},
                {"id": "1:3", "class_name": "Model", "name": "Me", "parent": "1:4", "properties": {"PrimaryPart": {"$ref": "1:6"}}},
                {"id": "1:4", "class_name": "Workspace", "name": "Workspace", "parent": "game", "properties": {"Gravity": 196.2}},
                {"id": "1:5", "class_name": "Humanoid", "name": "Humanoid", "parent": "1:3", "properties": {}},
                {"id": "1:6", "class_name": "Part", "name": "HumanoidRootPart", "parent": "1:3", "received_creation_complete": true, "properties": {
                    "CFrame": {"$cframe": {"position": [0.0, 4.0, 0.0], "rotation": identity}},
                    "Size": {"$vector3": [2.0, 2.0, 1.0]},
                    "Anchored": false
                }},
                {"id": "1:10", "class_name": "Player", "name": "Other", "parent": "1:1", "properties": {"UserId": 20, "Character": {"$ref": "1:11"}}},
                {"id": "1:11", "class_name": "Model", "name": "Other", "parent": "1:4", "properties": {"PrimaryPart": {"$ref": "1:13"}}},
                {"id": "1:12", "class_name": "Humanoid", "name": "Humanoid", "parent": "1:11", "properties": {}},
                {"id": "1:13", "class_name": "Part", "name": "HumanoidRootPart", "parent": "1:11", "received_creation_complete": true, "properties": {
                    "CFrame": {"$cframe": {"position": [10.0, 4.0, 0.0], "rotation": identity}},
                    "Size": {"$vector3": [2.0, 2.0, 1.0]},
                    "Anchored": false
                }},
                {"id": "1:14", "class_name": "Part", "name": "Head", "parent": "1:11", "received_creation_complete": true, "properties": {
                    "CFrame": {"$cframe": {"position": [10.0, 5.5, 0.0], "rotation": identity}},
                    "Size": {"$vector3": [1.0, 1.0, 1.0]},
                    "Anchored": false
                }},
                {"id": "1:20", "class_name": "Part", "name": "Crate", "parent": "1:4", "received_creation_complete": true, "properties": {
                    "CFrame": {"$cframe": {"position": [-5.0, 2.0, 0.0], "rotation": identity}},
                    "Size": {"$vector3": [4.0, 4.0, 4.0]},
                    "Anchored": false
                }}
            ]
        });
        let view = fixture_shared_view(&snapshot);
        let mut vm = Runtime::new_with_shared_world(snapshot, 32, &view).unwrap();
        let pending = Arc::new(Mutex::new(PhysicsFeedbackQueue::default()));

        // Coalesce two consecutive 60Hz poses for Other + one for Crate + one for own root (ignored).
        pending.lock().unwrap().push_remote_poses(vec![
            RemotePhysicsPoseUpdate {
                id: "1:13".into(),
                position: [50.0, 8.0, -20.0],
                rotation: identity,
                linear_velocity: [8.0, 0.0, -4.0],
                angular_velocity: [0.0, 0.0, 0.0],
                reference_id: None,
            },
            RemotePhysicsPoseUpdate {
                id: "1:13".into(),
                position: [120.0, 10.0, -40.0],
                rotation: identity,
                linear_velocity: [16.0, 0.0, -8.0],
                angular_velocity: [0.0, 1.5, 0.0],
                reference_id: None,
            },
            RemotePhysicsPoseUpdate {
                id: "1:20".into(),
                position: [30.0, 6.0, 15.0],
                rotation: identity,
                linear_velocity: [0.0, -10.0, 0.0],
                angular_velocity: [0.0, 0.0, 0.0],
                reference_id: None,
            },
            RemotePhysicsPoseUpdate {
                id: "1:6".into(),
                position: [999.0, 999.0, 999.0],
                rotation: identity,
                linear_velocity: [0.0; 3],
                angular_velocity: [0.0; 3],
                reference_id: None,
            },
        ]);
        assert_eq!(pending.lock().unwrap().remote_poses_coalesced, 1);
        assert_eq!(deliver_remote_physics_poses(&mut vm, &pending).unwrap(), 2);

        let res = vm.execute_control(
            r#"
            local Players = game:GetService("Players")
            local me = Players.LocalPlayer
            local other = Players.Other
            local hrp = other.Character.HumanoidRootPart
            local head = other.Character.Head
            local vel = hrp.AssemblyLinearVelocity
            -- Teleport ourselves to otherPlayer's live position:
            me.Character.HumanoidRootPart.CFrame = hrp.CFrame
            return me.Character.HumanoidRootPart.Position.X,
                   me.Character.HumanoidRootPart.Position.Z,
                   head.Position.X,
                   head.Position.Y,
                   vel.X,
                   workspace.Crate.Position.X
            "#
            .into(),
            100,
        ).unwrap();
        assert_eq!(res["values"], json!([120.0, -40.0, 120.0, 11.5, 16.0, 30.0]));

        // Second live update continues advancing untouched remote player at 60Hz:
        pending.lock().unwrap().push_remote_poses(vec![RemotePhysicsPoseUpdate {
            id: "1:13".into(),
            position: [140.0, 10.0, -50.0],
            rotation: identity,
            linear_velocity: [16.0, 0.0, -8.0],
            angular_velocity: [0.0, 0.0, 0.0],
            reference_id: None,
        }]);
        assert_eq!(deliver_remote_physics_poses(&mut vm, &pending).unwrap(), 1);
        let res2 = vm
            .execute_control(
                "local c = game:GetService('Players').Other.Character; return c.HumanoidRootPart.Position.X, c.Head.Position.X, c:GetPivot().Position.Z".into(),
                100,
            )
            .unwrap();
        assert_eq!(res2["values"], json!([140.0, 140.0, -50.0]));

        // Now user script "brings" Other to a local position via PivotTo (+ zeroes velocity):
        successful(
            &vm.execute_control(
                "local c = game:GetService('Players').Other.Character; c.HumanoidRootPart.AssemblyLinearVelocity = Vector3.zero; c:PivotTo(CFrame.new(5, 4, 5))".into(),
                100,
            )
            .unwrap(),
        )
        .unwrap();
        // Subsequent server ID_PHYSICS must NOT overwrite the brought character:
        pending.lock().unwrap().push_remote_poses(vec![RemotePhysicsPoseUpdate {
            id: "1:13".into(),
            position: [300.0, 10.0, -90.0],
            rotation: identity,
            linear_velocity: [16.0, 0.0, 0.0],
            angular_velocity: [0.0, 0.0, 0.0],
            reference_id: None,
        }]);
        assert_eq!(deliver_remote_physics_poses(&mut vm, &pending).unwrap(), 0);
        let res3 = vm
            .execute_control(
                "local c = game:GetService('Players').Other.Character; return c.HumanoidRootPart.Position.X, c.HumanoidRootPart.Position.Z".into(),
                100,
            )
            .unwrap();
        assert_eq!(res3["values"], json!([5.0, 5.0]));
    }
}
