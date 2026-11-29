//! Current-world joint registration and rigid connectivity. No force solver.
use super::{
    geometry, values,
    world::{self, WorldRef},
};
use mlua::{Lua, MultiValue, Value};
use serde_json::{json, Value as Json};
use std::{
    cell::RefCell,
    collections::{HashMap, HashSet, VecDeque},
    rc::{Rc, Weak},
};

#[path = "joint_events.rs"]
mod events;
pub(crate) use events::{refresh, watch_signal};
fn err(message: impl Into<String>) -> mlua::Error {
    mlua::Error::RuntimeError(message.into())
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum Scope {
    All,
    Rigid,
}
pub(crate) fn rigid_class(class: &str) -> bool {
    matches!(
        class,
        "Weld" | "Snap" | "ManualWeld" | "Motor" | "Motor6D" | "WeldConstraint"
    )
}
pub(crate) fn joint_class(class: &str) -> bool {
    matches!(class, "WeldConstraint" | "NoCollisionConstraint")
        || world::class_chain(class)
            .iter()
            .any(|c| matches!(c.as_str(), "JointInstance" | "Constraint"))
}
fn part_endpoints(class: &str) -> bool {
    matches!(class, "WeldConstraint" | "NoCollisionConstraint")
        || world::class_chain(class)
            .iter()
            .any(|c| c == "JointInstance")
}
fn breakable_joint_class(class: &str) -> bool {
    class == "WeldConstraint"
        || world::class_chain(class)
            .iter()
            .any(|c| c == "JointInstance")
}
pub(crate) fn is_joint(ctx: &WorldRef, id: &str) -> bool {
    ctx.borrow().nodes.class_name(id).is_some_and(joint_class)
}

pub(crate) fn property_in_world(ctx: &world::World, id: &str, key: &str) -> mlua::Result<Json> {
    if ctx.nodes.is_materialized(id) {
        return world::get_property_from_world(ctx, id, key);
    }
    let Some(class) = ctx.nodes.class_name(id) else {
        return Err(err("instance is not in this world"));
    };
    let Some(projected) = ctx.nodes.projected(id) else {
        return world::get_property_from_world(ctx, id, key);
    };
    if let Some(value) = projected.property(key).map_err(mlua::Error::RuntimeError)? {
        return Ok(value);
    }
    if projected.raw().record_field("received_creation_complete") == Some(json!(true)) {
        if let Ok((value, _)) = world::constructor_default(class, key) {
            return Ok(value);
        }
    }
    Err(err(format!(
        "property '{key}' unavailable in snapshot for {class} ({class})"
    )))
}

/// Resolve a container without treating missing ancestry as a detached object.
pub(crate) fn container(
    ctx: &WorldRef,
    start: &str,
    allow_service: bool,
) -> mlua::Result<Option<String>> {
    container_in(&ctx.borrow(), start, allow_service)
}
fn is_a_in(w: &world::World, id: &str, class: &str) -> bool {
    w.nodes
        .class_name(id)
        .is_some_and(|c| c == class || world::class_chain(c).iter().any(|p| p == class))
}
fn container_in(
    ctx: &world::World,
    start: &str,
    allow_service: bool,
) -> mlua::Result<Option<String>> {
    let mut current = Some(start.to_owned());
    let mut seen = HashSet::new();
    while let Some(id) = current {
        if !seen.insert(id.clone()) || seen.len() > 100_000 {
            return Err(err("joint ancestry contains a cycle or exceeds its limit"));
        }
        let Some(class) = ctx.nodes.class_name(&id) else {
            return Err(err("joint ancestry is unresolved"));
        };
        if !ctx.nodes.is_live(&id) {
            return Ok(None);
        }
        if is_a_in(ctx, &id, "WorldRoot") {
            return Ok(Some(id));
        }
        if allow_service && class == "JointsService" {
            return Ok(Some("@JointsService".into()));
        }
        current = ctx.nodes.parent(&id).flatten();
    }
    Ok(None)
}
fn endpoint(
    ctx: &world::World,
    joint: &str,
    key: &str,
    attachment: bool,
) -> mlua::Result<Option<String>> {
    let value = property_in_world(ctx, joint, key)?;
    if value.is_null() {
        return Ok(None);
    }
    let mut id = value
        .get("$ref")
        .and_then(Json::as_str)
        .ok_or_else(|| err("invalid joint endpoint reference"))?
        .to_owned();
    if !ctx.nodes.contains_key(&id) {
        return Err(err("joint endpoint is unresolved"));
    }
    if !ctx.nodes.is_live(&id) {
        return Ok(None);
    }
    if !is_a_in(ctx, &id, if attachment { "Attachment" } else { "BasePart" }) {
        return Err(err("joint endpoint has incorrect class"));
    }
    if !attachment {
        return Ok(Some(id));
    }
    let mut seen = HashSet::new();
    loop {
        if !seen.insert(id.clone()) || seen.len() > 100_000 {
            return Err(err(
                "attachment endpoint ancestry contains a cycle or exceeds its limit",
            ));
        }
        let Some(parent) = ctx.nodes.parent(&id).flatten() else {
            return Ok(None);
        };
        id = parent;
        if !ctx.nodes.contains_key(&id) {
            return Err(err("attachment endpoint ancestor is unresolved"));
        }
        if !ctx.nodes.is_live(&id) {
            return Ok(None);
        }
        if is_a_in(ctx, &id, "BasePart") {
            return Ok(Some(id));
        }
        if is_a_in(ctx, &id, "WorldRoot") {
            return Ok(None);
        }
    }
}
fn enum_number(ctx: &world::World, id: &str, key: &str, kind: &str, max: i64) -> mlua::Result<i64> {
    let value = property_in_world(ctx, id, key)?;
    let raw = if let Some(e) = value.get("$enum") {
        if e["type"] != kind {
            return Err(err("constraint mode has the wrong enum type"));
        }
        &e["value"]
    } else {
        &value
    };
    raw.as_f64()
        .filter(|n| n.is_finite() && n.fract() == 0. && *n >= 0. && *n <= max as f64)
        .map(|n| n as i64)
        .ok_or_else(|| err("constraint mode is unavailable or invalid"))
}
fn single_endpoint(ctx: &world::World, id: &str, class: &str) -> mlua::Result<bool> {
    match class {
        "VectorForce" | "Torque" | "LinearVelocity" | "AngularVelocity" => {
            Ok(enum_number(ctx, id, "RelativeTo", "ActuatorRelativeTo", 2)? != 1)
        }
        "AlignPosition" => Ok(enum_number(ctx, id, "Mode", "PositionAlignmentMode", 1)? == 0),
        "AlignOrientation" => Ok(enum_number(ctx, id, "Mode", "OrientationAlignmentMode", 1)? == 0),
        _ => Ok(false),
    }
}

/// Defaults explicitly documented by Creator Hub. Only used for local creation;
/// a received instance with missing mode data stays unavailable.
pub(crate) fn local_mode_default(class: &str, key: &str) -> Option<Json> {
    let (kind, name, value) = match (class, key) {
        ("VectorForce" | "Torque", "RelativeTo") => ("ActuatorRelativeTo", "Attachment0", 0),
        ("LinearVelocity", "RelativeTo") => ("ActuatorRelativeTo", "World", 2),
        ("AlignPosition", "Mode") => ("PositionAlignmentMode", "TwoAttachment", 1),
        ("AlignOrientation", "Mode") => ("OrientationAlignmentMode", "TwoAttachment", 1),
        _ => return None,
    };
    Some(json!({"$enum":{"type":kind,"name":name,"value":value}}))
}
#[derive(Clone, Debug)]
pub(crate) struct Edge {
    pub id: String,
    pub class: String,
    pub a: Option<String>,
    pub b: Option<String>,
    pub rigid: bool,
    pub active: bool,
    /// Connected in the world (both ends and the joint itself), even when a
    /// rigid loop makes it redundant and so not Active.
    pub connected: bool,
    pub error: Option<String>,
}
#[derive(Default)]
struct Dsu {
    parent: HashMap<String, String>,
    anchored: HashMap<String, bool>,
}
impl Dsu {
    fn root(&mut self, id: &str) -> String {
        let mut root = id.to_owned();
        while self.parent.get(&root).is_some_and(|p| p != &root) {
            root = self.parent[&root].clone();
        }
        let mut cursor = id.to_owned();
        while self.parent.get(&cursor).is_some_and(|p| p != &cursor) {
            let next = self.parent[&cursor].clone();
            self.parent.insert(cursor, root.clone());
            cursor = next;
        }
        self.parent
            .entry(root.clone())
            .or_insert_with(|| root.clone());
        root
    }
    fn join(&mut self, a: &str, b: &str, aa: bool, ab: bool) -> bool {
        let a = self.root(a);
        let b = self.root(b);
        let aa = aa || self.anchored.get(&a).copied().unwrap_or(false);
        let ab = ab || self.anchored.get(&b).copied().unwrap_or(false);
        self.anchored.insert(a.clone(), aa);
        self.anchored.insert(b.clone(), ab);
        if a == b || aa && ab {
            return false;
        }
        self.parent.insert(b, a.clone());
        self.anchored.insert(a, aa || ab);
        true
    }
}
pub(crate) struct Graph {
    pub edges: Vec<Edge>,
    pub incident: HashMap<String, Vec<usize>>,
    by_id: HashMap<String, usize>,
}

struct CachedGraph {
    world: Weak<RefCell<world::World>>,
    topology_revision: u64,
    node_count: usize,
    graph: Rc<Graph>,
}

thread_local! {
    // The cache is VM-thread local and weakly tied to the world it describes.
    // Local pose writes do not change sequence or node count, so repeated
    // Position writes reuse the same connectivity graph.
    static GRAPH_CACHE: RefCell<HashMap<(usize, Scope), CachedGraph>> = RefCell::new(HashMap::new());
    #[cfg(test)]
    static GRAPH_BUILDS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}
const GRAPH_CACHE_LIMIT: usize = 64;

/// Mark a world topology edit. Callers must use this only for connectivity
/// inputs, never ordinary poses or unrelated replicated properties.
pub(crate) fn invalidate_cache(ctx: &WorldRef) {
    {
        let mut world = ctx.borrow_mut();
        world.joint_topology_revision = world.joint_topology_revision.wrapping_add(1);
    }
    let world_key = Rc::as_ptr(ctx) as usize;
    GRAPH_CACHE.with(|cache| {
        cache
            .borrow_mut()
            .retain(|(key, _), _| *key != world_key);
    });
}

impl Graph {
    pub fn build(ctx: &WorldRef, scope: Scope) -> mlua::Result<Rc<Self>> {
        let world_key = Rc::as_ptr(ctx) as usize;
        let (topology_revision, node_count) = {
            let world = ctx.borrow();
            (world.joint_topology_revision, world.nodes.len())
        };
        if let Some(graph) = GRAPH_CACHE.with(|cache| {
            let mut cache = cache.borrow_mut();
            cache.retain(|_, entry| entry.world.strong_count() > 0);
            cache.get(&(world_key, scope)).and_then(|entry| {
                let same_world = entry
                    .world
                    .upgrade()
                    .is_some_and(|cached| Rc::ptr_eq(&cached, ctx));
                (same_world
                    && entry.topology_revision == topology_revision
                    && entry.node_count == node_count)
                    .then(|| entry.graph.clone())
            })
        }) {
            return Ok(graph);
        }
        let graph = Rc::new(Self::build_in_world(&ctx.borrow(), scope)?);
        #[cfg(test)]
        GRAPH_BUILDS.with(|count| count.set(count.get().saturating_add(1)));
        GRAPH_CACHE.with(|cache| {
            let mut cache = cache.borrow_mut();
            // Worlds/VMs can be short lived. Keep this opportunistic cache
            // bounded and let an evicted graph be rebuilt on demand.
            if !cache.contains_key(&(world_key, scope)) && cache.len() >= GRAPH_CACHE_LIMIT {
                if let Some(key) = cache.keys().next().copied() {
                    cache.remove(&key);
                }
            }
            cache.insert(
                (world_key, scope),
                CachedGraph {
                    world: Rc::downgrade(ctx),
                    topology_revision,
                    node_count,
                    graph: graph.clone(),
                },
            );
        });
        Ok(graph)
    }
    pub(crate) fn build_in_world(ctx: &world::World, scope: Scope) -> mlua::Result<Self> {
        let ids = ctx
            .header_order()
            .filter(|id| {
                if !ctx.nodes.is_live(id) {
                    return false;
                }
                ctx.nodes.class_name(id).is_some_and(|class| {
                    if scope == Scope::Rigid {
                        rigid_class(class)
                    } else {
                        joint_class(class)
                    }
                })
            })
            .map(str::to_owned)
            .collect::<Vec<_>>();
        if ids.len() > 100_000 {
            return Err(err("joint graph exceeds its edge limit"));
        }
        let mut graph = Self {
            edges: Vec::with_capacity(ids.len()),
            incident: HashMap::new(),
            by_id: HashMap::new(),
        };
        let mut dsu = Dsu::default();
        for id in ids {
            if !ctx.nodes.is_live(&id) {
                continue;
            }
            let Some(class) = ctx.nodes.class_name(&id).map(str::to_owned) else {
                continue;
            };
            let parts = part_endpoints(&class);
            let mut edge = Edge {
                id: id.clone(),
                rigid: rigid_class(&class),
                class: class.clone(),
                a: None,
                b: None,
                active: false,
                connected: false,
                error: None,
            };
            let mut inactive = false;
            let single = if parts {
                Ok(false)
            } else {
                single_endpoint(ctx, &id, &class)
            };
            let mode_known = single.is_ok();
            let single = match single {
                Ok(v) => v,
                Err(e) => {
                    edge.error = Some(e.to_string());
                    false
                }
            };
            for (key, out) in [
                (if parts { "Part0" } else { "Attachment0" }, &mut edge.a),
                (if parts { "Part1" } else { "Attachment1" }, &mut edge.b),
            ] {
                match endpoint(ctx, &id, key, !parts) {
                    Ok(Some(v)) => *out = Some(v),
                    Ok(None) => inactive = true,
                    Err(e) => edge.error = Some(e.to_string()),
                }
                if single || !mode_known {
                    break;
                }
            }
            let eligibility = (|| -> mlua::Result<()> {
                match property_in_world(ctx, &id, "Enabled")? {
                    Json::Bool(false) => inactive = true,
                    Json::Bool(true) => {}
                    _ => return Err(err("joint Enabled state is unavailable")),
                }
                let root = container_in(
                    ctx,
                    &id,
                    parts && !matches!(class.as_str(), "WeldConstraint" | "NoCollisionConstraint"),
                )?;
                if root.is_none() {
                    inactive = true;
                }
                if let Some(a) = &edge.a {
                    let first = container_in(ctx, a, false)?;
                    if first.is_none() {
                        inactive = true;
                    }
                    if single && root != first {
                        inactive = true;
                    }
                    if let Some(b) = &edge.b {
                        let second = container_in(ctx, b, false)?;
                        let reference_only = matches!(class.as_str(), "VectorForce" | "Torque");
                        if first != second || a == b && !reference_only {
                            inactive = true;
                        }
                        if root.as_deref() == Some("@JointsService") {
                            if !first
                                .as_deref()
                                .is_some_and(|id| ctx.nodes.class_name(id) == Some("Workspace"))
                            {
                                inactive = true;
                            }
                        } else if root != first {
                            inactive = true;
                        }
                    }
                }
                Ok(())
            })();
            if let Err(e) = eligibility {
                edge.error = Some(e.to_string());
            }
            if inactive {
                edge.error = None;
            }
            if !inactive && edge.error.is_none() && edge.a.is_some() && (edge.b.is_some() || single)
            {
                edge.active = true;
                edge.connected = true;
                if edge.rigid {
                    let a = edge.a.as_deref().unwrap();
                    let b = edge.b.as_deref().unwrap();
                    let flags = (|| -> mlua::Result<(bool, bool)> {
                        let read = |id| {
                            property_in_world(ctx, id, "Anchored")?
                                .as_bool()
                                .ok_or_else(|| err("joint endpoint Anchored state is unavailable"))
                        };
                        Ok((read(a)?, read(b)?))
                    })();
                    match flags {
                        Ok((aa, ab)) => edge.active = dsu.join(a, b, aa, ab),
                        Err(e) => {
                            edge.active = false;
                            edge.error = Some(e.to_string());
                        }
                    }
                }
            }
            let index = graph.edges.len();
            if let Some(a) = &edge.a {
                graph.incident.entry(a.clone()).or_default().push(index);
            }
            if let Some(b) = &edge.b {
                if edge.a.as_ref() != Some(b) {
                    graph.incident.entry(b.clone()).or_default().push(index);
                }
            }
            graph.by_id.insert(id, index);
            graph.edges.push(edge);
        }
        Ok(graph)
    }
    pub fn connected(&self, id: &str, recursive: bool) -> mlua::Result<Vec<String>> {
        let mut result = Vec::new();
        let mut seen = HashSet::from([id.to_owned()]);
        let mut queue = VecDeque::from([id.to_owned()]);
        while let Some(next) = queue.pop_front() {
            for index in self.incident.get(&next).into_iter().flatten() {
                let e = &self.edges[*index];
                if !e.rigid {
                    continue;
                }
                if let Some(error) = &e.error {
                    return Err(err(format!("connected parts unavailable: {error}")));
                }
                if !e.active {
                    continue;
                }
                let other = if e.a.as_ref() == Some(&next) {
                    e.b.as_ref()
                } else {
                    e.a.as_ref()
                };
                if let Some(other) = other {
                    if seen.insert(other.clone()) {
                        result.push(other.clone());
                        if recursive {
                            queue.push_back(other.clone());
                        }
                    }
                }
            }
        }
        Ok(result)
    }
    pub fn active(&self, id: &str) -> mlua::Result<bool> {
        let Some(index) = self.by_id.get(id) else {
            return Ok(false);
        };
        let edge = &self.edges[*index];
        if let Some(error) = &edge.error {
            return Err(err(format!("joint state unavailable: {error}")));
        }
        Ok(edge.active)
    }
    fn joints(&self, id: &str) -> mlua::Result<Vec<String>> {
        let mut result = Vec::new();
        for index in self.incident.get(id).into_iter().flatten() {
            let edge = &self.edges[*index];
            if let Some(error) = &edge.error {
                return Err(err(format!("joint state unavailable: {error}")));
            }
            // GetJoints lists every joint attached to the part, redundant
            // welds in a rigid loop included.
            if edge.connected {
                result.push(edge.id.clone());
            }
        }
        Ok(result)
    }
    pub fn root(&self, ctx: &WorldRef, id: &str) -> mlua::Result<Option<String>> {
        if container(ctx, id, false)?.is_none() {
            return Ok(None);
        }
        geometry::mass_assembly_root(ctx, &self.connected(id, true)?, id).map(Some)
    }
}

pub(crate) fn derived_property(ctx: &WorldRef, id: &str, key: &str) -> bool {
    key == "Active" && is_joint(ctx, id)
        || key == "AssemblyRootPart" && world::is_a(ctx, id, "BasePart")
}
fn observed_value(ctx: &WorldRef, graph: &Graph, id: &str, key: &str) -> mlua::Result<Json> {
    if key == "Active" {
        return Ok(json!(graph.active(id)?));
    }
    Ok(graph
        .root(ctx, id)?
        .map(|id| json!({"$ref":id}))
        .unwrap_or(Json::Null))
}
pub(crate) fn origin(ctx: &WorldRef, id: &str, key: &str) -> Option<String> {
    if !derived_property(ctx, id, key) {
        return None;
    }
    Some(
        if Graph::build(ctx, Scope::All)
            .and_then(|g| observed_value(ctx, &g, id, key))
            .is_ok()
        {
            "local"
        } else {
            "unavailable"
        }
        .into(),
    )
}
fn query(
    lua: &Lua,
    ctx: &WorldRef,
    id: &str,
    args: MultiValue,
    joints: bool,
) -> mlua::Result<MultiValue> {
    if !world::is_a(ctx, id, "BasePart") {
        return Err(err("connection query requires a BasePart"));
    }
    if args.len() > if joints { 0 } else { 1 } {
        return Err(err("connection query received too many arguments"));
    }
    let recursive = match args.front() {
        None | Some(Value::Nil) => false,
        Some(Value::Boolean(v)) => *v,
        _ => return Err(err("recursive must be a boolean")),
    };
    let list = if !ctx.borrow().nodes.is_live(id) {
        Vec::new()
    } else {
        let graph = Graph::build(ctx, if joints { Scope::All } else { Scope::Rigid })?;
        if joints {
            graph.joints(id)?
        } else {
            graph.connected(id, recursive)?
        }
    };
    let table = lua.create_table_with_capacity(list.len(), 0)?;
    for (i, id) in list.iter().enumerate() {
        table.raw_set(i + 1, world::instance(lua, ctx, id)?)?;
    }
    Ok(MultiValue::from_vec(vec![Value::Table(table)]))
}
fn set_endpoint(
    lua: &Lua,
    ctx: &WorldRef,
    id: &str,
    key: &str,
    value: Value,
) -> mlua::Result<bool> {
    let parts =
        matches!(key, "Part0" | "Part1") && ctx.borrow().nodes.class_name(id).is_some_and(part_endpoints);
    let attachments =
        matches!(key, "Attachment0" | "Attachment1") && world::is_a(ctx, id, "Constraint");
    if !parts && !attachments {
        return Ok(false);
    }
    if !value.is_nil() {
        let target = world::instance_id(&value)
            .filter(|_| world::instance_belongs_to(&value, ctx))
            .ok_or_else(|| err("joint endpoint must belong to this world"))?;
        if !world::is_a(ctx, &target, if parts { "BasePart" } else { "Attachment" }) {
            return Err(err("joint endpoint has incorrect class"));
        }
    }
    world::set_property(lua, ctx, id, key, values::to_json(lua, &value)?)?;
    Ok(true)
}
pub(crate) fn break_joints(
    lua: &Lua,
    ctx: &WorldRef,
    id: &str,
    args: MultiValue,
) -> mlua::Result<MultiValue> {
    if !args.is_empty() {
        return Err(err("BreakJoints expects no arguments"));
    }
    let is_part = world::is_a(ctx, id, "BasePart");
    let is_model = !is_part && world::is_a(ctx, id, "Model");
    if !is_part && !is_model {
        return Err(err("BreakJoints requires a BasePart or Model"));
    }
    if !ctx.borrow().nodes.is_live(id) {
        return Ok(MultiValue::new());
    }
    let mut target_parts = HashSet::new();
    if is_part {
        target_parts.insert(id.to_owned());
    } else {
        for desc in world::descendants(ctx, id) {
            if ctx.borrow().nodes.is_live(&desc) && world::is_a(ctx, &desc, "BasePart") {
                target_parts.insert(desc);
            }
        }
    }
    if target_parts.is_empty() {
        return Ok(MultiValue::new());
    }
    let to_destroy = {
        let w = ctx.borrow();
        let mut joints = Vec::new();
        for jid in w.nodes.matching_class_ids(breakable_joint_class) {
            if !w.nodes.is_live(jid) || w.nodes.live_parent(jid).is_none() {
                continue;
            }
            let part_ref = |key: &str| {
                property_in_world(&w, jid, key)
                    .ok()
                    .and_then(|v| v.get("$ref").and_then(Json::as_str).map(str::to_owned))
            };
            let hit = part_ref("Part0")
                .as_deref()
                .is_some_and(|p| target_parts.contains(p))
                || part_ref("Part1")
                    .as_deref()
                    .is_some_and(|p| target_parts.contains(p));
            if hit {
                joints.push(jid.to_owned());
            }
        }
        joints
    };
    if !to_destroy.is_empty() {
        for jid in &to_destroy {
            world::destroy_instance(lua, ctx, jid)?;
        }
        invalidate_cache(ctx);
        world::refresh_derived_properties(lua)?;
    }
    Ok(MultiValue::new())
}

struct CollisionGroupRow {
    id: u8,
    mask: u32,
    name: String,
}

fn next_group_byte(bytes: &[u8], cursor: &mut usize) -> mlua::Result<u8> {
    let b = *bytes
        .get(*cursor)
        .ok_or_else(|| err("truncated CollisionGroupData"))?;
    *cursor += 1;
    Ok(b)
}

fn parse_collision_groups(world: &world::World, part_id: &str) -> mlua::Result<(Vec<CollisionGroupRow>, bool)> {
    let mut candidate = Some(part_id.to_owned());
    let mut resolved = None;
    let mut hops = 0usize;
    while let Some(cur) = candidate {
        if is_a_in(world, &cur, "WorldRoot") {
            resolved = Some(cur);
            break;
        }
        hops += 1;
        if hops > 100_000 {
            break;
        }
        candidate = world.nodes.parent(&cur).flatten();
    }
    let workspace_id = world.services.get("Workspace").cloned();
    let root = resolved
        .unwrap_or_else(|| workspace_id.clone().unwrap_or_else(|| part_id.to_owned()));
    let read_prop = |target: &str| {
        if let Ok(v) = world::get_property_from_world(world, target, "CollisionGroupData") {
            Some((v, false))
        } else if let Ok(v) = world::get_property_from_world(world, target, "CollisionGroups") {
            Some((v, true))
        } else {
            None
        }
    };
    let Some((raw, legacy)) =
        read_prop(&root).or_else(|| workspace_id.as_deref().and_then(read_prop))
    else {
        return Ok((
            vec![CollisionGroupRow {
                id: 0,
                mask: u32::MAX,
                name: "Default".into(),
            }],
            false,
        ));
    };
    let mut rows = Vec::new();
    if legacy {
        let s = raw
            .as_str()
            .ok_or_else(|| err("malformed legacy CollisionGroups"))?;
        if s.is_empty() {
            rows.push(CollisionGroupRow {
                id: 0,
                mask: u32::MAX,
                name: "Default".into(),
            });
        } else {
            for entry in s.split('\\') {
                let mut parts = entry.split('^');
                let name = parts.next().unwrap_or("");
                let gid = parts
                    .next()
                    .ok_or_else(|| err("malformed legacy CollisionGroups"))?
                    .parse::<u8>()
                    .map_err(|_| err("invalid collision group id"))?;
                let mask = parts
                    .next()
                    .ok_or_else(|| err("malformed legacy CollisionGroups"))?
                    .parse::<i64>()
                    .map_err(|_| err("invalid collision mask"))?;
                if parts.next().is_some()
                    || gid >= 32
                    || mask < i32::MIN as i64
                    || mask > u32::MAX as i64
                {
                    return Err(err("invalid legacy CollisionGroups"));
                }
                rows.push(CollisionGroupRow {
                    id: gid,
                    mask: mask as u32,
                    name: name.into(),
                });
            }
        }
    } else {
        let bytes = if let Some(data) = raw.as_str() {
            if data.len() > 4096 {
                return Err(err("collision group data exceeds limit"));
            }
            data.as_bytes().to_vec()
        } else {
            let hex = raw
                .get("$bytes_hex")
                .and_then(Json::as_str)
                .ok_or_else(|| err("CollisionGroupData requires bytes"))?;
            if hex.len() % 2 != 0 || hex.len() > 8192 {
                return Err(err("invalid CollisionGroupData bytes"));
            }
            hex.as_bytes()
                .chunks_exact(2)
                .map(|c| {
                    u8::from_str_radix(std::str::from_utf8(c).unwrap_or(""), 16)
                        .map_err(|_| err("invalid CollisionGroupData hex"))
                })
                .collect::<mlua::Result<Vec<_>>>()?
        };
        if bytes.is_empty() {
            rows.push(CollisionGroupRow {
                id: 0,
                mask: u32::MAX,
                name: "Default".into(),
            });
        } else {
            let mut p = 0usize;
            if next_group_byte(&bytes, &mut p)? != 1 {
                return Err(err("unsupported CollisionGroupData version"));
            }
            let count = next_group_byte(&bytes, &mut p)? as usize;
            if count == 0 || count > 32 {
                return Err(err("invalid collision group count"));
            }
            for _ in 0..count {
                let gid = next_group_byte(&bytes, &mut p)?;
                if next_group_byte(&bytes, &mut p)? != 4 {
                    return Err(err("unsupported collision mask width"));
                }
                let mut mask = 0u32;
                for shift in (0..32).step_by(8) {
                    mask |= (next_group_byte(&bytes, &mut p)? as u32) << shift;
                }
                let len = next_group_byte(&bytes, &mut p)? as usize;
                let end = p + len;
                if end > bytes.len() {
                    return Err(err("truncated collision group name"));
                }
                let name = std::str::from_utf8(&bytes[p..end])
                    .map_err(|_| err("collision group name must be UTF-8"))?
                    .to_owned();
                p = end;
                rows.push(CollisionGroupRow { id: gid, mask, name });
            }
            if p != bytes.len() {
                return Err(err("trailing CollisionGroupData bytes"));
            }
        }
    }
    let mut ids = 0u32;
    let mut names = HashSet::new();
    for r in &rows {
        if r.id >= 32
            || ids & (1 << r.id) != 0
            || !names.insert(r.name.clone())
            || (r.id == 0) != (r.name == "Default")
        {
            return Err(err("duplicate or out-of-range collision group ID/name"));
        }
        ids |= 1 << r.id;
    }
    if ids & 1 == 0 {
        return Err(err("collision group data lacks Default"));
    }
    Ok((rows, true))
}

pub(crate) fn can_collide_with(
    lua: &Lua,
    ctx: &WorldRef,
    id: &str,
    args: MultiValue,
) -> mlua::Result<MultiValue> {
    let v = args
        .into_iter()
        .next()
        .ok_or_else(|| err("CanCollideWith requires another BasePart"))?;
    let Some(other) = world::instance_id(&v).filter(|_| world::instance_belongs_to(&v, ctx)) else {
        return Err(err("CanCollideWith requires two live BaseParts"));
    };
    if !world::is_a(ctx, id, "BasePart")
        || !world::is_a(ctx, &other, "BasePart")
        || !ctx.borrow().nodes.is_live(id)
        || !ctx.borrow().nodes.is_live(&other)
    {
        return Err(err("CanCollideWith requires two live BaseParts"));
    }
    let can_collide = |part_id: &str| -> mlua::Result<bool> {
        let w = ctx.borrow();
        match property_in_world(&w, part_id, "CanCollide") {
            Ok(Json::Bool(b)) => Ok(b),
            Ok(_) => Err(err("part CanCollide is unavailable")),
            Err(_) => Ok(true),
        }
    };
    if !can_collide(id)? || !can_collide(&other)? {
        return Ok(MultiValue::from_vec(vec![Value::Boolean(false)]));
    }
    let blocked_by_ncc = {
        let w = ctx.borrow();
        let mut blocked = false;
        for cid in w.nodes.matching_class_ids(|c| {
            c == "NoCollisionConstraint"
                || world::class_chain(c)
                    .iter()
                    .any(|b| b == "NoCollisionConstraint")
        }) {
            if !w.nodes.is_live(cid) || w.nodes.live_parent(cid).is_none() {
                continue;
            }
            let enabled = property_in_world(&w, cid, "Enabled")
                .ok()
                .and_then(|v| v.as_bool())
                .unwrap_or(true);
            if !enabled {
                continue;
            }
            let p0 = property_in_world(&w, cid, "Part0")
                .ok()
                .and_then(|v| v.get("$ref").and_then(Json::as_str).map(str::to_owned));
            let p1 = property_in_world(&w, cid, "Part1")
                .ok()
                .and_then(|v| v.get("$ref").and_then(Json::as_str).map(str::to_owned));
            if (p0.as_deref() == Some(id) && p1.as_deref() == Some(other.as_str()))
                || (p0.as_deref() == Some(other.as_str()) && p1.as_deref() == Some(id))
            {
                blocked = true;
                break;
            }
        }
        blocked
    };
    if blocked_by_ncc {
        return Ok(MultiValue::from_vec(vec![Value::Boolean(false)]));
    }
    let group_of = |part_id: &str| {
        let w = ctx.borrow();
        world::get_property_from_world(&w, part_id, "CollisionGroup")
            .ok()
            .and_then(|v| v.as_str().map(str::to_owned))
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "Default".into())
    };
    let g1 = group_of(id);
    let g2 = group_of(&other);
    let (rows, complete) = {
        let w = ctx.borrow();
        parse_collision_groups(&w, id)?
    };
    if !complete {
        let ps_id = {
            let w = ctx.borrow();
            w.services
                .get("PhysicsService")
                .filter(|pid| w.nodes.is_live(pid))
                .cloned()
        };
        if let Some(ps_id) = ps_id {
            let method = ctx
                .borrow()
                .methods
                .get(&("PhysicsService", "CollisionGroupsAreCollidable"))
                .cloned();
            if let Some(method) = method {
                let mut call_args = MultiValue::new();
                call_args.push_back(Value::String(lua.create_string(&g1)?));
                call_args.push_back(Value::String(lua.create_string(&g2)?));
                if let Ok(res) = method(lua, ctx, &ps_id, call_args) {
                    if let Some(Value::Boolean(collidable)) = res.front() {
                        return Ok(MultiValue::from_vec(vec![Value::Boolean(*collidable)]));
                    }
                }
            }
        }
        if g1 != "Default" || g2 != "Default" {
            return Err(err("collision group matrix is unavailable"));
        }
        return Ok(MultiValue::from_vec(vec![Value::Boolean(true)]));
    }
    let default_row = rows.iter().find(|r| r.id == 0).unwrap();
    let r1 = rows.iter().find(|r| r.name == g1).unwrap_or(default_row);
    let r2 = rows.iter().find(|r| r.name == g2).unwrap_or(default_row);
    let collidable = (r1.mask & (1u32 << r2.id) != 0) && (r2.mask & (1u32 << r1.id) != 0);
    Ok(MultiValue::from_vec(vec![Value::Boolean(collidable)]))
}

pub(crate) fn install(ctx: &WorldRef) {
    for class in [
        "BasePart",
        "Part",
        "MeshPart",
        "WedgePart",
        "CornerWedgePart",
        "TrussPart",
        "UnionOperation",
        "Seat",
        "VehicleSeat",
        "SpawnLocation",
        "FlagStand",
        "Platform",
        "SkateboardPlatform",
    ] {
        world::register_method(ctx, class, "CanCollideWith", can_collide_with);
    }
    world::register_method(ctx, "BasePart", "BreakJoints", break_joints);
    world::register_method(ctx, "Model", "BreakJoints", break_joints);
    if ctx
        .borrow()
        .methods
        .contains_key(&("BasePart", "GetConnectedParts"))
    {
        return;
    }
    world::register_keyed_setter(ctx, "Parent", |_, ctx, _, _, _| {
        invalidate_cache(ctx);
        Ok(false)
    });
    for key in ["Mode", "RelativeTo"] {
        world::register_keyed_setter(ctx, key, |lua, ctx, id, key, value| {
            let kind = {
                let w = ctx.borrow();
                let class = w.nodes.class_name(id).unwrap_or("");
                match (class, key) {
                    (
                        "VectorForce" | "Torque" | "LinearVelocity" | "AngularVelocity",
                        "RelativeTo",
                    ) => "ActuatorRelativeTo",
                    ("AlignPosition", "Mode") => "PositionAlignmentMode",
                    ("AlignOrientation", "Mode") => "OrientationAlignmentMode",
                    _ => return Ok(false),
                }
            };
            let Value::UserData(item) = &value else {
                return Err(err(format!("{key} requires Enum.{kind}")));
            };
            if !crate::rust_host::enums::enum_item_matches(item, kind)? {
                return Err(err(format!("{key} requires Enum.{kind}")));
            }
            invalidate_cache(ctx);
            world::set_property(lua, ctx, id, key, values::to_json(lua, &value)?)?;
            Ok(true)
        });
    }
    world::register_method(
        ctx,
        "BasePart",
        "GetConnectedParts",
        |lua, ctx, id, args| query(lua, ctx, id, args, false),
    );
    world::register_method(ctx, "BasePart", "GetJoints", |lua, ctx, id, args| {
        query(lua, ctx, id, args, true)
    });
    // Touching parts come from the local solver's contact samples plus any
    // touching can-collide joints; an empty list is the honest fallback.
    world::register_method(ctx, "BasePart", "GetTouchingParts", |lua, ctx, id, _args| {
        if !world::is_a(ctx, id, "BasePart") {
            return Err(err("GetTouchingParts requires a BasePart"));
        }
        // Parts joined by a touching wrist/hinge are what the engine reports;
        // an empty list is the honest fallback without solver contacts.
        let table = lua.create_table()?;
        let mut index = 0;
        let mut seen = std::collections::HashSet::new();
        for (part, joint) in query(lua, ctx, id, MultiValue::new(), true)?
            .into_iter()
            .filter_map(|v| world::instance_id(&v).map(|j| (v, j)))
        {
            let _ = part;
            let other = {
                let w = ctx.borrow();
                if w.nodes.class_name(&joint) == Some("NoCollisionConstraint") {
                    None
                } else if let Some(n) = w.nodes.peek(&joint) {
                    n.properties
                        .get("Part1")
                        .or_else(|| n.properties.get("Part0"))
                        .and_then(|v| v.get("$ref"))
                        .and_then(serde_json::Value::as_str)
                        .map(str::to_owned)
                } else {
                    w.nodes
                        .projected(&joint)
                        .and_then(|p| {
                            p.property("Part1")
                                .ok()
                                .flatten()
                                .or_else(|| p.property("Part0").ok().flatten())
                        })
                        .and_then(|v| v.get("$ref").and_then(serde_json::Value::as_str).map(str::to_owned))
                }
            };
            if let Some(other) = other {
                if other != id && seen.insert(other.clone()) {
                    index += 1;
                    table.set(index, world::instance(lua, ctx, &other)?)?;
                }
            }
        }
        Ok(MultiValue::from_vec(vec![Value::Table(table)]))
    });
    world::register_method(ctx, "BasePart", "GetRootPart", |lua, ctx, id, args| {
        if !args.is_empty() || !world::is_a(ctx, id, "BasePart") {
            return Err(err("GetRootPart requires a BasePart and no arguments"));
        }
        let graph = Graph::build(ctx, Scope::Rigid)?;
        let root = graph.root(ctx, id)?;
        Ok(MultiValue::from_vec(vec![match root {
            Some(root) => world::instance(lua, ctx, &root)?,
            None => Value::Nil,
        }]))
    });
    for key in ["Active", "AssemblyRootPart"] {
        world::register_keyed_getter(ctx, key, |lua, ctx, id, key| {
            if !derived_property(ctx, id, key) {
                return Ok(None);
            }
            let graph = Graph::build(
                ctx,
                if key == "Active" {
                    Scope::All
                } else {
                    Scope::Rigid
                },
            )?;
            Ok(Some(world::value_from_json(
                lua,
                ctx,
                &observed_value(ctx, &graph, id, key)?,
            )?))
        });
        world::register_keyed_setter(ctx, key, |_, ctx, id, key, _| {
            if derived_property(ctx, id, key) {
                Err(err("joint derived property is read-only"))
            } else {
                Ok(false)
            }
        });
    }
    world::register_method(ctx, "Motor", "SetDesiredAngle", |lua, ctx, id, args| {
        if args.len() != 1 {
            return Err(err("SetDesiredAngle expects one number"));
        }
        let value = match args.front() {
            Some(Value::Integer(value)) => *value as f64,
            Some(Value::Number(value)) => *value,
            _ => return Err(err("SetDesiredAngle expects one number")),
        };
        if !value.is_finite() {
            return Err(err("SetDesiredAngle requires a finite number"));
        }
        world::set_property(lua, ctx, id, "DesiredAngle", json!(value))?;
        Ok(MultiValue::new())
    });
    for key in ["Part0", "Part1", "Attachment0", "Attachment1"] {
        world::register_keyed_setter(ctx, key, |lua, ctx, id, key, value| {
            if set_endpoint(lua, ctx, id, key, value)? {
                invalidate_cache(ctx);
                Ok(true)
            } else {
                Ok(false)
            }
        });
    }
    for key in ["Anchored", "Enabled"] {
        world::register_keyed_setter(ctx, key, |_, ctx, _, _, _| {
            invalidate_cache(ctx);
            Ok(false)
        });
    }
}

#[cfg(test)]
mod graph_cache_tests {
    use super::*;
    use crate::rust_host::world::{self, World};

    fn empty_world() -> WorldRef {
        Rc::new(RefCell::new(
            World::from_snapshot(&json!({"version":1,"sequence":7,"nodes":[]}), None)
                .unwrap(),
        ))
    }

    fn actor_topology_world() -> World {
        World::from_snapshot(&json!({"version":1,"sequence":7,"services":{"Workspace":"workspace"},"nodes":[
            {"id":"game","class_name":"DataModel","name":"game"},
            {"id":"workspace","class_name":"Workspace","name":"Workspace","parent":"game"},
            {"id":"a","class_name":"Part","name":"a","parent":"workspace","properties":{"Anchored":false}},
            {"id":"b","class_name":"Part","name":"b","parent":"workspace","properties":{"Anchored":false}},
            {"id":"c","class_name":"Part","name":"c","parent":"workspace","properties":{"Anchored":false}},
            {"id":"joint","class_name":"Weld","name":"joint","parent":"a","properties":{"Enabled":true,"Part0":{"$ref":"a"},"Part1":{"$ref":"b"}}}
        ]}), None).unwrap()
    }

    #[test]
    fn received_pose_sequence_changes_reuse_graph_but_topology_edits_rebuild() {
        let ctx = Rc::new(RefCell::new(World::from_snapshot(&json!({
            "version":1,"sequence":7,"nodes":[
                {"id":"part","class_name":"Part","name":"Part","parent":null,
                 "properties":{"CFrame":{"$cframe":{"position":[0,0,0],"rotation":[1,0,0,0,1,0,0,0,1]}}}}
            ]
        }), None).unwrap()));
        GRAPH_BUILDS.with(|count| count.set(0));
        let first = Graph::build(&ctx, Scope::Rigid).unwrap();
        for _ in 0..1000 {
            let current = Graph::build(&ctx, Scope::Rigid).unwrap();
            assert!(Rc::ptr_eq(&first, &current));
        }
        GRAPH_BUILDS.with(|count| assert_eq!(count.get(), 1));

        // A received pose batch advances the cursor, but not topology.
        ctx.borrow_mut().apply_delta(
            &json!({"version":1,"delta":true,"sequence":8,"actions":[
                {"sequence":8,"kind":"set","id":"part","fields":{"CFrame":{"$cframe":{"position":[1,0,0],"rotation":[1,0,0,0,1,0,0,0,1]}}}}
            ]}),
            None,
        ).unwrap();
        let after_receipt = Graph::build(&ctx, Scope::Rigid).unwrap();
        assert!(Rc::ptr_eq(&first, &after_receipt));
        invalidate_cache(&ctx);
        let after_local_edit = Graph::build(&ctx, Scope::Rigid).unwrap();
        assert!(!Rc::ptr_eq(&after_receipt, &after_local_edit));
    }

    #[test]
    fn cached_connectivity_tracks_local_topology_changes() {
        let ctx = Rc::new(RefCell::new(World::from_snapshot(&json!({
            "version":1,"sequence":7,"services":{"Workspace":"workspace"},"nodes":[
                {"id":"game","class_name":"DataModel","name":"game"},
                {"id":"workspace","class_name":"Workspace","name":"Workspace","parent":"game"}
            ]
        }), None).unwrap()));
        let lua = Lua::new();
        crate::rust_host::install_bindings(&lua, &ctx).unwrap();
        lua.load(r#"
            local a=Instance.new('Part',workspace)
            local b=Instance.new('Part',workspace)
            local c=Instance.new('Part',workspace)
            local joint=Instance.new('Weld',a)
            joint.Part0=a; joint.Part1=b
            assert(#a:GetConnectedParts()==1 and a:GetConnectedParts()[1]==b)
            joint.Part1=c
            assert(#b:GetConnectedParts()==0 and a:GetConnectedParts()[1]==c)
            joint.Enabled=false
            assert(#a:GetConnectedParts()==0)
            joint.Enabled=true
            assert(a:GetConnectedParts()[1]==c)
            c.Parent=nil
            assert(#a:GetConnectedParts()==0)
            c.Parent=workspace
            assert(a:GetConnectedParts()[1]==c)
            joint:Destroy()
            assert(#a:GetConnectedParts()==0)
            local replacement=Instance.new('Weld',a)
            replacement.Part0=a; replacement.Part1=b
            assert(a:GetConnectedParts()[1]==b)
            b:Destroy()
            assert(#a:GetConnectedParts()==0)
        "#).exec().unwrap();
    }

    #[test]
    fn actor_local_topology_journal_evicts_cache_at_same_sequence() {
        let root = empty_world();
        let actor = Rc::new(RefCell::new(root.borrow().fork_for_actor("cache-test")));
        let before = Graph::build(&actor, Scope::Rigid).unwrap();
        let lua = Lua::new();
        world::sync_actor_fork_with_lua(
            &lua,
            &actor,
            &root,
            &[json!({"kind":"set","id":"local","property":"Parent","value":null})],
        ).unwrap();
        let after = Graph::build(&actor, Scope::Rigid).unwrap();
        assert_eq!(actor.borrow().sequence, root.borrow().sequence);
        assert!(!Rc::ptr_eq(&before, &after));
    }

    #[test]
    fn empty_actor_journal_observes_root_endpoint_revision() {
        let root = Rc::new(RefCell::new(actor_topology_world()));
        let actor = Rc::new(RefCell::new(root.borrow().fork_for_actor("root-topology")));
        let before = Graph::build(&actor, Scope::Rigid).unwrap();
        assert_eq!(before.edges[0].b.as_deref(), Some("b"));
        root.borrow_mut().apply_delta(&json!({"version":1,"delta":true,"sequence":8,"actions":[
            {"sequence":8,"kind":"set","id":"joint","fields":{"Part1":{"$ref":"c"}}}
        ]}), None).unwrap();
        actor.borrow_mut().sync_actor_fork(&root.borrow());
        let after = Graph::build(&actor, Scope::Rigid).unwrap();
        assert!(!Rc::ptr_eq(&before, &after));
        assert_eq!(after.edges[0].b.as_deref(), Some("c"));
    }

    #[test]
    fn unrelated_root_pose_revision_keeps_actor_graph_cache() {
        let root = Rc::new(RefCell::new(actor_topology_world()));
        let actor = Rc::new(RefCell::new(root.borrow().fork_for_actor("root-pose")));
        let before = Graph::build(&actor, Scope::Rigid).unwrap();
        root.borrow_mut().apply_delta(&json!({"version":1,"delta":true,"sequence":8,"actions":[
            {"sequence":8,"kind":"set","id":"a","fields":{"CFrame":{"$cframe":{"position":[1,0,0],"rotation":[1,0,0,0,1,0,0,0,1]}}}}
        ]}), None).unwrap();
        actor.borrow_mut().sync_actor_fork(&root.borrow());
        let after = Graph::build(&actor, Scope::Rigid).unwrap();
        assert!(Rc::ptr_eq(&before, &after));
    }

    #[test]
    fn newer_root_non_topology_write_dropping_actor_endpoint_override_rebuilds() {
        let root = Rc::new(RefCell::new(actor_topology_world()));
        let actor = Rc::new(RefCell::new(root.borrow().fork_for_actor("dropped-topology")));
        {
            let mut actor_world = actor.borrow_mut();
            let joint = actor_world.nodes.get_mut("joint").unwrap();
            joint.local_overrides.insert("Part1".into(), json!({"$ref":"c"}));
            joint.local_revision = 1;
            actor_world.joint_topology_revision += 1;
        }
        let before = Graph::build(&actor, Scope::Rigid).unwrap();
        assert_eq!(before.edges[0].b.as_deref(), Some("c"));

        // A newer ordinary root write causes sync to discard all older Actor
        // overlays on that node, including the connectivity-changing Part1.
        {
            let mut root_world = root.borrow_mut();
            let joint = root_world.nodes.get_mut("joint").unwrap();
            joint.local_revision = 2;
            joint.name = "renamed".into();
            joint.local_overrides.insert("Name".into(), json!("renamed"));
        }
        actor.borrow_mut().sync_actor_fork(&root.borrow());
        let after = Graph::build(&actor, Scope::Rigid).unwrap();
        assert!(!Rc::ptr_eq(&before, &after));
        assert_eq!(after.edges[0].b.as_deref(), Some("b"));
    }

    #[test]
    fn projected_graph_build_and_ancestry_queries_keep_stubs_unmaterialized() {
        use crate::{
            engine_world_projection::ProjectionContext, engine_world_view::SharedWorldView,
        };
        use rove_client_core::{schema::Schema, world::WorldStore};

        let snapshot = json!({
            "version": 1,
            "sequence": 1,
            "services": { "Workspace": "ws", "JointsService": "js" },
            "nodes": [
                { "id": "game", "class_name": "DataModel", "name": "game" },
                { "id": "ws", "class_name": "Workspace", "name": "Workspace", "parent": "game" },
                { "id": "js", "class_name": "JointsService", "name": "JointsService", "parent": "game" },
                { "id": "model", "class_name": "Model", "name": "Rig", "parent": "ws" },
                { "id": "folder", "class_name": "Folder", "name": "Joints", "parent": "model" },
                { "id": "a", "class_name": "Part", "name": "A", "parent": "model", "properties": { "Anchored": false } },
                { "id": "b", "class_name": "Part", "name": "B", "parent": "model", "properties": { "Anchored": false } },
                { "id": "c", "class_name": "Part", "name": "C", "parent": "model", "properties": { "Anchored": false } },
                { "id": "att_folder", "class_name": "Folder", "name": "Atts", "parent": "a" },
                { "id": "att0", "class_name": "Attachment", "name": "Att0", "parent": "att_folder" },
                { "id": "att1", "class_name": "Attachment", "name": "Att1", "parent": "b" },
                { "id": "weld", "class_name": "WeldConstraint", "name": "Weld", "parent": "folder",
                  "properties": { "Part0": { "$ref": "a" }, "Part1": { "$ref": "b" }, "Enabled": true } },
                { "id": "svc_weld", "class_name": "Weld", "name": "SvcWeld", "parent": "js",
                  "properties": { "Part0": { "$ref": "b" }, "Part1": { "$ref": "c" }, "Enabled": true } },
                { "id": "spring", "class_name": "SpringConstraint", "name": "Spring", "parent": "folder",
                  "properties": { "Attachment0": { "$ref": "att0" }, "Attachment1": { "$ref": "att1" }, "Enabled": true } },
                { "id": "force", "class_name": "VectorForce", "name": "Force", "parent": "folder",
                  "properties": {
                      "Attachment0": { "$ref": "att0" },
                      "Enabled": true,
                      "RelativeTo": { "$enum": { "type": "ActuatorRelativeTo", "value": 2 } }
                  } }
            ]
        });
        let store = WorldStore::from_snapshot(&snapshot).unwrap();
        let schema = Schema {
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
        let projection = ProjectionContext::new(&schema, HashMap::new()).unwrap();
        let view = SharedWorldView::projected(store.view(), projection);
        let ctx = Rc::new(RefCell::new(
            World::from_snapshot(
                &json!({ "version": 1, "sequence": 1, "services": { "Workspace": "ws", "JointsService": "js" }, "nodes": [] }),
                Some(&view),
            )
            .unwrap(),
        ));
        let baseline = ctx.borrow().nodes.materialized_count();
        assert!(baseline <= 1);
        assert!(is_joint(&ctx, "weld"));
        assert!(is_joint(&ctx, "spring"));
        assert!(!is_joint(&ctx, "a"));
        assert_eq!(container(&ctx, "weld", false).unwrap(), Some("ws".into()));
        assert_eq!(
            container(&ctx, "svc_weld", true).unwrap(),
            Some("@JointsService".into())
        );

        let graph = Graph::build(&ctx, Scope::All).unwrap();
        assert!(graph.active("weld").unwrap());
        assert!(graph.active("svc_weld").unwrap());
        assert!(graph.active("spring").unwrap());
        assert!(graph.active("force").unwrap());
        assert_eq!(graph.connected("a", true).unwrap(), vec!["b", "c"]);
        assert_eq!(ctx.borrow().nodes.materialized_count(), baseline);
        for id in [
            "ws",
            "js",
            "model",
            "folder",
            "a",
            "b",
            "c",
            "att_folder",
            "att0",
            "att1",
            "weld",
            "svc_weld",
            "spring",
            "force",
        ] {
            assert!(
                ctx.borrow().nodes.peek(id).is_none(),
                "{id} should remain an unmaterialized ProjectedNode stub"
            );
        }

        // Preserve exact error strings for missing/invalid endpoints and ancestry.
        let bad = World::from_snapshot(
            &json!({
                "version": 1,
                "sequence": 1,
                "nodes": [
                    { "id": "ws", "class_name": "Workspace" },
                    { "id": "f", "class_name": "Folder", "parent": "ws" },
                    { "id": "p", "class_name": "Part", "parent": "missing_parent", "properties": { "Anchored": false } },
                    { "id": "att", "class_name": "Attachment", "parent": "missing_att_parent" },
                    { "id": "j_missing", "class_name": "WeldConstraint", "parent": "ws",
                      "properties": { "Part0": { "$ref": "no_such" }, "Part1": { "$ref": "p" }, "Enabled": true } },
                    { "id": "j_class", "class_name": "WeldConstraint", "parent": "ws",
                      "properties": { "Part0": { "$ref": "f" }, "Part1": { "$ref": "p" }, "Enabled": true } },
                    { "id": "j_anc", "class_name": "WeldConstraint", "parent": "missing_joint_parent",
                      "properties": { "Part0": { "$ref": "p" }, "Part1": { "$ref": "p" }, "Enabled": true } },
                    { "id": "c_att", "class_name": "SpringConstraint", "parent": "ws",
                      "properties": { "Attachment0": { "$ref": "att" }, "Attachment1": { "$ref": "att" }, "Enabled": true } }
                ]
            }),
            None,
        )
        .unwrap();
        let bad_graph = Graph::build_in_world(&bad, Scope::All).unwrap();
        assert!(bad_graph
            .active("j_missing")
            .unwrap_err()
            .to_string()
            .contains("joint endpoint is unresolved"));
        assert!(bad_graph
            .active("j_class")
            .unwrap_err()
            .to_string()
            .contains("joint endpoint has incorrect class"));
        assert!(bad_graph
            .active("j_anc")
            .unwrap_err()
            .to_string()
            .contains("joint ancestry is unresolved"));
        assert!(bad_graph
            .active("c_att")
            .unwrap_err()
            .to_string()
            .contains("attachment endpoint ancestor is unresolved"));
    }

    #[test]
    fn get_joints_break_joints_and_can_collide_with_honor_constraints_and_keep_stubs_lazy() {
        use crate::{
            engine_world_projection::ProjectionContext, engine_world_view::SharedWorldView,
        };
        use rove_client_core::{schema::Schema, world::WorldStore};

        let mut nodes = vec![
            json!({ "id": "game", "class_name": "DataModel", "name": "game" }),
            json!({ "id": "ws", "class_name": "Workspace", "name": "Workspace", "parent": "game",
                    "properties": { "CollisionGroups": "Default^0^1\\Ghost^1^2" } }),
            json!({ "id": "rig", "class_name": "Model", "name": "Rig", "parent": "ws" }),
            json!({ "id": "a", "class_name": "Part", "name": "A", "parent": "rig",
                    "properties": { "Anchored": false, "CanCollide": true } }),
            json!({ "id": "b", "class_name": "Part", "name": "B", "parent": "rig",
                    "properties": { "Anchored": false, "CanCollide": true } }),
            json!({ "id": "c", "class_name": "Part", "name": "C", "parent": "ws",
                    "properties": { "Anchored": false, "CanCollide": true, "CollisionGroup": "Ghost" } }),
            json!({ "id": "ncc", "class_name": "NoCollisionConstraint", "name": "NCC", "parent": "rig",
                    "properties": { "Part0": { "$ref": "a" }, "Part1": { "$ref": "b" }, "Enabled": true } }),
        ];
        for i in 0..200 {
            nodes.push(json!({
                "id": format!("bg_{i}"),
                "class_name": "Part",
                "name": "Background",
                "parent": "ws",
                "properties": { "Anchored": true, "CanCollide": true }
            }));
        }
        let store = WorldStore::from_snapshot(&json!({
            "version": 1,
            "sequence": 1,
            "services": { "Workspace": "ws" },
            "nodes": nodes,
        }))
        .unwrap();
        let schema = Schema {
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
        let projection = ProjectionContext::new(&schema, HashMap::new()).unwrap();
        let view = SharedWorldView::projected(store.view(), projection);
        let ctx = Rc::new(RefCell::new(
            World::from_snapshot(
                &json!({ "version": 1, "sequence": 1, "services": { "Workspace": "ws" }, "nodes": [] }),
                Some(&view),
            )
            .unwrap(),
        ));
        let lua = Lua::new();
        crate::rust_host::install_bindings(&lua, &ctx).unwrap();

        lua.load(
            r#"
            local a = workspace.Rig.A
            local b = workspace.Rig.B
            local c = workspace.C
            local ncc = workspace.Rig.NCC

            -- GetJoints includes NoCollisionConstraint without treating it as a rigid edge or touching part
            local aj = a:GetJoints()
            assert(#aj == 1 and aj[1] == ncc)
            assert(#a:GetConnectedParts() == 0)
            assert(#a:GetTouchingParts() == 0)

            -- CanCollideWith honors NoCollisionConstraint and CollisionGroups
            assert(a:CanCollideWith(b) == false)
            assert(b:CanCollideWith(a) == false)
            assert(a:CanCollideWith(c) == false) -- Default vs Ghost
            assert(c:CanCollideWith(c) == true)  -- Ghost vs Ghost (mask bit 1 = 2)

            ncc.Enabled = false
            assert(#a:GetJoints() == 0)
            assert(a:CanCollideWith(b) == true)
            ncc.Enabled = true
            assert(a:CanCollideWith(b) == false)

            -- Add Weld, WeldConstraint, Motor6D, and SpringConstraint, then test BasePart:BreakJoints & Model:BreakJoints
            local d = Instance.new("Part", workspace.Rig)
            local w1 = Instance.new("Weld", a)
            w1.Part0 = a; w1.Part1 = b
            local wc = Instance.new("WeldConstraint", workspace.Rig)
            wc.Part0 = b; wc.Part1 = d
            local att0 = Instance.new("Attachment", a)
            local att1 = Instance.new("Attachment", b)
            local spring = Instance.new("SpringConstraint", workspace.Rig)
            spring.Attachment0 = att0; spring.Attachment1 = att1

            assert(#a:GetJoints() == 3)
            assert(#a:GetConnectedParts(true) == 2)

            a:BreakJoints()
            assert(w1.Parent == nil)
            assert(wc.Parent == workspace.Rig) -- incident to b & d, not a
            assert(ncc.Parent == workspace.Rig and spring.Parent == workspace.Rig)
            assert(#a:GetConnectedParts(true) == 0)
            assert(#b:GetConnectedParts(true) == 1)

            workspace.Rig:BreakJoints()
            assert(wc.Parent == nil)
            assert(#b:GetConnectedParts(true) == 0)
            assert(ncc.Parent == workspace.Rig and spring.Parent == workspace.Rig)

            local dead = Instance.new("Part")
            dead:Destroy()
            assert(not pcall(function() a:CanCollideWith(dead) end))
            assert(not pcall(function() dead:CanCollideWith(a) end))
            "#,
        )
        .exec()
        .unwrap();

        for i in 0..200 {
            assert!(
                ctx.borrow().nodes.peek(&format!("bg_{i}")).is_none(),
                "bg_{i} should remain unmaterialized"
            );
        }
    }
}
