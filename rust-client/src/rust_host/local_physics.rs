//! Bounded in-VM rigid-body, mover, constraint, Humanoid, and touch simulation.
//!
//! Designed for two execution modes:
//! 1. Explicit `Workspace:StepPhysics(dt, parts?)` / `stepphysics(dt, parts?)`,
//!    which steps all unanchored `BasePart`s in `parts` (or the `WorldRoot`).
//! 2. Automatic per-frame stepping inside `frame_phases::step`, with an `O(1)`
//!    zero-allocation fast exit when idle so passive unanchored snapshot parts
//!    stay untouched unless physics motion, movers, Humanoid intents, or
//!    `setphysicsenabled(true)` are active.

use super::super::{
    actors, cframe::CFrameValue, closures, humanoid_state, joint_graph, signals, world,
};
use mlua::{Lua, MultiValue, Value};
use serde_json::{json, Value as Json};
use std::{
    cell::RefCell,
    collections::{BTreeSet, HashMap, HashSet},
    rc::{Rc, Weak},
};

const DEFAULT_GRAVITY: f64 = 196.2;
const DEFAULT_WALK_SPEED: f64 = 16.0;
const DEFAULT_JUMP_POWER: f64 = 50.0;
const DEFAULT_JUMP_HEIGHT: f64 = 7.2;
const MOVE_TO_ARRIVAL_RADIUS: f64 = 1.5;
const MOVE_TO_TIMEOUT_SECONDS: f64 = 8.0;
const MAX_AUTO_DT: f64 = 0.25;
const MAX_EXPLICIT_DT: f64 = 2.0;
const MAX_SUBSTEP_DT: f64 = 1.0 / 60.0;
const MAX_AUTO_SUBSTEPS: usize = 16;
const MAX_EXPLICIT_SUBSTEPS: usize = 120;
const MAX_SIMULATED_ASSEMBLIES: usize = 512;
const MAX_COLLIDERS: usize = 8_192;
const MAX_ACTIVE_TOUCHES: usize = 4_096;
const MAX_LINEAR_SPEED: f64 = 16_384.0;
const MAX_ANGULAR_SPEED: f64 = 1_024.0;
const TOUCH_MARGIN: f64 = 2.0e-3;
const DEFAULT_FALLEN_PARTS_DESTROY_HEIGHT: f64 = -500.0;
const BOUNCE_VELOCITY_THRESHOLD: f64 = 1.0;
const IDENTITY_ROT: [f64; 9] = [1.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 1.0];

const MOVER_CLASSES: &[&str] = &[
    "BodyVelocity",
    "BodyPosition",
    "BodyGyro",
    "BodyForce",
    "BodyThrust",
    "BodyAngularVelocity",
    "LinearVelocity",
    "VectorForce",
    "AlignPosition",
    "AlignOrientation",
    "AngularVelocity",
    "Torque",
];

const MECHANICAL_CONSTRAINT_CLASSES: &[&str] = &[
    "SpringConstraint",
    "RopeConstraint",
    "RodConstraint",
    "HingeConstraint",
    "PrismaticConstraint",
];

#[derive(Clone)]
struct LocalPhysicsRef(Rc<RefCell<LocalPhysicsState>>);

#[derive(Clone, Debug)]
struct MoveToGoal {
    point: [f64; 3],
    part_id: Option<String>,
    elapsed: f64,
}

#[derive(Clone, Debug, Default)]
struct HumanoidController {
    move_to: Option<MoveToGoal>,
    pending_state: Option<i32>,
    grounded: bool,
    initialized: bool,
    last_speed: f64,
}

#[derive(Default)]
struct LocalPhysicsState {
    full_gravity_enabled: bool,
    world_ptr: usize,
    initial_scan_done: bool,
    idle_sequence: u64,
    idle_topology_revision: u64,
    idle_node_count: usize,
    last_mutations_stamp: (usize, usize),
    last_intent_sequence: u64,
    active_roots: HashSet<String>,
    active_humanoids: HashMap<String, HumanoidController>,
    local_owned_humanoids: HashSet<String>,
    active_touches: BTreeSet<(String, String)>,
}

impl LocalPhysicsState {
    fn reset_for_world(&mut self, world_ptr: usize) {
        self.world_ptr = world_ptr;
        self.initial_scan_done = false;
        self.idle_sequence = u64::MAX;
        self.idle_topology_revision = u64::MAX;
        self.idle_node_count = usize::MAX;
        self.last_mutations_stamp = (0, 0);
        self.last_intent_sequence = 0;
        self.active_roots.clear();
        self.active_humanoids.clear();
        self.local_owned_humanoids.clear();
        self.active_touches.clear();
    }
}

fn err(msg: impl Into<String>) -> mlua::Error {
    mlua::Error::RuntimeError(msg.into())
}

pub(crate) fn install(lua: &Lua) -> mlua::Result<()> {
    let state = Rc::new(RefCell::new(LocalPhysicsState::default()));
    lua.set_app_data(LocalPhysicsRef(state.clone()));
    let globals = lua.globals();

    let set_state = state.clone();
    let set_enabled = lua.create_function(move |lua, value: Value| {
        let Value::Boolean(enabled) = value else {
            return Err(err("setphysicsenabled expects a boolean"));
        };
        if let Some(weak) = lua.app_data_ref::<Weak<RefCell<world::World>>>() {
            if let Some(ctx) = weak.upgrade() {
                drop(weak);
                install_world(&ctx);
            }
        }
        let mut guard = set_state.borrow_mut();
        guard.full_gravity_enabled = enabled;
        if enabled {
            guard.idle_node_count = usize::MAX;
        }
        Ok(())
    })?;
    closures::mark_executor_closure(lua, &set_enabled)?;
    globals.set("setphysicsenabled", set_enabled)?;

    let get_state = state;
    let is_enabled =
        lua.create_function(move |_, ()| Ok(get_state.borrow().full_gravity_enabled))?;
    closures::mark_executor_closure(lua, &is_enabled)?;
    globals.set("isphysicsenabled", is_enabled)?;

    let step_fn = lua.create_function(|lua, args: MultiValue| {
        let ctx = lua
            .app_data_ref::<Weak<RefCell<world::World>>>()
            .and_then(|w| w.upgrade())
            .ok_or_else(|| err("stepphysics requires an installed world"))?;
        install_world(&ctx);
        let root = resolve_default_world_root(&ctx, args.get(1))?;
        step_physics_method(lua, &ctx, &root, args)
    })?;
    closures::mark_executor_closure(lua, &step_fn)?;
    globals.set("stepphysics", step_fn)?;

    Ok(())
}

pub(crate) fn install_world(ctx: &world::WorldRef) {
    if !ctx.borrow().method_names.contains("StepPhysics") {
        world::register_method(ctx, "WorldRoot", "StepPhysics", step_physics_method);
    }
}

fn resolve_default_world_root(
    ctx: &world::WorldRef,
    parts_arg: Option<&Value>,
) -> mlua::Result<String> {
    if let Some(Value::Table(tbl)) = parts_arg {
        if let Ok(first) = tbl.raw_get::<Value>(1) {
            if let Some(part_id) =
                world::instance_id(&first).filter(|_| world::instance_belongs_to(&first, ctx))
            {
                if let Ok(Some(root)) = joint_graph::container(ctx, &part_id, false) {
                    return Ok(root);
                }
            }
        }
    }
    let ws = {
        let w = ctx.borrow();
        w.services
            .get("Workspace")
            .cloned()
            .filter(|id| w.nodes.is_live(id))
            .or_else(|| w.nodes.first_live_id_of_class("Workspace"))
            .or_else(|| w.nodes.first_live_id_of_class("WorldModel"))
    };
    ws.ok_or_else(|| err("Workspace is unavailable"))
}

fn step_physics_method(
    lua: &Lua,
    ctx: &world::WorldRef,
    root_id: &str,
    args: MultiValue,
) -> mlua::Result<MultiValue> {
    if !ctx.borrow().nodes.is_live(root_id) || !world::is_a(ctx, root_id, "WorldRoot") {
        return Err(err("StepPhysics requires a live WorldRoot"));
    }
    if args.is_empty() || args.len() > 2 {
        return Err(err(
            "StepPhysics expects deltaTime and an optional parts table",
        ));
    }
    let dt = match &args[0] {
        Value::Integer(n) => *n as f64,
        Value::Number(n) => *n,
        _ => return Err(err("StepPhysics expects a finite non-negative number")),
    };
    if !dt.is_finite() || dt < 0.0 {
        return Err(err("StepPhysics expects a finite non-negative number"));
    }
    let filter_parts: Option<HashSet<String>> = match args.get(1) {
        None | Some(Value::Nil) => None,
        Some(Value::Table(tbl)) => {
            let len = tbl.raw_len();
            if len > 4_096 {
                return Err(err("StepPhysics parts table exceeds 4096 entries"));
            }
            let mut ids = HashSet::with_capacity(len);
            for i in 1..=len {
                let item: Value = tbl.raw_get(i)?;
                let id = world::instance_id(&item)
                    .filter(|_| world::instance_belongs_to(&item, ctx))
                    .ok_or_else(|| err("StepPhysics parts must be BaseParts in this world"))?;
                if !ctx.borrow().nodes.is_live(&id)
                    || !world::is_a(ctx, &id, "BasePart")
                    || world::is_a(ctx, &id, "Terrain")
                {
                    return Err(err("StepPhysics parts must be live movable BaseParts"));
                }
                ids.insert(id);
            }
            Some(ids)
        }
        Some(_) => return Err(err("StepPhysics parts must be a table of BaseParts or nil")),
    };

    if dt == 0.0 {
        return Ok(MultiValue::new());
    }
    let state_ref = ensure_state(lua);
    run_simulation(
        lua,
        ctx,
        &state_ref,
        root_id,
        dt.min(MAX_EXPLICIT_DT),
        MAX_EXPLICIT_SUBSTEPS,
        true,
        filter_parts.as_ref(),
    )?;
    Ok(MultiValue::new())
}

fn ensure_state(lua: &Lua) -> Rc<RefCell<LocalPhysicsState>> {
    if let Some(existing) = lua.app_data_ref::<LocalPhysicsRef>() {
        return existing.0.clone();
    }
    let created = Rc::new(RefCell::new(LocalPhysicsState::default()));
    lua.set_app_data(LocalPhysicsRef(created.clone()));
    created
}

/// Automatic per-frame simulation hook called by `frame_phases::step`.
/// Executes in `O(1)` (`0` heap allocations) when no local physics activity exists.
pub(crate) fn step_auto(lua: &Lua, ctx: &world::WorldRef, elapsed: f64) -> mlua::Result<()> {
    install_world(ctx);
    if world::uses_actor_namespace(ctx) || !elapsed.is_finite() || elapsed <= 0.0 {
        return Ok(());
    }
    let Some(state_app) = lua.app_data_ref::<LocalPhysicsRef>() else {
        return Ok(());
    };
    let state_rc = state_app.0.clone();
    drop(state_app);

    let world_ptr = Rc::as_ptr(ctx) as usize;
    let (sequence, topology_rev, node_count, mutations_stamp, intents_max_seq) = {
        let w = ctx.borrow();
        let mut_stamp = w
            .effects
            .get("mutations")
            .and_then(Json::as_array)
            .map_or((0, 0), |rows| (rows.as_ptr() as usize, rows.len()));
        let max_intent = w
            .effects
            .get("movement_intents")
            .and_then(Json::as_array)
            .and_then(|rows| rows.last())
            .and_then(|last| last.get("sequence"))
            .and_then(Json::as_u64)
            .unwrap_or(0);
        (
            w.sequence,
            w.joint_topology_revision,
            w.nodes.len(),
            mut_stamp,
            max_intent,
        )
    };

    // O(1) zero-allocation fast exit when nothing has changed and nothing is awake.
    {
        let mut st = state_rc.borrow_mut();
        if st.world_ptr != world_ptr {
            st.reset_for_world(world_ptr);
        }
        if !st.full_gravity_enabled
            && st.initial_scan_done
            && st.active_roots.is_empty()
            && st.active_humanoids.is_empty()
            && st.active_touches.is_empty()
            && st.idle_sequence == sequence
            && st.idle_topology_revision == topology_rev
            && st.idle_node_count == node_count
            && st.last_mutations_stamp == mutations_stamp
            && intents_max_seq <= st.last_intent_sequence
        {
            return Ok(());
        }
    }

    let workspace_id = {
        let w = ctx.borrow();
        w.services
            .get("Workspace")
            .filter(|id| w.nodes.is_live(id))
            .cloned()
            .or_else(|| w.nodes.first_live_id_of_class("Workspace"))
    };
    let Some(workspace_id) = workspace_id else {
        let mut st = state_rc.borrow_mut();
        st.initial_scan_done = true;
        st.idle_sequence = sequence;
        st.idle_topology_revision = topology_rev;
        st.idle_node_count = node_count;
        st.last_mutations_stamp = mutations_stamp;
        st.last_intent_sequence = intents_max_seq;
        return Ok(());
    };

    let live_excluded_char = live_detached_character_root(ctx, &state_rc.borrow());
    harvest_activity(
        ctx,
        &mut state_rc.borrow_mut(),
        &workspace_id,
        live_excluded_char.as_ref(),
        sequence,
        topology_rev,
        node_count,
        mutations_stamp,
    );

    let should_run = {
        let st = state_rc.borrow();
        st.full_gravity_enabled
            || !st.active_roots.is_empty()
            || !st.active_humanoids.is_empty()
            || !st.active_touches.is_empty()
    };
    if !should_run {
        return Ok(());
    }

    run_simulation(
        lua,
        ctx,
        &state_rc,
        &workspace_id,
        elapsed.min(MAX_AUTO_DT),
        MAX_AUTO_SUBSTEPS,
        false,
        None,
    )
}

#[derive(Clone)]
struct ExcludedLiveCharacter {
    humanoid_id: Option<String>,
    root_id: Option<String>,
}

/// Identify `LocalPlayer.Character` when it is driven by detached `LivePhysicsSimulator`
/// (`SharedWorldView` projected character or external `physics_feedback`).
fn live_detached_character_root(
    ctx: &world::WorldRef,
    state: &LocalPhysicsState,
) -> Option<ExcludedLiveCharacter> {
    let local_player = {
        let w = ctx.borrow();
        w.snapshot
            .get("local_player")
            .and_then(Json::as_str)
            .map(str::to_owned)?
    };
    let char_id = world::get_property(ctx, &local_player, "Character")
        .ok()
        .and_then(|v| v.get("$ref").and_then(Json::as_str).map(str::to_owned))?;
    if !ctx.borrow().nodes.is_live(&char_id) {
        return None;
    }
    let children = world::children(ctx, &char_id);
    let humanoid_id = children
        .iter()
        .find(|id| world::is_a(ctx, id, "Humanoid"))
        .cloned();
    let root_id = resolve_character_root(ctx, &char_id, humanoid_id.as_deref(), &children);

    let is_live_detached = {
        let w = ctx.borrow();
        let projected_char = w.nodes.projected(&char_id).is_some()
            || root_id
                .as_deref()
                .is_some_and(|r| w.nodes.projected(r).is_some());
        let has_external_feedback = humanoid_id.as_deref().is_some_and(|hid| {
            !state.local_owned_humanoids.contains(hid)
                && w.nodes.get(hid).is_some_and(|n| {
                    n.local_overrides.contains_key("__HumanoidStateFeedback")
                        || n.local_overrides.contains_key("__HumanoidRunningFeedback")
                })
        });
        let incomplete_snapshot_root = root_id.as_deref().is_some_and(|r| {
            w.nodes.server_owned(r) == Some(true)
                && (world::get_property_from_world(&w, r, "CFrame").is_err()
                    || world::get_property_from_world(&w, r, "Size").is_err()
                    || world::get_property_from_world(&w, r, "Anchored").is_err())
        });
        projected_char || has_external_feedback || incomplete_snapshot_root
    };

    is_live_detached.then_some(ExcludedLiveCharacter {
        humanoid_id,
        root_id,
    })
}

fn resolve_character_root(
    ctx: &world::WorldRef,
    char_id: &str,
    humanoid_id: Option<&str>,
    children: &[String],
) -> Option<String> {
    if let Some(hid) = humanoid_id {
        if let Ok(rp) = world::get_property(ctx, hid, "RootPart") {
            if let Some(id) = rp.get("$ref").and_then(Json::as_str) {
                if ctx.borrow().nodes.is_live(id) && world::is_a(ctx, id, "BasePart") {
                    return Some(id.to_owned());
                }
            }
        }
    }
    if let Ok(pp) = world::get_property(ctx, char_id, "PrimaryPart") {
        if let Some(id) = pp.get("$ref").and_then(Json::as_str) {
            if ctx.borrow().nodes.is_live(id) && world::is_a(ctx, id, "BasePart") {
                return Some(id.to_owned());
            }
        }
    }
    for candidate_name in ["HumanoidRootPart", "Torso", "UpperTorso"] {
        if let Some(found) = children.iter().find(|id| {
            ctx.borrow().nodes.name_matches(id, candidate_name) && world::is_a(ctx, id, "BasePart")
        }) {
            return Some(found.clone());
        }
    }
    None
}

#[allow(clippy::too_many_arguments)]
fn harvest_activity(
    ctx: &world::WorldRef,
    state: &mut LocalPhysicsState,
    workspace_id: &str,
    excluded: Option<&ExcludedLiveCharacter>,
    sequence: u64,
    topology_rev: u64,
    node_count: usize,
    mutations_stamp: (usize, usize),
) {
    let excluded_root = excluded.and_then(|e| e.root_id.as_deref());
    let excluded_hum = excluded.and_then(|e| e.humanoid_id.as_deref());

    // 1. Observe new movement_intents without consuming them.
    let new_intents: Vec<Json> = {
        let w = ctx.borrow();
        w.effects
            .get("movement_intents")
            .and_then(Json::as_array)
            .map(|intents| {
                intents
                    .iter()
                    .filter(|i| {
                        i.get("sequence").and_then(Json::as_u64).unwrap_or(0)
                            > state.last_intent_sequence
                    })
                    .cloned()
                    .collect()
            })
            .unwrap_or_default()
    };
    for intent in &new_intents {
        let seq = intent.get("sequence").and_then(Json::as_u64).unwrap_or(0);
        if seq > state.last_intent_sequence {
            state.last_intent_sequence = seq;
        }
        let Some(kind) = intent.get("kind").and_then(Json::as_str) else {
            continue;
        };
        let Some(inst_id) = intent.get("instance_id").and_then(Json::as_str) else {
            continue;
        };
        let inst_class = ctx.borrow().nodes.class_name(inst_id).map(str::to_owned);
        let target_hum = match inst_class.as_deref() {
            Some("Humanoid") => Some(inst_id.to_owned()),
            Some("Player") => world::get_property(ctx, inst_id, "Character")
                .ok()
                .and_then(|v| v.get("$ref").and_then(Json::as_str).map(str::to_owned))
                .and_then(|cid| {
                    world::children(ctx, &cid)
                        .into_iter()
                        .find(|c| world::is_a(ctx, c, "Humanoid"))
                }),
            _ => None,
        };
        if let Some(hid) = target_hum {
            if excluded_hum != Some(hid.as_str()) {
                apply_humanoid_intent(state, &hid, kind, intent);
            }
        } else if kind == "AssemblyLinearVelocity" && excluded_root != Some(inst_id) {
            state.active_roots.insert(inst_id.to_owned());
        }
    }

    // 2. Check cached mover/constraint instances (`NodeMap::class_ids_any` is cached!).
    let mover_ids = ctx.borrow().nodes.class_ids_any(MOVER_CLASSES);
    for mover_id in mover_ids {
        if let Some(part_id) = active_mover_target_part(ctx, &mover_id, workspace_id) {
            if excluded_root != Some(part_id.as_str()) {
                state.active_roots.insert(part_id);
            }
        }
    }
    let constraint_ids = ctx
        .borrow()
        .nodes
        .class_ids_any(MECHANICAL_CONSTRAINT_CLASSES);
    for cid in constraint_ids {
        if let Some(parts) = active_mechanical_constraint_parts(ctx, &cid, workspace_id) {
            for part_id in parts.into_iter().flatten() {
                if excluded_root != Some(part_id.as_str()) {
                    state.active_roots.insert(part_id);
                }
            }
        }
    }

    // 3. Check Humanoids for active local intents (`MoveDirection`, `Jump`).
    let humanoid_ids = ctx.borrow().nodes.class_ids("Humanoid");
    for hid in humanoid_ids {
        if excluded_hum == Some(hid.as_str()) || !ctx.borrow().nodes.is_live(&hid) {
            continue;
        }
        if state.active_humanoids.contains_key(&hid) {
            continue;
        }
        if humanoid_has_local_intent(ctx, &hid) {
            state.active_humanoids.entry(hid).or_default();
        }
    }

    // 4. Initial snapshot scan (only for non-projected standalone snapshots) + incremental mutation scan.
    if !state.initial_scan_done {
        state.initial_scan_done = true;
        let has_projected_root = {
            let w = ctx.borrow();
            w.nodes
                .first_live_id_of_class("DataModel")
                .is_some_and(|dm| w.nodes.projected(&dm).is_some())
        };
        if !has_projected_root && node_count <= 4_096 {
            let candidates: Vec<String> = {
                let w = ctx.borrow();
                w.nodes
                    .materialized_values()
                    .filter(|n| !n.destroyed && has_active_local_velocity_on_node(n))
                    .map(|n| n.id.clone())
                    .collect()
            };
            for id in candidates {
                if excluded_root != Some(id.as_str())
                    && world::is_a(ctx, &id, "BasePart")
                    && !world::is_a(ctx, &id, "Terrain")
                {
                    state.active_roots.insert(id);
                }
            }
        }
    }

    if state.last_mutations_stamp != mutations_stamp && mutations_stamp.1 > 0 {
        let candidate_ids: Vec<String> = {
            let w = ctx.borrow();
            if let Some(rows) = w.effects.get("mutations").and_then(Json::as_array) {
                if rows.len() <= 512 {
                    rows.iter()
                        .filter_map(|r| r.get("id").and_then(Json::as_str).map(str::to_owned))
                        .collect()
                } else {
                    w.nodes
                        .materialized_values()
                        .filter(|n| !n.destroyed && has_active_local_velocity_on_node(n))
                        .map(|n| n.id.clone())
                        .collect()
                }
            } else {
                Vec::new()
            }
        };
        for id in candidate_ids {
            if excluded_root == Some(id.as_str()) {
                continue;
            }
            if world::is_a(ctx, &id, "BasePart")
                && !world::is_a(ctx, &id, "Terrain")
                && part_has_active_local_velocity(ctx, &id)
            {
                state.active_roots.insert(id);
            }
        }
    }

    state.idle_sequence = sequence;
    state.idle_topology_revision = topology_rev;
    state.idle_node_count = node_count;
    state.last_mutations_stamp = mutations_stamp;
}

fn apply_humanoid_intent(
    state: &mut LocalPhysicsState,
    hid: &str,
    kind: &str,
    intent: &Json,
) {
    let entry = state.active_humanoids.entry(hid.to_owned()).or_default();
    match kind {
        "MoveTo" => {
            if let Some(pt) = parse_vec3_any(intent.get("vector")) {
                let part_id = intent
                    .get("part_id")
                    .and_then(Json::as_str)
                    .map(str::to_owned);
                entry.move_to = Some(MoveToGoal {
                    point: pt,
                    part_id,
                    elapsed: 0.0,
                });
            }
        }
        "Move" | "CancelMoveTo" => {
            entry.move_to = None;
        }
        "ChangeState" => {
            if let Some(val) = intent.get("state_value").and_then(Json::as_i64) {
                entry.pending_state = Some(val as i32);
            }
        }
        _ => {}
    }
}

fn humanoid_has_local_intent(ctx: &world::WorldRef, hid: &str) -> bool {
    let w = ctx.borrow();
    let Some(node) = w.nodes.peek(hid) else {
        return false;
    };
    if node
        .local_overrides
        .get("Jump")
        .or_else(|| node.properties.get("Jump"))
        .and_then(Json::as_bool)
        == Some(true)
    {
        return true;
    }
    if node
        .local_overrides
        .get("__HumanoidMoveInput")
        .and_then(|v| parse_vec3_any(Some(v)))
        .is_some_and(|v| v[0] != 0.0 || v[2] != 0.0)
    {
        return true;
    }
    if node
        .local_overrides
        .get("MoveDirection")
        .or_else(|| node.properties.get("MoveDirection"))
        .and_then(|v| parse_vec3_any(Some(v)))
        .is_some_and(|v| v[0] != 0.0 || v[2] != 0.0)
    {
        return true;
    }
    false
}

fn has_active_local_velocity_on_node(node: &world::Node) -> bool {
    if node.server_owned && node.local_revision == 0 {
        return false;
    }
    for key in ["AssemblyLinearVelocity", "AssemblyAngularVelocity"] {
        if let Some(ovr) = node.local_overrides.get(key) {
            if parse_vec3_any(Some(ovr)).is_some_and(non_zero_vec3) {
                return true;
            }
        } else if !node.server_owned {
            if let Some(prop) = node.properties.get(key) {
                if parse_vec3_any(Some(prop)).is_some_and(non_zero_vec3) {
                    return true;
                }
            }
        }
    }
    false
}

fn part_has_active_local_velocity(ctx: &world::WorldRef, id: &str) -> bool {
    let w = ctx.borrow();
    if w.nodes.server_owned(id) == Some(true) {
        w.nodes.local_data_matches(id, |data, _projected| {
            if data.local_revision == 0 {
                return false;
            }
            for key in ["AssemblyLinearVelocity", "AssemblyAngularVelocity"] {
                if let Some(ovr) = data.local_overrides.get(key) {
                    if parse_vec3_any(Some(ovr)).is_some_and(non_zero_vec3) {
                        return true;
                    }
                }
            }
            false
        })
    } else {
        w.nodes.local_data_matches(id, |data, _projected| {
            for key in ["AssemblyLinearVelocity", "AssemblyAngularVelocity"] {
                if let Some(ovr) = data.local_overrides.get(key) {
                    if parse_vec3_any(Some(ovr)).is_some_and(non_zero_vec3) {
                        return true;
                    }
                } else if let Some(prop) = data.properties.get(key) {
                    if parse_vec3_any(Some(prop)).is_some_and(non_zero_vec3) {
                        return true;
                    }
                }
            }
            false
        })
    }
}

fn active_mover_target_part(
    ctx: &world::WorldRef,
    mover_id: &str,
    world_root_id: &str,
) -> Option<String> {
    let (class, server_mover, mover_local_rev) = {
        let w = ctx.borrow();
        if !w.nodes.is_live(mover_id) {
            return None;
        }
        (
            w.nodes.class_name(mover_id)?.to_owned(),
            w.nodes.server_owned(mover_id) == Some(true),
            w.nodes.local_revision(mover_id).unwrap_or(0),
        )
    };
    if server_mover && mover_local_rev == 0 {
        return None;
    }
    let part_id = if class.starts_with("Body") {
        let parent = ctx.borrow().nodes.live_parent(mover_id)?;
        if !world::is_a(ctx, &parent, "BasePart") || world::is_a(ctx, &parent, "Terrain") {
            return None;
        }
        parent
    } else {
        if read_bool(ctx, mover_id, "Enabled") == Some(false) {
            return None;
        }
        let att0 = read_ref(ctx, mover_id, "Attachment0")?;
        resolve_attachment_part(ctx, &att0)?
    };
    if joint_graph::container(ctx, &part_id, false).ok().flatten().as_deref() != Some(world_root_id)
    {
        return None;
    }
    if read_bool(ctx, &part_id, "Anchored").unwrap_or(true) {
        return None;
    }
    let root_set = HashSet::from([part_id.as_str()]);
    build_mover_spec(ctx, mover_id, &class, &root_set)?;
    Some(part_id)
}

fn active_mechanical_constraint_parts(
    ctx: &world::WorldRef,
    cid: &str,
    world_root_id: &str,
) -> Option<[Option<String>; 2]> {
    let (class, server_owned, local_rev) = {
        let w = ctx.borrow();
        if !w.nodes.is_live(cid) {
            return None;
        }
        (
            w.nodes.class_name(cid)?.to_owned(),
            w.nodes.server_owned(cid) == Some(true),
            w.nodes.local_revision(cid).unwrap_or(0),
        )
    };
    if server_owned && local_rev == 0 {
        return None;
    }
    if read_bool(ctx, cid, "Enabled") == Some(false) {
        return None;
    }
    let att0 = read_ref(ctx, cid, "Attachment0")?;
    let att1 = read_ref(ctx, cid, "Attachment1")?;
    let part0 = resolve_attachment_part(ctx, &att0)?;
    let part1 = resolve_attachment_part(ctx, &att1)?;
    if part0 == part1 {
        return None;
    }
    if joint_graph::container(ctx, &part0, false).ok().flatten().as_deref() != Some(world_root_id)
        || joint_graph::container(ctx, &part1, false).ok().flatten().as_deref()
            != Some(world_root_id)
    {
        return None;
    }
    let u0 = !read_bool(ctx, &part0, "Anchored").unwrap_or(true);
    let u1 = !read_bool(ctx, &part1, "Anchored").unwrap_or(true);
    if !u0 && !u1 {
        return None;
    }
    if !mechanical_constraint_wants_wake(ctx, cid, &class, &att0, &att1) {
        return None;
    }
    Some([u0.then_some(part0), u1.then_some(part1)])
}

fn mechanical_constraint_wants_wake(
    ctx: &world::WorldRef,
    id: &str,
    cls: &str,
    att0_id: &str,
    att1_id: &str,
) -> bool {
    let Some((p0, r0)) = read_attachment_world_frame(ctx, att0_id) else {
        return false;
    };
    let Some((p1, r1)) = read_attachment_world_frame(ctx, att1_id) else {
        return false;
    };
    let delta = sub3(p1, p0);
    let dist = len3(delta);
    match cls {
        "SpringConstraint" => {
            let stiffness = read_number(ctx, id, "Stiffness").unwrap_or(0.0).max(0.0);
            let free_len = read_number(ctx, id, "FreeLength").unwrap_or(1.0).max(0.0);
            let max_force = read_number_allow_inf(ctx, id, "MaxForce")
                .unwrap_or(f64::INFINITY)
                .max(0.0);
            let limits = read_bool(ctx, id, "LimitsEnabled").unwrap_or(false);
            let min_len = read_number(ctx, id, "MinLength").unwrap_or(0.0).max(0.0);
            let max_len = read_number(ctx, id, "MaxLength").unwrap_or(5.0).max(min_len);
            (stiffness > 0.0 && max_force > 0.0 && (dist - free_len).abs() > 1.0e-3)
                || (limits && (dist < min_len - 1.0e-3 || dist > max_len + 1.0e-3))
        }
        "RopeConstraint" => {
            let length = read_number(ctx, id, "Length").unwrap_or(5.0).max(0.0);
            dist > length + 1.0e-3
        }
        "RodConstraint" => {
            let length = read_number(ctx, id, "Length").unwrap_or(5.0).max(0.0);
            (dist - length).abs() > 1.0e-3
        }
        "HingeConstraint" => {
            let axis0 = col0(&r0);
            let axis1 = col0(&r1);
            if dist > 1.0e-3 || (1.0 - dot3(axis0, axis1)) > 1.0e-4 {
                return true;
            }
            let act = read_enum_val(ctx, id, "ActuatorType").unwrap_or(0);
            if act == 1 {
                let max_t = read_number_allow_inf(ctx, id, "MotorMaxTorque")
                    .unwrap_or(0.0)
                    .max(0.0);
                let av = read_number(ctx, id, "AngularVelocity").unwrap_or(0.0);
                if max_t > 0.0 && av.abs() > 1.0e-5 {
                    return true;
                }
            } else if act == 2 {
                let max_t = read_number_allow_inf(ctx, id, "ServoMaxTorque")
                    .unwrap_or(0.0)
                    .max(0.0);
                let target_rad = read_number(ctx, id, "TargetAngle")
                    .unwrap_or(0.0)
                    .to_radians();
                let cur_rad = hinge_angle_rad(&r0, &r1);
                if max_t > 0.0 && wrap_pi(target_rad - cur_rad).abs() > 1.0e-3 {
                    return true;
                }
            }
            if read_bool(ctx, id, "LimitsEnabled").unwrap_or(false) {
                let lo = read_number(ctx, id, "LowerAngle")
                    .unwrap_or(-45.0)
                    .to_radians();
                let hi = read_number(ctx, id, "UpperAngle")
                    .unwrap_or(45.0)
                    .to_radians();
                let cur_rad = hinge_angle_rad(&r0, &r1);
                if lo <= hi && (cur_rad < lo - 1.0e-3 || cur_rad > hi + 1.0e-3) {
                    return true;
                }
            }
            false
        }
        "PrismaticConstraint" => {
            let axis0 = normalize3(col0(&r0));
            let s = dot3(delta, axis0);
            let perp = sub3(delta, scale3(axis0, s));
            if len3(perp) > 1.0e-3 {
                return true;
            }
            let act = read_enum_val(ctx, id, "ActuatorType").unwrap_or(0);
            if act == 1 {
                let max_f = read_number_allow_inf(ctx, id, "MotorMaxForce")
                    .unwrap_or(0.0)
                    .max(0.0);
                let vel = read_number(ctx, id, "Velocity").unwrap_or(0.0);
                if max_f > 0.0 && vel.abs() > 1.0e-5 {
                    return true;
                }
            } else if act == 2 {
                let max_f = read_number_allow_inf(ctx, id, "ServoMaxForce")
                    .unwrap_or(0.0)
                    .max(0.0);
                let target = read_number(ctx, id, "TargetPosition").unwrap_or(0.0);
                if max_f > 0.0 && (target - s).abs() > 1.0e-3 {
                    return true;
                }
            }
            if read_bool(ctx, id, "LimitsEnabled").unwrap_or(false) {
                let raw_lo = read_number(ctx, id, "LowerLimit").unwrap_or(0.0);
                let raw_hi = read_number(ctx, id, "UpperLimit").unwrap_or(5.0);
                let (lo, hi) = (raw_lo.min(raw_hi), raw_lo.max(raw_hi));
                if s < lo - 1.0e-3 || s > hi + 1.0e-3 {
                    return true;
                }
            }
            false
        }
        _ => false,
    }
}

fn resolve_attachment_part(ctx: &world::WorldRef, att_id: &str) -> Option<String> {
    let w = ctx.borrow();
    if !w.nodes.is_live(att_id) {
        return None;
    }
    let mut cur = w.nodes.live_parent(att_id);
    drop(w);
    for _ in 0..16 {
        let id = cur?;
        if world::is_a(ctx, &id, "BasePart") && !world::is_a(ctx, &id, "Terrain") {
            return Some(id);
        }
        if world::is_a(ctx, &id, "WorldRoot") {
            return None;
        }
        cur = ctx.borrow().nodes.live_parent(&id);
    }
    None
}

#[derive(Clone, Copy, Debug)]
struct Aabb3 {
    min: [f64; 3],
    max: [f64; 3],
}

impl Aabb3 {
    #[inline]
    fn from_center_extents(center: [f64; 3], ext: [f64; 3]) -> Self {
        Self {
            min: [center[0] - ext[0], center[1] - ext[1], center[2] - ext[2]],
            max: [center[0] + ext[0], center[1] + ext[1], center[2] + ext[2]],
        }
    }

    #[inline]
    fn overlaps(&self, other: &Self, margin: f64) -> bool {
        self.min[0] <= other.max[0] + margin
            && self.max[0] >= other.min[0] - margin
            && self.min[1] <= other.max[1] + margin
            && self.max[1] >= other.min[1] - margin
            && self.min[2] <= other.max[2] + margin
            && self.max[2] >= other.min[2] - margin
    }
}

#[derive(Clone, Copy, Debug)]
struct SurfaceProps {
    density: f64,
    friction: f64,
    elasticity: f64,
    friction_weight: f64,
    elasticity_weight: f64,
    customized: bool,
}

impl Default for SurfaceProps {
    fn default() -> Self {
        Self {
            density: 0.7,
            friction: 0.3,
            elasticity: 0.0,
            friction_weight: 1.0,
            elasticity_weight: 1.0,
            customized: false,
        }
    }
}

#[derive(Clone)]
struct StaticCollider {
    id: Option<String>,
    character_ancestor: Option<String>,
    bounds: Aabb3,
    surface: SurfaceProps,
    can_touch: bool,
}

#[derive(Clone)]
enum ConstraintEndpoint {
    Static {
        world_pos: [f64; 3],
        world_rot: [f64; 9],
    },
    Assembly {
        asm_idx: usize,
        local_pos: [f64; 3],
        local_rot: [f64; 9],
    },
}

#[derive(Clone)]
enum ConstraintKind {
    Spring {
        stiffness: f64,
        damping: f64,
        free_length: f64,
        max_force: f64,
        limits_enabled: bool,
        min_length: f64,
        max_length: f64,
    },
    Rope {
        length: f64,
        restitution: f64,
    },
    Rod {
        length: f64,
    },
    Hinge {
        actuator_type: i64,
        angular_velocity: f64,
        angular_speed: f64,
        motor_max_torque: f64,
        motor_max_accel: f64,
        servo_max_torque: f64,
        target_angle_rad: f64,
        limits_enabled: bool,
        lower_angle_rad: f64,
        upper_angle_rad: f64,
        restitution: f64,
    },
    Prismatic {
        actuator_type: i64,
        velocity: f64,
        speed: f64,
        motor_max_force: f64,
        motor_max_accel: f64,
        servo_max_force: f64,
        target_position: f64,
        limits_enabled: bool,
        lower_limit: f64,
        upper_limit: f64,
        restitution: f64,
    },
}

#[derive(Clone)]
struct MechanicalConstraintSpec {
    id: String,
    class: String,
    att0_id: String,
    att1_id: String,
    ep0: ConstraintEndpoint,
    ep1: ConstraintEndpoint,
    kind: ConstraintKind,
}

#[derive(Clone)]
struct TouchCandidate {
    id: String,
    assembly_idx: Option<usize>,
    bounds: Aabb3,
}

#[derive(Clone)]
enum MoverSpec {
    BodyVelocity {
        velocity: [f64; 3],
        max_force: [f64; 3],
    },
    BodyPosition {
        position: [f64; 3],
        max_force: [f64; 3],
        p: f64,
        d: f64,
    },
    BodyGyro {
        target_rot: [f64; 9],
        max_torque: [f64; 3],
        p: f64,
    },
    BodyForce {
        force: [f64; 3],
        object_space: bool,
    },
    BodyAngularVelocity {
        ang_vel: [f64; 3],
        max_torque: [f64; 3],
    },
    LinearVelocity {
        mode: i64,
        vec_vel: [f64; 3],
        line_dir: [f64; 3],
        line_vel: f64,
        relative_to: i64,
        att0_local_rot: [f64; 9],
        att1_world_rot: Option<[f64; 9]>,
        force_limits_enabled: bool,
        max_force: [f64; 3],
    },
    VectorForce {
        force: [f64; 3],
        relative_to: i64,
        att0_local_rot: [f64; 9],
        att1_world_rot: Option<[f64; 9]>,
    },
    AlignPosition {
        mode: i64,
        target_pos: [f64; 3],
        att1_id: Option<String>,
        att0_local_pos: [f64; 3],
        responsiveness: f64,
        max_velocity: f64,
        max_force: f64,
        rigidity: bool,
    },
    AlignOrientation {
        mode: i64,
        target_rot: [f64; 9],
        att1_id: Option<String>,
        att0_local_rot: [f64; 9],
        responsiveness: f64,
        max_ang_vel: f64,
        rigidity: bool,
    },
    AngularVelocity {
        ang_vel: [f64; 3],
        relative_to: i64,
        att0_local_rot: [f64; 9],
        max_torque: f64,
    },
    Torque {
        torque: [f64; 3],
        relative_to: i64,
        att0_local_rot: [f64; 9],
    },
}

struct MemberInit {
    id: String,
    rel_pos: [f64; 3],
    rel_rot: [f64; 9],
    half_size: [f64; 3],
    can_touch: bool,
}

struct SimulatedAssembly {
    root_id: String,
    character_id: Option<String>,
    humanoid_id: Option<String>,
    pos: [f64; 3],
    rot: [f64; 9],
    lin_vel: [f64; 3],
    ang_vel: [f64; 3],
    half_size: [f64; 3],
    foot_clearance: f64,
    mass: f64,
    surface: SurfaceProps,
    can_collide: bool,
    can_touch: bool,
    grounded: bool,
    was_grounded: bool,
    humanoid_flying: bool,
    humanoid_physics_state: bool,
    humanoid_walk_vel: Option<[f64; 2]>,
    movers: Vec<MoverSpec>,
    members: Vec<MemberInit>,
}

#[allow(clippy::too_many_arguments)]
fn run_simulation(
    lua: &Lua,
    ctx: &world::WorldRef,
    state_rc: &Rc<RefCell<LocalPhysicsState>>,
    world_root_id: &str,
    dt: f64,
    max_substeps: usize,
    explicit_call: bool,
    filter_parts: Option<&HashSet<String>>,
) -> mlua::Result<()> {
    let gravity = read_gravity(ctx, world_root_id);
    let full_gravity = explicit_call || state_rc.borrow().full_gravity_enabled;
    let excluded = if explicit_call {
        None
    } else {
        live_detached_character_root(ctx, &state_rc.borrow())
    };
    let excluded_root = excluded.as_ref().and_then(|e| e.root_id.as_deref());
    let excluded_hum = excluded.as_ref().and_then(|e| e.humanoid_id.as_deref());

    // Build rigid connectivity graph (cached by `joint_graph` when topology hasn't changed).
    let graph = joint_graph::Graph::build(ctx, joint_graph::Scope::Rigid)?;

    // Gather descendants of `world_root_id` efficiently.
    let root_descendants = collect_world_root_descendants(ctx, world_root_id);
    let root_set: HashSet<&str> = root_descendants.iter().map(String::as_str).collect();

    // Map Humanoids under `world_root_id` by their resolved character root part.
    let mut humanoid_by_root: HashMap<String, (String, String)> = HashMap::new();
    for id in &root_descendants {
        if ctx.borrow().nodes.class_name(id) != Some("Humanoid") {
            continue;
        }
        if excluded_hum == Some(id.as_str()) {
            continue;
        }
        let Some(char_id) = ctx.borrow().nodes.live_parent(id) else {
            continue;
        };
        if !world::is_a(ctx, &char_id, "Model") {
            continue;
        }
        let active = full_gravity
            || state_rc.borrow().active_humanoids.contains_key(id)
            || humanoid_has_local_intent(ctx, id);
        if !active {
            continue;
        }
        let children = world::children(ctx, &char_id);
        if let Some(hrp) = resolve_character_root(ctx, &char_id, Some(id), &children) {
            if filter_parts.is_none_or(|f| f.contains(&hrp)) {
                humanoid_by_root.insert(hrp, (id.clone(), char_id));
            }
        }
    }

    // Index active movers, mechanical constraints, and NoCollisionConstraints.
    let mut movers_by_part: HashMap<String, Vec<MoverSpec>> = HashMap::new();
    let mut constraint_node_ids = Vec::<(String, String)>::new();
    let mut no_collide: HashMap<String, HashSet<String>> = HashMap::new();
    let mut mech_woken_parts = HashSet::<String>::new();

    for id in &root_descendants {
        let Some(cls) = ctx.borrow().nodes.class_name(id).map(str::to_owned) else {
            continue;
        };
        if MOVER_CLASSES.contains(&cls.as_str()) {
            let (server_owned, local_rev) = {
                let w = ctx.borrow();
                (
                    w.nodes.server_owned(id) == Some(true),
                    w.nodes.local_revision(id).unwrap_or(0),
                )
            };
            if !(server_owned && local_rev == 0) {
                if let Some((target_part, spec)) = build_mover_spec(ctx, id, &cls, &root_set) {
                    movers_by_part.entry(target_part).or_default().push(spec);
                }
            }
        } else if cls == "NoCollisionConstraint" {
            if read_bool(ctx, id, "Enabled") != Some(false) {
                if let (Some(p0), Some(p1)) = (read_ref(ctx, id, "Part0"), read_ref(ctx, id, "Part1"))
                {
                    if p0 != p1 {
                        no_collide.entry(p0.clone()).or_default().insert(p1.clone());
                        no_collide.entry(p1).or_default().insert(p0);
                    }
                }
            }
        } else if MECHANICAL_CONSTRAINT_CLASSES.contains(&cls.as_str()) {
            let (server_owned, local_rev) = {
                let w = ctx.borrow();
                (
                    w.nodes.server_owned(id) == Some(true),
                    w.nodes.local_revision(id).unwrap_or(0),
                )
            };
            if !(server_owned && local_rev == 0) && read_bool(ctx, id, "Enabled") != Some(false) {
                if let Some(parts) = active_mechanical_constraint_parts(ctx, id, world_root_id) {
                    for p in parts.into_iter().flatten() {
                        mech_woken_parts.insert(p);
                    }
                }
                constraint_node_ids.push((id.clone(), cls));
            }
        }
    }

    // Collect static colliders, touchable static parts, and candidate unanchored parts.
    let mut colliders = Vec::<StaticCollider>::new();
    let mut touch_candidates = Vec::<TouchCandidate>::new();
    let mut unanchored_candidates = Vec::<String>::new();

    for id in &root_descendants {
        let Some(cls) = ctx.borrow().nodes.class_name(id).map(str::to_owned) else {
            continue;
        };
        if cls == "Terrain" {
            if colliders.len() < MAX_COLLIDERS && read_bool(ctx, id, "CanCollide") != Some(false) {
                if let Some(bounds) = read_terrain_bounds(ctx, id) {
                    colliders.push(StaticCollider {
                        id: None,
                        character_ancestor: None,
                        bounds,
                        surface: SurfaceProps::default(),
                        can_touch: false,
                    });
                }
            }
            continue;
        }
        if !world::is_a(ctx, id, "BasePart") {
            continue;
        }
        let Some(anchored) = read_bool(ctx, id, "Anchored") else {
            continue;
        };
        if anchored {
            let Some((pos, rot)) = read_part_frame(ctx, id) else {
                continue;
            };
            let Some(size) = read_part_size(ctx, id) else {
                continue;
            };
            let half = [size[0] * 0.5, size[1] * 0.5, size[2] * 0.5];
            let bounds = Aabb3::from_center_extents(pos, world_extents(&rot, half));
            let can_touch = read_bool(ctx, id, "CanTouch") != Some(false);
            if colliders.len() < MAX_COLLIDERS && read_bool(ctx, id, "CanCollide") == Some(true) {
                colliders.push(StaticCollider {
                    id: Some(id.clone()),
                    character_ancestor: model_ancestor(ctx, id, world_root_id),
                    bounds,
                    surface: read_surface_props(ctx, id),
                    can_touch,
                });
            }
            if can_touch {
                touch_candidates.push(TouchCandidate {
                    id: id.clone(),
                    assembly_idx: None,
                    bounds,
                });
            }
        } else {
            if excluded_root == Some(id.as_str()) {
                continue;
            }
            if let Some(filter) = filter_parts {
                if !filter.contains(id) {
                    continue;
                }
            }
            let wants_step = full_gravity
                || state_rc.borrow().active_roots.contains(id)
                || movers_by_part.contains_key(id)
                || mech_woken_parts.contains(id)
                || humanoid_by_root.contains_key(id)
                || part_has_active_local_velocity(ctx, id);
            if wants_step {
                unanchored_candidates.push(id.clone());
            } else if !state_rc.borrow().active_touches.is_empty()
                && read_bool(ctx, id, "CanTouch") != Some(false)
            {
                if let (Some((pos, rot)), Some(size)) =
                    (read_part_frame(ctx, id), read_part_size(ctx, id))
                {
                    let half = [size[0] * 0.5, size[1] * 0.5, size[2] * 0.5];
                    touch_candidates.push(TouchCandidate {
                        id: id.clone(),
                        assembly_idx: None,
                        bounds: Aabb3::from_center_extents(pos, world_extents(&rot, half)),
                    });
                }
            }
        }
    }

    // Group unanchored candidates into rigid welded assemblies.
    let mut visited_members = HashSet::<String>::new();
    let mut assemblies = Vec::<SimulatedAssembly>::new();

    for cand_id in &unanchored_candidates {
        if visited_members.contains(cand_id) || assemblies.len() >= MAX_SIMULATED_ASSEMBLIES {
            continue;
        }
        let mut comp = vec![cand_id.clone()];
        if let Ok(connected) = graph.connected(cand_id, true) {
            for m in connected {
                if root_set.contains(m.as_str()) {
                    comp.push(m);
                }
            }
        }
        for m in &comp {
            visited_members.insert(m.clone());
        }
        // If any rigid member is Anchored or is the excluded live character root, skip component.
        if comp.iter().any(|m| {
            excluded_root == Some(m.as_str()) || read_bool(ctx, m, "Anchored").unwrap_or(true)
        }) {
            continue;
        }
        if let Some(filter) = filter_parts {
            if !comp.iter().any(|m| filter.contains(m)) {
                continue;
            }
        }

        // Choose canonical assembly root: Humanoid root first, else highest RootPriority / volume.
        let hum_info = comp
            .iter()
            .find_map(|m| humanoid_by_root.get(m).map(|(h, c)| (m.clone(), h.clone(), c.clone())));
        let root_part = if let Some((ref hrp, _, _)) = hum_info {
            hrp.clone()
        } else {
            choose_assembly_root(ctx, &comp)
        };

        let Some((root_pos, root_rot)) = read_part_frame(ctx, &root_part) else {
            continue;
        };
        let Some(root_size) = read_part_size(ctx, &root_part) else {
            continue;
        };
        let root_half = [
            (root_size[0] * 0.5).max(0.05),
            (root_size[1] * 0.5).max(0.05),
            (root_size[2] * 0.5).max(0.05),
        ];

        let lin_vel = read_vec3_prop(ctx, &root_part, "AssemblyLinearVelocity").unwrap_or([0.0; 3]);
        let ang_vel =
            read_vec3_prop(ctx, &root_part, "AssemblyAngularVelocity").unwrap_or([0.0; 3]);

        let inv_root = invert_frame(root_pos, root_rot);
        let mut total_mass = 0.0;
        let mut combined_movers = Vec::new();
        let mut members = Vec::with_capacity(comp.len());
        let mut any_can_collide = false;

        for m in &comp {
            if let Some(ms) = movers_by_part.remove(m) {
                combined_movers.extend(ms);
            }
            if read_bool(ctx, m, "CanCollide") != Some(false) {
                any_can_collide = true;
            }
            let m_size = read_part_size(ctx, m).unwrap_or([2.0, 1.0, 2.0]);
            if m == &root_part || read_bool(ctx, m, "Massless") != Some(true) {
                total_mass += estimate_part_mass(ctx, m, m_size);
            }
            if let Some((mp, mr)) = read_part_frame(ctx, m) {
                let (rel_pos, rel_rot) = compose_frame(inv_root.0, inv_root.1, mp, mr);
                members.push(MemberInit {
                    id: m.clone(),
                    rel_pos,
                    rel_rot,
                    half_size: [m_size[0] * 0.5, m_size[1] * 0.5, m_size[2] * 0.5],
                    can_touch: read_bool(ctx, m, "CanTouch") != Some(false),
                });
            }
        }
        let mass = total_mass.max(0.1);

        let mut foot_clearance = 0.0;
        let mut character_id = None;
        let mut humanoid_id = None;
        let mut humanoid_flying = false;
        let mut humanoid_physics_state = false;
        let mut humanoid_walk_vel = None;
        let mut was_grounded;
        let mut adj_lin_vel = lin_vel;

        if let Some((_, hid, cid)) = hum_info {
            any_can_collide = true;
            foot_clearance = compute_humanoid_foot_clearance(ctx, &hid, &cid);
            let pending_state = state_rc
                .borrow_mut()
                .active_humanoids
                .entry(hid.clone())
                .or_default()
                .pending_state
                .take();
            if let Some(next_st) = pending_state {
                state_rc.borrow_mut().local_owned_humanoids.insert(hid.clone());
                emit_humanoid_state_change(lua, ctx, &hid, next_st)?;
            }
            let cur_state = read_humanoid_state(ctx, &hid);
            humanoid_flying = cur_state == 6;
            humanoid_physics_state = cur_state == 16;
            let initially_grounded = check_standing_on_ground(
                root_pos,
                world_extents(&root_rot, root_half),
                foot_clearance,
                Some(&cid),
                &colliders,
            );
            let move_finished: Option<bool>;
            {
                let mut st = state_rc.borrow_mut();
                st.local_owned_humanoids.insert(hid.clone());
                let ctrl = st.active_humanoids.entry(hid.clone()).or_default();
                if !ctrl.initialized {
                    ctrl.initialized = true;
                    ctrl.grounded = initially_grounded;
                }
                was_grounded = ctrl.grounded;
                let (walk_vel, jump_v, finished) = prepare_humanoid_controls(
                    ctx,
                    &hid,
                    ctrl,
                    root_pos,
                    gravity,
                    dt,
                    initially_grounded || ctrl.grounded,
                    humanoid_physics_state,
                );
                humanoid_walk_vel = walk_vel;
                if let Some(jv) = jump_v {
                    adj_lin_vel[1] = jv;
                    ctrl.grounded = false;
                    was_grounded = false;
                }
                move_finished = finished;
            }
            if read_bool(ctx, &hid, "Jump") == Some(true) {
                let _ = world::set_engine_property(ctx, &hid, "Jump", json!(false), None);
            }
            if let Some(reached) = move_finished {
                let _ = world::set_engine_property(
                    ctx,
                    &hid,
                    "MoveDirection",
                    json!({"$vector3": [0.0, 0.0, 0.0]}),
                    None,
                );
                let _ = world::set_engine_property(
                    ctx,
                    &hid,
                    "__HumanoidMoveInput",
                    json!([0.0, 0.0, 0.0]),
                    None,
                );
                signals::fire(
                    lua,
                    ctx,
                    &hid,
                    "MoveToFinished",
                    MultiValue::from_vec(vec![Value::Boolean(reached)]),
                )?;
                if adj_lin_vel[1] > 0.0 {
                    emit_humanoid_state_change(lua, ctx, &hid, 3)?;
                }
            } else if adj_lin_vel[1] > lin_vel[1] && adj_lin_vel[1] > 0.0 {
                emit_humanoid_state_change(lua, ctx, &hid, 3)?;
            }
            character_id = Some(cid);
            humanoid_id = Some(hid);
        } else {
            was_grounded = check_standing_on_ground(
                root_pos,
                world_extents(&root_rot, root_half),
                0.0,
                None,
                &colliders,
            );
        }

        let root_surface = read_surface_props(ctx, &root_part);
        let root_can_touch = members.iter().any(|m| m.can_touch);

        assemblies.push(SimulatedAssembly {
            root_id: root_part,
            character_id,
            humanoid_id,
            pos: root_pos,
            rot: root_rot,
            lin_vel: adj_lin_vel,
            ang_vel,
            half_size: root_half,
            foot_clearance,
            mass,
            surface: root_surface,
            can_collide: any_can_collide,
            can_touch: root_can_touch,
            grounded: was_grounded,
            was_grounded,
            humanoid_flying,
            humanoid_physics_state,
            humanoid_walk_vel,
            movers: combined_movers,
            members,
        });
    }

    if assemblies.is_empty() && state_rc.borrow().active_touches.is_empty() {
        return Ok(());
    }

    // Build mechanical constraint specs bound to simulated assemblies / static endpoints.
    let mut member_lookup: HashMap<String, (usize, [f64; 3], [f64; 9])> = HashMap::new();
    for (asm_idx, asm) in assemblies.iter().enumerate() {
        for m in &asm.members {
            member_lookup.insert(m.id.clone(), (asm_idx, m.rel_pos, m.rel_rot));
        }
    }
    let mut mech_constraints = Vec::<MechanicalConstraintSpec>::new();
    for (cid, cls) in &constraint_node_ids {
        if let Some(spec) =
            build_mechanical_constraint_spec(ctx, cid, cls, &root_set, &member_lookup)
        {
            mech_constraints.push(spec);
        }
    }

    // Sub-step kinematics, forces, constraints, and static + dynamic collisions.
    let substeps = ((dt / MAX_SUBSTEP_DT).ceil() as usize).clamp(1, max_substeps);
    let h = dt / (substeps as f64);
    let mut substep_contacts = BTreeSet::<(String, String)>::new();

    for _ in 0..substeps {
        for mc in &mech_constraints {
            apply_constraint_actuators(mc, &mut assemblies, h);
        }
        for asm in &mut assemblies {
            step_assembly_substep(
                ctx,
                asm,
                &colliders,
                &no_collide,
                gravity,
                h,
                &mut substep_contacts,
            );
        }
        if assemblies.len() > 1 {
            solve_dynamic_collisions(&mut assemblies, &no_collide, &mut substep_contacts);
        }
        for mc in &mech_constraints {
            project_mechanical_constraint(mc, &mut assemblies);
        }
    }

    let destroy_height = read_fallen_parts_destroy_height(ctx, world_root_id);
    let mut fallen_to_destroy = Vec::<String>::new();

    // Commit updated poses and velocities to the world (and sync live Actor VMs if any).
    let mut actor_sync_rows = Vec::<(String, [(&'static str, Json); 4], Json, Json)>::new();
    let has_actors = actors::has_live_vms(lua);

    for (asm_idx, asm) in assemblies.iter().enumerate() {
        let lin_json = json!({"$vector3": asm.lin_vel});
        let ang_json = json!({"$vector3": asm.ang_vel});
        for member in &asm.members {
            let (m_pos, m_rot) = compose_frame(asm.pos, asm.rot, member.rel_pos, member.rel_rot);
            if destroy_height.is_some_and(|dh| m_pos[1] <= dh)
                && ctx.borrow().nodes.server_owned(&member.id) != Some(true)
            {
                fallen_to_destroy.push(member.id.clone());
                continue;
            }
            let fields = encode_part_pose(m_pos, m_rot);
            for (k, v) in &fields {
                world::set_engine_property(ctx, &member.id, k, v.clone(), None)?;
            }
            world::set_engine_property(
                ctx,
                &member.id,
                "AssemblyLinearVelocity",
                lin_json.clone(),
                None,
            )?;
            world::set_engine_property(
                ctx,
                &member.id,
                "AssemblyAngularVelocity",
                ang_json.clone(),
                None,
            )?;
            if has_actors {
                actor_sync_rows.push((
                    member.id.clone(),
                    fields,
                    lin_json.clone(),
                    ang_json.clone(),
                ));
            }
            if member.can_touch {
                touch_candidates.push(TouchCandidate {
                    id: member.id.clone(),
                    assembly_idx: Some(asm_idx),
                    bounds: Aabb3::from_center_extents(
                        m_pos,
                        world_extents(&m_rot, member.half_size),
                    ),
                });
            }
        }
    }

    for mc in &mech_constraints {
        update_constraint_telemetry(ctx, mc, &assemblies);
    }

    for fallen_id in &fallen_to_destroy {
        if ctx.borrow().nodes.is_live(fallen_id) {
            world::destroy_instance(lua, ctx, fallen_id)?;
        }
        let mut st = state_rc.borrow_mut();
        st.active_roots.remove(fallen_id);
        st.active_touches
            .retain(|(a, b)| a != fallen_id && b != fallen_id);
    }
    if !fallen_to_destroy.is_empty() {
        substep_contacts
            .retain(|(a, b)| !fallen_to_destroy.contains(a) && !fallen_to_destroy.contains(b));
    }

    world::refresh_derived_properties(lua)?;
    if has_actors && !actor_sync_rows.is_empty() {
        actors::for_each_actor(lua, |_, actor_lua, actor_world, _| {
            for (id, fields, lin, ang) in &actor_sync_rows {
                if !actor_world.borrow().nodes.is_live(id) {
                    continue;
                }
                for (k, v) in fields {
                    world::set_engine_property(actor_world, id, k, v.clone(), None)?;
                }
                world::set_engine_property(
                    actor_world,
                    id,
                    "AssemblyLinearVelocity",
                    lin.clone(),
                    None,
                )?;
                world::set_engine_property(
                    actor_world,
                    id,
                    "AssemblyAngularVelocity",
                    ang.clone(),
                    None,
                )?;
            }
            world::refresh_derived_properties(actor_lua)
        })?;
    }

    let mut constraint_awake_asm = HashSet::<usize>::new();
    for mc in &mech_constraints {
        if ctx.borrow().nodes.is_live(&mc.id)
            && mechanical_constraint_wants_wake(ctx, &mc.id, &mc.class, &mc.att0_id, &mc.att1_id)
        {
            if let ConstraintEndpoint::Assembly { asm_idx, .. } = mc.ep0 {
                constraint_awake_asm.insert(asm_idx);
            }
            if let ConstraintEndpoint::Assembly { asm_idx, .. } = mc.ep1 {
                constraint_awake_asm.insert(asm_idx);
            }
        }
    }

    // Update Humanoid states, MoveTo arrival post-step, Running speed, and active sleep sets.
    for (asm_idx, asm) in assemblies.iter().enumerate() {
        if !ctx.borrow().nodes.is_live(&asm.root_id) {
            let mut st = state_rc.borrow_mut();
            for m in &asm.members {
                st.active_roots.remove(&m.id);
            }
            if let Some(ref hid) = asm.humanoid_id {
                st.active_humanoids.remove(hid);
            }
            continue;
        }
        let speed_sq = asm.lin_vel[0] * asm.lin_vel[0]
            + asm.lin_vel[1] * asm.lin_vel[1]
            + asm.lin_vel[2] * asm.lin_vel[2];
        let ang_sq = asm.ang_vel[0] * asm.ang_vel[0]
            + asm.ang_vel[1] * asm.ang_vel[1]
            + asm.ang_vel[2] * asm.ang_vel[2];
        let awake = !asm.movers.is_empty()
            || constraint_awake_asm.contains(&asm_idx)
            || !asm.grounded
            || speed_sq > 1.0e-4
            || ang_sq > 1.0e-4;

        if let Some(ref hid) = asm.humanoid_id {
            finalize_humanoid_step(lua, ctx, state_rc, asm, hid)?;
        } else {
            let mut st = state_rc.borrow_mut();
            for m in &asm.members {
                st.active_roots.remove(&m.id);
            }
            if awake {
                st.active_roots.insert(asm.root_id.clone());
            }
        }
    }

    // Evaluate `.Touched` and `.TouchEnded` signals for active assemblies & tracked overlaps.
    process_touch_events(
        lua,
        ctx,
        state_rc,
        &touch_candidates,
        &substep_contacts,
        &root_set,
    )?;

    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn step_assembly_substep(
    ctx: &world::WorldRef,
    asm: &mut SimulatedAssembly,
    colliders: &[StaticCollider],
    no_collide: &HashMap<String, HashSet<String>>,
    gravity: f64,
    h: f64,
    substep_contacts: &mut BTreeSet<(String, String)>,
) {
    let mut suppress_gravity_y = asm.humanoid_flying;
    let mut has_horiz_mover = false;
    let mut orientation_locked = false;

    // 1. Apply Humanoid horizontal controller if present and not overridden by Physics state.
    if let Some([wx, wz]) = asm.humanoid_walk_vel {
        if asm.movers.is_empty() {
            asm.lin_vel[0] = wx;
            asm.lin_vel[2] = wz;
            has_horiz_mover = wx != 0.0 || wz != 0.0;
        }
    }

    // 2. Apply Legacy BodyMovers & Modern Constraints.
    for mover in &asm.movers {
        match mover {
            MoverSpec::BodyVelocity {
                velocity,
                max_force,
            } => {
                for axis in 0..3 {
                    let mf = max_force[axis];
                    if mf <= 0.0 {
                        continue;
                    }
                    if axis != 1 {
                        has_horiz_mover = true;
                    } else if mf >= asm.mass * gravity {
                        suppress_gravity_y = true;
                    }
                    let max_dv = (mf / asm.mass) * h;
                    let diff = velocity[axis] - asm.lin_vel[axis];
                    if max_dv >= diff.abs() || mf >= 1.0e7 {
                        asm.lin_vel[axis] = velocity[axis];
                    } else {
                        asm.lin_vel[axis] += diff.signum() * max_dv;
                    }
                }
            }
            MoverSpec::BodyPosition {
                position,
                max_force,
                p,
                d,
            } => {
                let kp = (p * 0.025).clamp(1.0, 400.0);
                let kd = (d * 0.02).clamp(2.0, 80.0);
                for axis in 0..3 {
                    let mf = max_force[axis];
                    if mf <= 0.0 {
                        continue;
                    }
                    if axis != 1 {
                        has_horiz_mover = true;
                    } else if mf >= asm.mass * gravity {
                        suppress_gravity_y = true;
                    }
                    let err_pos = position[axis] - asm.pos[axis];
                    let max_a = (mf / asm.mass).min(1.0e5);
                    let accel = (kp * err_pos - kd * asm.lin_vel[axis]).clamp(-max_a, max_a);
                    asm.lin_vel[axis] += accel * h;
                }
            }
            MoverSpec::BodyGyro {
                target_rot,
                max_torque,
                p,
            } => {
                if max_torque.iter().any(|t| *t > 0.0) {
                    orientation_locked = true;
                    let rate = (p * 0.005).clamp(2.0, 60.0);
                    let alpha = 1.0 - (-rate * h).exp();
                    asm.rot = slerp_orthonormal(asm.rot, *target_rot, alpha, None);
                    asm.ang_vel = [0.0; 3];
                }
            }
            MoverSpec::BodyForce {
                force,
                object_space,
            } => {
                let world_f = if *object_space {
                    mul_mat_vec(&asm.rot, *force)
                } else {
                    *force
                };
                if world_f[0] != 0.0 || world_f[2] != 0.0 {
                    has_horiz_mover = true;
                }
                for axis in 0..3 {
                    asm.lin_vel[axis] += (world_f[axis] / asm.mass) * h;
                }
            }
            MoverSpec::BodyAngularVelocity {
                ang_vel,
                max_torque,
            } => {
                for axis in 0..3 {
                    if max_torque[axis] > 0.0 {
                        asm.ang_vel[axis] = ang_vel[axis];
                    }
                }
            }
            MoverSpec::LinearVelocity {
                mode,
                vec_vel,
                line_dir,
                line_vel,
                relative_to,
                att0_local_rot,
                att1_world_rot,
                force_limits_enabled,
                max_force,
            } => {
                let frame_rot = resolve_actuator_basis(
                    *relative_to,
                    &asm.rot,
                    att0_local_rot,
                    att1_world_rot.as_ref(),
                );
                if *mode == 0 {
                    let dir = normalize3(mul_mat_vec(&frame_rot, *line_dir));
                    if dir != [0.0; 3] {
                        let cur_proj = dot3(asm.lin_vel, dir);
                        let delta_v = *line_vel - cur_proj;
                        let max_dv = if *force_limits_enabled {
                            (max_force[0].max(0.0) / asm.mass) * h
                        } else {
                            f64::INFINITY
                        };
                        let applied = if max_dv >= delta_v.abs() {
                            delta_v
                        } else {
                            delta_v.signum() * max_dv
                        };
                        for axis in 0..3 {
                            asm.lin_vel[axis] += dir[axis] * applied;
                        }
                        if dir[0].abs() > 1e-4 || dir[2].abs() > 1e-4 {
                            has_horiz_mover = true;
                        }
                        if dir[1].abs() > 0.5
                            && (!*force_limits_enabled || max_force[0] >= asm.mass * gravity)
                        {
                            suppress_gravity_y = true;
                        }
                    }
                } else {
                    let target = mul_mat_vec(&frame_rot, *vec_vel);
                    for axis in 0..3 {
                        let mf = if *force_limits_enabled {
                            max_force[axis]
                        } else {
                            f64::INFINITY
                        };
                        if mf <= 0.0 {
                            continue;
                        }
                        if axis != 1 {
                            has_horiz_mover = true;
                        } else if !*force_limits_enabled || mf >= asm.mass * gravity {
                            suppress_gravity_y = true;
                        }
                        let diff = target[axis] - asm.lin_vel[axis];
                        let max_dv = (mf / asm.mass) * h;
                        if max_dv >= diff.abs() || mf >= 1.0e7 {
                            asm.lin_vel[axis] = target[axis];
                        } else {
                            asm.lin_vel[axis] += diff.signum() * max_dv;
                        }
                    }
                }
            }
            MoverSpec::VectorForce {
                force,
                relative_to,
                att0_local_rot,
                att1_world_rot,
            } => {
                let frame_rot = resolve_actuator_basis(
                    *relative_to,
                    &asm.rot,
                    att0_local_rot,
                    att1_world_rot.as_ref(),
                );
                let world_f = mul_mat_vec(&frame_rot, *force);
                if world_f[0] != 0.0 || world_f[2] != 0.0 {
                    has_horiz_mover = true;
                }
                for axis in 0..3 {
                    asm.lin_vel[axis] += (world_f[axis] / asm.mass) * h;
                }
            }
            MoverSpec::AlignPosition {
                mode,
                target_pos,
                att1_id,
                att0_local_pos,
                responsiveness,
                max_velocity,
                max_force,
                rigidity,
            } => {
                let goal = if *mode != 0 {
                    att1_id
                        .as_deref()
                        .and_then(|aid| read_attachment_world_frame(ctx, aid).map(|(p, _)| p))
                        .unwrap_or(*target_pos)
                } else {
                    *target_pos
                };
                let att0_offset = mul_mat_vec(&asm.rot, *att0_local_pos);
                let desired_root = [
                    goal[0] - att0_offset[0],
                    goal[1] - att0_offset[1],
                    goal[2] - att0_offset[2],
                ];
                has_horiz_mover = true;
                if *rigidity || *max_force >= asm.mass * gravity {
                    suppress_gravity_y = true;
                }
                if *rigidity {
                    for axis in 0..3 {
                        asm.lin_vel[axis] = (desired_root[axis] - asm.pos[axis]) / h;
                    }
                } else {
                    let rate = responsiveness.clamp(1.0, 200.0) * 0.8;
                    let mut desired_v = [
                        (desired_root[0] - asm.pos[0]) * rate,
                        (desired_root[1] - asm.pos[1]) * rate,
                        (desired_root[2] - asm.pos[2]) * rate,
                    ];
                    let speed = (desired_v[0] * desired_v[0]
                        + desired_v[1] * desired_v[1]
                        + desired_v[2] * desired_v[2])
                        .sqrt();
                    if max_velocity.is_finite() && speed > *max_velocity && speed > 0.0 {
                        let s = *max_velocity / speed;
                        desired_v = [desired_v[0] * s, desired_v[1] * s, desired_v[2] * s];
                    }
                    let max_dv = if max_force.is_finite() {
                        (*max_force / asm.mass) * h
                    } else {
                        f64::INFINITY
                    };
                    for axis in 0..3 {
                        let diff = desired_v[axis] - asm.lin_vel[axis];
                        if max_dv >= diff.abs() {
                            asm.lin_vel[axis] = desired_v[axis];
                        } else {
                            asm.lin_vel[axis] += diff.signum() * max_dv;
                        }
                    }
                }
            }
            MoverSpec::AlignOrientation {
                mode,
                target_rot,
                att1_id,
                att0_local_rot,
                responsiveness,
                max_ang_vel,
                rigidity,
            } => {
                let goal_att_rot = if *mode != 0 {
                    att1_id
                        .as_deref()
                        .and_then(|aid| read_attachment_world_frame(ctx, aid).map(|(_, r)| r))
                        .unwrap_or(*target_rot)
                } else {
                    *target_rot
                };
                let desired_root_rot = mul_mat(&goal_att_rot, &transpose_mat(att0_local_rot));
                orientation_locked = true;
                let alpha = if *rigidity {
                    1.0
                } else {
                    1.0 - (-responsiveness.clamp(1.0, 200.0) * 0.5 * h).exp()
                };
                let max_step_angle = if max_ang_vel.is_finite() {
                    Some((*max_ang_vel).max(0.0) * h)
                } else {
                    None
                };
                asm.rot = slerp_orthonormal(asm.rot, desired_root_rot, alpha, max_step_angle);
                asm.ang_vel = [0.0; 3];
            }
            MoverSpec::AngularVelocity {
                ang_vel,
                relative_to,
                att0_local_rot,
                max_torque,
            } => {
                if *max_torque > 0.0 {
                    let basis =
                        resolve_actuator_basis(*relative_to, &asm.rot, att0_local_rot, None);
                    asm.ang_vel = mul_mat_vec(&basis, *ang_vel);
                }
            }
            MoverSpec::Torque {
                torque,
                relative_to,
                att0_local_rot,
            } => {
                let basis = resolve_actuator_basis(*relative_to, &asm.rot, att0_local_rot, None);
                let world_t = mul_mat_vec(&basis, *torque);
                let inertia = (asm.mass
                    * (asm.half_size[0] * asm.half_size[0]
                        + asm.half_size[1] * asm.half_size[1]
                        + asm.half_size[2] * asm.half_size[2])
                    / 3.0)
                    .max(0.1);
                for axis in 0..3 {
                    asm.ang_vel[axis] += (world_t[axis] / inertia) * h;
                }
            }
        }
    }

    // 3. Apply Gravity unless suppressed (Flying or high-authority vertical mover).
    if !suppress_gravity_y {
        asm.lin_vel[1] -= gravity * h;
    }

    // Clamp velocities to finite physical bounds.
    for v in &mut asm.lin_vel {
        if !v.is_finite() {
            *v = 0.0;
        } else {
            *v = v.clamp(-MAX_LINEAR_SPEED, MAX_LINEAR_SPEED);
        }
    }
    for w in &mut asm.ang_vel {
        if !w.is_finite() {
            *w = 0.0;
        } else {
            *w = w.clamp(-MAX_ANGULAR_SPEED, MAX_ANGULAR_SPEED);
        }
    }

    // 4. Integrate Angular Velocity when not orientation-locked.
    if !orientation_locked {
        let w_mag = (asm.ang_vel[0] * asm.ang_vel[0]
            + asm.ang_vel[1] * asm.ang_vel[1]
            + asm.ang_vel[2] * asm.ang_vel[2])
            .sqrt();
        if w_mag > 1.0e-8 {
            let axis = [
                asm.ang_vel[0] / w_mag,
                asm.ang_vel[1] / w_mag,
                asm.ang_vel[2] / w_mag,
            ];
            let step_rot = axis_angle_matrix(axis, w_mag * h);
            asm.rot = orthonormalize(mul_mat(&step_rot, &asm.rot));
        }
    }

    // 5. Integrate Linear Position with Swept/Resolved Static AABB Collisions (Restitution + Friction).
    let ext = world_extents(&asm.rot, asm.half_size);
    let down_ext = ext[1] + asm.foot_clearance;
    let up_ext = ext[1];

    if !asm.can_collide || colliders.is_empty() {
        asm.pos[0] += asm.lin_vel[0] * h;
        asm.pos[1] += asm.lin_vel[1] * h;
        asm.pos[2] += asm.lin_vel[2] * h;
        asm.grounded = false;
        return;
    }

    let exclude_char = asm.character_id.as_deref();
    let step_up_allowance = if asm.humanoid_id.is_some() { 1.2 } else { 0.0 };

    // 5a. Vertical (Y) sweep & floor/ceiling resolution.
    let old_y = asm.pos[1];
    let pre_vy = asm.lin_vel[1];
    let mut next_y = old_y + pre_vy * h;
    let mut hit_floor_surface: Option<SurfaceProps> = None;
    let mut hit_ceil_surface: Option<SurfaceProps> = None;
    let xz_inset = 1.0e-4;

    for col in colliders {
        if exclude_char.is_some() && col.character_ancestor.as_deref() == exclude_char {
            continue;
        }
        if assembly_ignores_part(asm, col.id.as_deref(), no_collide) {
            continue;
        }
        let b = &col.bounds;
        if asm.pos[0] + ext[0] - xz_inset <= b.min[0]
            || asm.pos[0] - ext[0] + xz_inset >= b.max[0]
            || asm.pos[2] + ext[2] - xz_inset <= b.min[2]
            || asm.pos[2] - ext[2] + xz_inset >= b.max[2]
        {
            continue;
        }
        let old_foot = old_y - down_ext;
        let next_foot = next_y - down_ext;
        if pre_vy <= 0.0 && old_foot >= b.max[1] - 0.35 && next_foot <= b.max[1] + 1.0e-4 {
            let candidate_y = b.max[1] + down_ext;
            if candidate_y >= next_y - 1.0e-6 {
                next_y = next_y.max(candidate_y);
                hit_floor_surface = Some(col.surface);
                if asm.can_touch && col.can_touch {
                    if let Some(ref cid) = col.id {
                        insert_ordered_pair(substep_contacts, &asm.root_id, cid);
                    }
                }
            }
        } else if pre_vy > 0.0 {
            let old_top = old_y + up_ext;
            let next_top = next_y + up_ext;
            if old_top <= b.min[1] + 0.25 && next_top >= b.min[1] - 1.0e-4 {
                next_y = next_y.min(b.min[1] - up_ext);
                hit_ceil_surface = Some(col.surface);
                if asm.can_touch && col.can_touch {
                    if let Some(ref cid) = col.id {
                        insert_ordered_pair(substep_contacts, &asm.root_id, cid);
                    }
                }
            }
        }
    }
    asm.pos[1] = next_y;

    let mut landed_this_step = false;
    if let Some(floor_surf) = hit_floor_surface {
        let (f_fric, f_elast) = combine_surface_props(asm.surface, floor_surf);
        if asm.humanoid_id.is_none() && f_elast > 0.0 && (-pre_vy) > BOUNCE_VELOCITY_THRESHOLD {
            asm.lin_vel[1] = -pre_vy * f_elast;
            if f_fric > 0.0 && !has_horiz_mover {
                let horiz = asm.lin_vel[0].hypot(asm.lin_vel[2]);
                if horiz > 1.0e-6 {
                    let drop_v = f_fric * (1.0 + f_elast) * (-pre_vy);
                    let keep = ((horiz - drop_v) / horiz).max(0.0);
                    asm.lin_vel[0] *= keep;
                    asm.lin_vel[2] *= keep;
                }
            }
        } else {
            asm.lin_vel[1] = 0.0;
            landed_this_step = true;
        }
    } else if let Some(ceil_surf) = hit_ceil_surface {
        let (_, c_elast) = combine_surface_props(asm.surface, ceil_surf);
        if asm.humanoid_id.is_none() && c_elast > 0.0 && pre_vy > BOUNCE_VELOCITY_THRESHOLD {
            asm.lin_vel[1] = -pre_vy * c_elast;
        } else {
            asm.lin_vel[1] = 0.0;
        }
    }
    asm.grounded = landed_this_step;

    // 5b. Horizontal (X) sweep & wall sliding / bounce.
    let pre_vx = asm.lin_vel[0];
    let dx = pre_vx * h;
    if dx.abs() > 0.0 {
        let old_x = asm.pos[0];
        let mut next_x = old_x + dx;
        let mut hit_x_surface: Option<SurfaceProps> = None;
        for col in colliders {
            if exclude_char.is_some() && col.character_ancestor.as_deref() == exclude_char {
                continue;
            }
            if assembly_ignores_part(asm, col.id.as_deref(), no_collide) {
                continue;
            }
            let b = &col.bounds;
            if asm.pos[2] + ext[2] - xz_inset <= b.min[2]
                || asm.pos[2] - ext[2] + xz_inset >= b.max[2]
            {
                continue;
            }
            let foot = asm.pos[1] - down_ext;
            let top = asm.pos[1] + up_ext;
            if top - 1.0e-3 <= b.min[1] || foot + 1.0e-3 >= b.max[1] {
                continue;
            }
            if step_up_allowance > 0.0 && b.max[1] - foot <= step_up_allowance && asm.grounded {
                if next_x + ext[0] > b.min[0] && next_x - ext[0] < b.max[0] {
                    asm.pos[1] = b.max[1] + down_ext;
                    continue;
                }
            }
            if dx > 0.0 && old_x + ext[0] <= b.min[0] + 0.15 && next_x + ext[0] > b.min[0] {
                next_x = next_x.min(b.min[0] - ext[0]);
                hit_x_surface = Some(col.surface);
                if asm.can_touch && col.can_touch {
                    if let Some(ref cid) = col.id {
                        insert_ordered_pair(substep_contacts, &asm.root_id, cid);
                    }
                }
            } else if dx < 0.0 && old_x - ext[0] >= b.max[0] - 0.15 && next_x - ext[0] < b.max[0] {
                next_x = next_x.max(b.max[0] + ext[0]);
                hit_x_surface = Some(col.surface);
                if asm.can_touch && col.can_touch {
                    if let Some(ref cid) = col.id {
                        insert_ordered_pair(substep_contacts, &asm.root_id, cid);
                    }
                }
            }
        }
        asm.pos[0] = next_x;
        if let Some(wsurf) = hit_x_surface {
            let (wf, we) = combine_surface_props(asm.surface, wsurf);
            if asm.humanoid_id.is_none() && we > 0.0 && pre_vx.abs() > BOUNCE_VELOCITY_THRESHOLD {
                asm.lin_vel[0] = -pre_vx * we;
            } else {
                asm.lin_vel[0] = 0.0;
            }
            if asm.humanoid_id.is_none() && wf > 0.0 && !has_horiz_mover {
                let tang = asm.lin_vel[1].hypot(asm.lin_vel[2]);
                if tang > 1.0e-6 {
                    let drop_v = wf * (1.0 + we) * pre_vx.abs();
                    let keep = ((tang - drop_v) / tang).max(0.0);
                    asm.lin_vel[1] *= keep;
                    asm.lin_vel[2] *= keep;
                }
            }
        }
    }

    // 5c. Horizontal (Z) sweep & wall sliding / bounce.
    let pre_vz = asm.lin_vel[2];
    let dz = pre_vz * h;
    if dz.abs() > 0.0 {
        let old_z = asm.pos[2];
        let mut next_z = old_z + dz;
        let mut hit_z_surface: Option<SurfaceProps> = None;
        for col in colliders {
            if exclude_char.is_some() && col.character_ancestor.as_deref() == exclude_char {
                continue;
            }
            if assembly_ignores_part(asm, col.id.as_deref(), no_collide) {
                continue;
            }
            let b = &col.bounds;
            if asm.pos[0] + ext[0] - xz_inset <= b.min[0]
                || asm.pos[0] - ext[0] + xz_inset >= b.max[0]
            {
                continue;
            }
            let foot = asm.pos[1] - down_ext;
            let top = asm.pos[1] + up_ext;
            if top - 1.0e-3 <= b.min[1] || foot + 1.0e-3 >= b.max[1] {
                continue;
            }
            if step_up_allowance > 0.0 && b.max[1] - foot <= step_up_allowance && asm.grounded {
                if next_z + ext[2] > b.min[2] && next_z - ext[2] < b.max[2] {
                    asm.pos[1] = b.max[1] + down_ext;
                    continue;
                }
            }
            if dz > 0.0 && old_z + ext[2] <= b.min[2] + 0.15 && next_z + ext[2] > b.min[2] {
                next_z = next_z.min(b.min[2] - ext[2]);
                hit_z_surface = Some(col.surface);
                if asm.can_touch && col.can_touch {
                    if let Some(ref cid) = col.id {
                        insert_ordered_pair(substep_contacts, &asm.root_id, cid);
                    }
                }
            } else if dz < 0.0 && old_z - ext[2] >= b.max[2] - 0.15 && next_z - ext[2] < b.max[2] {
                next_z = next_z.max(b.max[2] + ext[2]);
                hit_z_surface = Some(col.surface);
                if asm.can_touch && col.can_touch {
                    if let Some(ref cid) = col.id {
                        insert_ordered_pair(substep_contacts, &asm.root_id, cid);
                    }
                }
            }
        }
        asm.pos[2] = next_z;
        if let Some(wsurf) = hit_z_surface {
            let (wf, we) = combine_surface_props(asm.surface, wsurf);
            if asm.humanoid_id.is_none() && we > 0.0 && pre_vz.abs() > BOUNCE_VELOCITY_THRESHOLD {
                asm.lin_vel[2] = -pre_vz * we;
            } else {
                asm.lin_vel[2] = 0.0;
            }
            if asm.humanoid_id.is_none() && wf > 0.0 && !has_horiz_mover {
                let tang = asm.lin_vel[0].hypot(asm.lin_vel[1]);
                if tang > 1.0e-6 {
                    let drop_v = wf * (1.0 + we) * pre_vz.abs();
                    let keep = ((tang - drop_v) / tang).max(0.0);
                    asm.lin_vel[0] *= keep;
                    asm.lin_vel[1] *= keep;
                }
            }
        }
    }

    // 5d. Ground friction for ordinary non-driven parts resting on a floor.
    if asm.grounded && asm.humanoid_id.is_none() && !has_horiz_mover {
        let horiz_speed = asm.lin_vel[0].hypot(asm.lin_vel[2]);
        if horiz_speed > 0.0 {
            let (eff_friction, _) =
                combine_surface_props(asm.surface, hit_floor_surface.unwrap_or_default());
            let drop_v = eff_friction * gravity * h;
            if drop_v >= horiz_speed {
                asm.lin_vel[0] = 0.0;
                asm.lin_vel[2] = 0.0;
            } else {
                let keep = (horiz_speed - drop_v) / horiz_speed;
                asm.lin_vel[0] *= keep;
                asm.lin_vel[2] *= keep;
            }
        }
    }
}

#[inline]
fn insert_ordered_pair(set: &mut BTreeSet<(String, String)>, a: &str, b: &str) {
    if set.len() >= MAX_ACTIVE_TOUCHES || a == b {
        return;
    }
    let pair = if a < b {
        (a.to_owned(), b.to_owned())
    } else {
        (b.to_owned(), a.to_owned())
    };
    set.insert(pair);
}

fn assembly_ignores_part(
    asm: &SimulatedAssembly,
    other_id: Option<&str>,
    no_collide: &HashMap<String, HashSet<String>>,
) -> bool {
    if no_collide.is_empty() {
        return false;
    }
    let Some(oid) = other_id else {
        return false;
    };
    asm.members
        .iter()
        .any(|m| no_collide.get(&m.id).is_some_and(|s| s.contains(oid)))
}

fn assemblies_ignore_collision(
    a: &SimulatedAssembly,
    b: &SimulatedAssembly,
    no_collide: &HashMap<String, HashSet<String>>,
) -> bool {
    if no_collide.is_empty() {
        return false;
    }
    a.members.iter().any(|ma| {
        no_collide
            .get(&ma.id)
            .is_some_and(|set| b.members.iter().any(|mb| set.contains(&mb.id)))
    })
}

fn solve_dynamic_collisions(
    assemblies: &mut [SimulatedAssembly],
    no_collide: &HashMap<String, HashSet<String>>,
    substep_contacts: &mut BTreeSet<(String, String)>,
) {
    let n = assemblies.len();
    for i in 0..n {
        if !assemblies[i].can_collide {
            continue;
        }
        for j in (i + 1)..n {
            if !assemblies[j].can_collide {
                continue;
            }
            if assemblies_ignore_collision(&assemblies[i], &assemblies[j], no_collide) {
                continue;
            }
            let (left, right) = assemblies.split_at_mut(j);
            let a = &mut left[i];
            let b = &mut right[0];

            let ext_a = world_extents(&a.rot, a.half_size);
            let ext_b = world_extents(&b.rot, b.half_size);
            let min_a = [
                a.pos[0] - ext_a[0],
                a.pos[1] - ext_a[1] - a.foot_clearance,
                a.pos[2] - ext_a[2],
            ];
            let max_a = [a.pos[0] + ext_a[0], a.pos[1] + ext_a[1], a.pos[2] + ext_a[2]];
            let min_b = [
                b.pos[0] - ext_b[0],
                b.pos[1] - ext_b[1] - b.foot_clearance,
                b.pos[2] - ext_b[2],
            ];
            let max_b = [b.pos[0] + ext_b[0], b.pos[1] + ext_b[1], b.pos[2] + ext_b[2]];

            let ox = max_a[0].min(max_b[0]) - min_a[0].max(min_b[0]);
            if ox <= 0.0 {
                continue;
            }
            let oy = max_a[1].min(max_b[1]) - min_a[1].max(min_b[1]);
            if oy <= 0.0 {
                continue;
            }
            let oz = max_a[2].min(max_b[2]) - min_a[2].max(min_b[2]);
            if oz <= 0.0 {
                continue;
            }

            if a.can_touch && b.can_touch {
                insert_ordered_pair(substep_contacts, &a.root_id, &b.root_id);
            }

            let overlaps = [ox, oy, oz];
            let mut axis = 0usize;
            if overlaps[1] < overlaps[axis] {
                axis = 1;
            }
            if overlaps[2] < overlaps[axis] {
                axis = 2;
            }
            let pen = overlaps[axis];
            let ca = 0.5 * (min_a[axis] + max_a[axis]);
            let cb = 0.5 * (min_b[axis] + max_b[axis]);
            let sign = if cb >= ca { 1.0 } else { -1.0 };

            let inv_ma = 1.0 / a.mass;
            let inv_mb = 1.0 / b.mass;
            let inv_sum = inv_ma + inv_mb;

            if axis == 1 && sign > 0.0 && a.grounded {
                b.pos[1] += pen;
                b.grounded = true;
            } else if axis == 1 && sign < 0.0 && b.grounded {
                a.pos[1] += pen;
                a.grounded = true;
            } else {
                a.pos[axis] -= sign * pen * (inv_ma / inv_sum);
                b.pos[axis] += sign * pen * (inv_mb / inv_sum);
            }

            let mut normal = [0.0; 3];
            normal[axis] = sign;
            let rv = sub3(b.lin_vel, a.lin_vel);
            let vn = dot3(rv, normal);
            if vn < 0.0 {
                let (fric, mut elast) = combine_surface_props(a.surface, b.surface);
                if a.humanoid_id.is_some()
                    || b.humanoid_id.is_some()
                    || (-vn) <= BOUNCE_VELOCITY_THRESHOLD
                {
                    elast = 0.0;
                }
                let j_n = -(1.0 + elast) * vn / inv_sum;
                a.lin_vel[axis] -= sign * j_n * inv_ma;
                b.lin_vel[axis] += sign * j_n * inv_mb;

                if fric > 0.0 {
                    let rv_post = sub3(b.lin_vel, a.lin_vel);
                    let vt = sub3(rv_post, scale3(normal, dot3(rv_post, normal)));
                    let vt_len = len3(vt);
                    if vt_len > 1.0e-6 {
                        let t_dir = scale3(vt, 1.0 / vt_len);
                        let j_t = (vt_len / inv_sum).min(fric * j_n);
                        a.lin_vel = add3(a.lin_vel, scale3(t_dir, j_t * inv_ma));
                        b.lin_vel = sub3(b.lin_vel, scale3(t_dir, j_t * inv_mb));
                    }
                }
            }
        }
    }
}

fn build_mechanical_constraint_spec(
    ctx: &world::WorldRef,
    id: &str,
    cls: &str,
    root_set: &HashSet<&str>,
    member_lookup: &HashMap<String, (usize, [f64; 3], [f64; 9])>,
) -> Option<MechanicalConstraintSpec> {
    let att0_id = read_ref(ctx, id, "Attachment0")?;
    let att1_id = read_ref(ctx, id, "Attachment1")?;
    let part0_id = resolve_attachment_part(ctx, &att0_id)?;
    let part1_id = resolve_attachment_part(ctx, &att1_id)?;
    if part0_id == part1_id
        || !root_set.contains(part0_id.as_str())
        || !root_set.contains(part1_id.as_str())
    {
        return None;
    }

    let ep0 = resolve_constraint_endpoint(ctx, &att0_id, &part0_id, member_lookup)?;
    let ep1 = resolve_constraint_endpoint(ctx, &att1_id, &part1_id, member_lookup)?;
    match (&ep0, &ep1) {
        (ConstraintEndpoint::Static { .. }, ConstraintEndpoint::Static { .. }) => return None,
        (
            ConstraintEndpoint::Assembly { asm_idx: a, .. },
            ConstraintEndpoint::Assembly { asm_idx: b, .. },
        ) if a == b => return None,
        _ => {}
    }

    let kind = match cls {
        "SpringConstraint" => {
            let stiffness = read_number(ctx, id, "Stiffness").unwrap_or(0.0).max(0.0);
            let damping = read_number(ctx, id, "Damping").unwrap_or(0.0).max(0.0);
            let free_length = read_number(ctx, id, "FreeLength").unwrap_or(1.0).max(0.0);
            let max_force = read_number_allow_inf(ctx, id, "MaxForce")
                .unwrap_or(f64::INFINITY)
                .max(0.0);
            let limits_enabled = read_bool(ctx, id, "LimitsEnabled").unwrap_or(false);
            let min_length = read_number(ctx, id, "MinLength").unwrap_or(0.0).max(0.0);
            let max_length = read_number(ctx, id, "MaxLength")
                .unwrap_or(5.0)
                .max(min_length);
            ConstraintKind::Spring {
                stiffness,
                damping,
                free_length,
                max_force,
                limits_enabled,
                min_length,
                max_length,
            }
        }
        "RopeConstraint" => {
            let length = read_number(ctx, id, "Length").unwrap_or(5.0).max(0.0);
            let restitution = read_number(ctx, id, "Restitution")
                .unwrap_or(0.0)
                .clamp(0.0, 1.0);
            ConstraintKind::Rope {
                length,
                restitution,
            }
        }
        "RodConstraint" => {
            let length = read_number(ctx, id, "Length").unwrap_or(5.0).max(0.0);
            ConstraintKind::Rod { length }
        }
        "HingeConstraint" => {
            let actuator_type = read_enum_val(ctx, id, "ActuatorType").unwrap_or(0);
            let angular_velocity = read_number(ctx, id, "AngularVelocity").unwrap_or(0.0);
            let angular_speed = read_number_allow_inf(ctx, id, "AngularSpeed")
                .unwrap_or(0.0)
                .max(0.0);
            let motor_max_torque = read_number_allow_inf(ctx, id, "MotorMaxTorque")
                .unwrap_or(0.0)
                .max(0.0);
            let motor_max_accel = read_number_allow_inf(ctx, id, "MotorMaxAcceleration")
                .or_else(|| read_number_allow_inf(ctx, id, "MotorMaxAngularAcceleration"))
                .unwrap_or(500_000.0)
                .max(0.0);
            let servo_max_torque = read_number_allow_inf(ctx, id, "ServoMaxTorque")
                .unwrap_or(0.0)
                .max(0.0);
            let target_angle_rad = read_number(ctx, id, "TargetAngle")
                .unwrap_or(0.0)
                .to_radians();
            let limits_enabled = read_bool(ctx, id, "LimitsEnabled").unwrap_or(false);
            let lower_angle_rad = read_number(ctx, id, "LowerAngle")
                .unwrap_or(-45.0)
                .to_radians();
            let upper_angle_rad = read_number(ctx, id, "UpperAngle")
                .unwrap_or(45.0)
                .to_radians();
            let restitution = read_number(ctx, id, "Restitution")
                .unwrap_or(0.0)
                .clamp(0.0, 1.0);
            ConstraintKind::Hinge {
                actuator_type,
                angular_velocity,
                angular_speed,
                motor_max_torque,
                motor_max_accel,
                servo_max_torque,
                target_angle_rad,
                limits_enabled,
                lower_angle_rad,
                upper_angle_rad,
                restitution,
            }
        }
        "PrismaticConstraint" => {
            let actuator_type = read_enum_val(ctx, id, "ActuatorType").unwrap_or(0);
            let velocity = read_number(ctx, id, "Velocity").unwrap_or(0.0);
            let speed = read_number_allow_inf(ctx, id, "Speed")
                .unwrap_or(0.0)
                .max(0.0);
            let motor_max_force = read_number_allow_inf(ctx, id, "MotorMaxForce")
                .unwrap_or(0.0)
                .max(0.0);
            let motor_max_accel = read_number_allow_inf(ctx, id, "MotorMaxAcceleration")
                .unwrap_or(f64::INFINITY)
                .max(0.0);
            let servo_max_force = read_number_allow_inf(ctx, id, "ServoMaxForce")
                .unwrap_or(0.0)
                .max(0.0);
            let target_position = read_number(ctx, id, "TargetPosition").unwrap_or(0.0);
            let limits_enabled = read_bool(ctx, id, "LimitsEnabled").unwrap_or(false);
            let lower_limit = read_number(ctx, id, "LowerLimit").unwrap_or(0.0);
            let upper_limit = read_number(ctx, id, "UpperLimit").unwrap_or(5.0);
            let restitution = read_number(ctx, id, "Restitution")
                .unwrap_or(0.0)
                .clamp(0.0, 1.0);
            ConstraintKind::Prismatic {
                actuator_type,
                velocity,
                speed,
                motor_max_force,
                motor_max_accel,
                servo_max_force,
                target_position,
                limits_enabled,
                lower_limit,
                upper_limit,
                restitution,
            }
        }
        _ => return None,
    };

    Some(MechanicalConstraintSpec {
        id: id.to_owned(),
        class: cls.to_owned(),
        att0_id,
        att1_id,
        ep0,
        ep1,
        kind,
    })
}

fn resolve_constraint_endpoint(
    ctx: &world::WorldRef,
    att_id: &str,
    part_id: &str,
    member_lookup: &HashMap<String, (usize, [f64; 3], [f64; 9])>,
) -> Option<ConstraintEndpoint> {
    let (att_lp, att_lr) = read_attachment_local_frame(ctx, att_id);
    if let Some(&(asm_idx, mem_rp, mem_rr)) = member_lookup.get(part_id) {
        let (local_pos, local_rot) = compose_frame(mem_rp, mem_rr, att_lp, att_lr);
        return Some(ConstraintEndpoint::Assembly {
            asm_idx,
            local_pos,
            local_rot,
        });
    }
    let (pp, pr) = read_part_frame(ctx, part_id)?;
    let (world_pos, world_rot) = compose_frame(pp, pr, att_lp, att_lr);
    Some(ConstraintEndpoint::Static {
        world_pos,
        world_rot,
    })
}

fn eval_endpoint(
    ep: &ConstraintEndpoint,
    assemblies: &[SimulatedAssembly],
) -> ([f64; 3], [f64; 9], [f64; 3], [f64; 3], f64, f64) {
    match *ep {
        ConstraintEndpoint::Static {
            world_pos,
            world_rot,
        } => (world_pos, world_rot, [0.0; 3], [0.0; 3], 0.0, 0.0),
        ConstraintEndpoint::Assembly {
            asm_idx,
            local_pos,
            local_rot,
        } => {
            let asm = &assemblies[asm_idx];
            let (wp, wr) = compose_frame(asm.pos, asm.rot, local_pos, local_rot);
            let r_arm = sub3(wp, asm.pos);
            let wv = add3(asm.lin_vel, cross3(asm.ang_vel, r_arm));
            let inertia = (asm.mass
                * (asm.half_size[0] * asm.half_size[0]
                    + asm.half_size[1] * asm.half_size[1]
                    + asm.half_size[2] * asm.half_size[2])
                / 3.0)
                .max(0.1);
            (wp, wr, wv, asm.ang_vel, 1.0 / asm.mass, 1.0 / inertia)
        }
    }
}

fn apply_constraint_actuators(
    mc: &MechanicalConstraintSpec,
    assemblies: &mut [SimulatedAssembly],
    h: f64,
) {
    let (p0, r0, v0, w0, inv_m0, inv_i0) = eval_endpoint(&mc.ep0, assemblies);
    let (p1, r1, v1, w1, inv_m1, inv_i1) = eval_endpoint(&mc.ep1, assemblies);

    match mc.kind {
        ConstraintKind::Spring {
            stiffness,
            damping,
            free_length,
            max_force,
            ..
        } => {
            if (stiffness <= 0.0 && damping <= 0.0) || max_force <= 0.0 {
                return;
            }
            let delta = sub3(p1, p0);
            let dist = len3(delta);
            let dir = if dist > 1.0e-6 {
                scale3(delta, 1.0 / dist)
            } else {
                [0.0, 1.0, 0.0]
            };
            let rel_v = dot3(sub3(v1, v0), dir);
            let raw_f = -stiffness * (dist - free_length) - damping * rel_v;
            let f = if max_force.is_finite() {
                raw_f.clamp(-max_force, max_force)
            } else {
                raw_f
            };
            let impulse = scale3(dir, f * h);
            if let ConstraintEndpoint::Assembly { asm_idx, .. } = mc.ep0 {
                assemblies[asm_idx].lin_vel =
                    sub3(assemblies[asm_idx].lin_vel, scale3(impulse, inv_m0));
            }
            if let ConstraintEndpoint::Assembly { asm_idx, .. } = mc.ep1 {
                assemblies[asm_idx].lin_vel =
                    add3(assemblies[asm_idx].lin_vel, scale3(impulse, inv_m1));
            }
        }
        ConstraintKind::Hinge {
            actuator_type,
            angular_velocity,
            angular_speed,
            motor_max_torque,
            motor_max_accel,
            servo_max_torque,
            target_angle_rad,
            ..
        } => {
            let inv_i_sum = inv_i0 + inv_i1;
            if inv_i_sum <= 0.0 || !matches!(actuator_type, 1 | 2) {
                return;
            }
            let mut axis = normalize3(col0(&r0));
            if axis == [0.0; 3] {
                axis = [1.0, 0.0, 0.0];
            }
            let rel_w = dot3(sub3(w1, w0), axis);
            let (desired_w, limit_dw) = if actuator_type == 1 {
                if motor_max_torque <= 0.0 {
                    return;
                }
                let dw_t = if motor_max_torque.is_finite() {
                    motor_max_torque * inv_i_sum * h
                } else {
                    f64::INFINITY
                };
                let dw_a = if motor_max_accel.is_finite() && motor_max_accel > 0.0 {
                    motor_max_accel * h
                } else {
                    f64::INFINITY
                };
                (angular_velocity, dw_t.min(dw_a))
            } else {
                if servo_max_torque <= 0.0 {
                    return;
                }
                let cur_rad = hinge_angle_rad(&r0, &r1);
                let err_rad = wrap_pi(target_angle_rad - cur_rad);
                let mut dw = err_rad * 15.0;
                if angular_speed > 0.0 && angular_speed.is_finite() {
                    dw = dw.clamp(-angular_speed, angular_speed);
                }
                let max_dw = if servo_max_torque.is_finite() {
                    servo_max_torque * inv_i_sum * h
                } else {
                    f64::INFINITY
                };
                (dw, max_dw)
            };
            let diff_w = desired_w - rel_w;
            let applied_dw = if limit_dw >= diff_w.abs() {
                diff_w
            } else {
                diff_w.signum() * limit_dw
            };
            if let ConstraintEndpoint::Assembly { asm_idx, .. } = mc.ep0 {
                assemblies[asm_idx].ang_vel = sub3(
                    assemblies[asm_idx].ang_vel,
                    scale3(axis, applied_dw * (inv_i0 / inv_i_sum)),
                );
            }
            if let ConstraintEndpoint::Assembly { asm_idx, .. } = mc.ep1 {
                assemblies[asm_idx].ang_vel = add3(
                    assemblies[asm_idx].ang_vel,
                    scale3(axis, applied_dw * (inv_i1 / inv_i_sum)),
                );
            }
        }
        ConstraintKind::Prismatic {
            actuator_type,
            velocity,
            speed,
            motor_max_force,
            motor_max_accel,
            servo_max_force,
            target_position,
            ..
        } => {
            let inv_sum = inv_m0 + inv_m1;
            if inv_sum <= 0.0 || !matches!(actuator_type, 1 | 2) {
                return;
            }
            let mut axis = normalize3(col0(&r0));
            if axis == [0.0; 3] {
                axis = [1.0, 0.0, 0.0];
            }
            let s = dot3(sub3(p1, p0), axis);
            let vs = dot3(sub3(v1, v0), axis);
            let (desired_v, limit_dv) = if actuator_type == 1 {
                if motor_max_force <= 0.0 {
                    return;
                }
                let dv_f = if motor_max_force.is_finite() {
                    motor_max_force * inv_sum * h
                } else {
                    f64::INFINITY
                };
                let dv_a = if motor_max_accel.is_finite() && motor_max_accel > 0.0 {
                    motor_max_accel * h
                } else {
                    f64::INFINITY
                };
                (velocity, dv_f.min(dv_a))
            } else {
                if servo_max_force <= 0.0 {
                    return;
                }
                let mut dv = (target_position - s) * 18.0;
                if speed > 0.0 && speed.is_finite() {
                    dv = dv.clamp(-speed, speed);
                }
                let max_dv = if servo_max_force.is_finite() {
                    servo_max_force * inv_sum * h
                } else {
                    f64::INFINITY
                };
                (dv, max_dv)
            };
            let diff_v = desired_v - vs;
            let applied_dv = if limit_dv >= diff_v.abs() {
                diff_v
            } else {
                diff_v.signum() * limit_dv
            };
            if let ConstraintEndpoint::Assembly { asm_idx, .. } = mc.ep0 {
                assemblies[asm_idx].lin_vel = sub3(
                    assemblies[asm_idx].lin_vel,
                    scale3(axis, applied_dv * (inv_m0 / inv_sum)),
                );
            }
            if let ConstraintEndpoint::Assembly { asm_idx, .. } = mc.ep1 {
                assemblies[asm_idx].lin_vel = add3(
                    assemblies[asm_idx].lin_vel,
                    scale3(axis, applied_dv * (inv_m1 / inv_sum)),
                );
            }
        }
        _ => {}
    }
}

fn project_distance_constraint(
    ep0: &ConstraintEndpoint,
    ep1: &ConstraintEndpoint,
    assemblies: &mut [SimulatedAssembly],
    target_len: f64,
    restitution: f64,
    only_when_greater: bool,
    only_when_less: bool,
) {
    let (p0, _, v0, _, inv_m0, _) = eval_endpoint(ep0, assemblies);
    let (p1, _, v1, _, inv_m1, _) = eval_endpoint(ep1, assemblies);
    let inv_sum = inv_m0 + inv_m1;
    if inv_sum <= 0.0 {
        return;
    }
    let delta = sub3(p1, p0);
    let dist = len3(delta);
    if only_when_greater && dist <= target_len {
        return;
    }
    if only_when_less && dist >= target_len {
        return;
    }
    let dir = if dist > 1.0e-6 {
        scale3(delta, 1.0 / dist)
    } else {
        [0.0, 1.0, 0.0]
    };
    let err = dist - target_len;
    if let ConstraintEndpoint::Assembly { asm_idx, .. } = *ep0 {
        let corr = scale3(dir, err * (inv_m0 / inv_sum));
        assemblies[asm_idx].pos = add3(assemblies[asm_idx].pos, corr);
        if corr[1] > 1.0e-4 {
            assemblies[asm_idx].grounded = false;
        }
    }
    if let ConstraintEndpoint::Assembly { asm_idx, .. } = *ep1 {
        let corr = scale3(dir, err * (inv_m1 / inv_sum));
        assemblies[asm_idx].pos = sub3(assemblies[asm_idx].pos, corr);
        if -corr[1] > 1.0e-4 {
            assemblies[asm_idx].grounded = false;
        }
    }

    let vn = dot3(sub3(v1, v0), dir);
    let violates_vel = if only_when_greater {
        vn > 0.0
    } else if only_when_less {
        vn < 0.0
    } else {
        true
    };
    if violates_vel {
        let e = if vn.abs() > BOUNCE_VELOCITY_THRESHOLD {
            restitution
        } else {
            0.0
        };
        let j = -(1.0 + e) * vn / inv_sum;
        if let ConstraintEndpoint::Assembly { asm_idx, .. } = *ep0 {
            assemblies[asm_idx].lin_vel =
                sub3(assemblies[asm_idx].lin_vel, scale3(dir, j * inv_m0));
        }
        if let ConstraintEndpoint::Assembly { asm_idx, .. } = *ep1 {
            assemblies[asm_idx].lin_vel =
                add3(assemblies[asm_idx].lin_vel, scale3(dir, j * inv_m1));
        }
    }
}

fn project_mechanical_constraint(
    mc: &MechanicalConstraintSpec,
    assemblies: &mut [SimulatedAssembly],
) {
    match mc.kind {
        ConstraintKind::Spring {
            limits_enabled,
            min_length,
            max_length,
            ..
        } => {
            if limits_enabled {
                project_distance_constraint(
                    &mc.ep0,
                    &mc.ep1,
                    assemblies,
                    min_length,
                    0.0,
                    false,
                    true,
                );
                project_distance_constraint(
                    &mc.ep0,
                    &mc.ep1,
                    assemblies,
                    max_length,
                    0.0,
                    true,
                    false,
                );
            }
        }
        ConstraintKind::Rope {
            length,
            restitution,
        } => {
            project_distance_constraint(
                &mc.ep0,
                &mc.ep1,
                assemblies,
                length,
                restitution,
                true,
                false,
            );
        }
        ConstraintKind::Rod { length } => {
            project_distance_constraint(&mc.ep0, &mc.ep1, assemblies, length, 0.0, false, false);
        }
        ConstraintKind::Hinge {
            limits_enabled,
            lower_angle_rad,
            upper_angle_rad,
            restitution,
            ..
        } => {
            let (_, r0, _, w0, _, inv_i0) = eval_endpoint(&mc.ep0, assemblies);
            let (_, r1, _, w1, _, inv_i1) = eval_endpoint(&mc.ep1, assemblies);
            let inv_i_sum = inv_i0 + inv_i1;
            if inv_i_sum > 0.0 {
                let mut axis0 = normalize3(col0(&r0));
                if axis0 == [0.0; 3] {
                    axis0 = [1.0, 0.0, 0.0];
                }
                let axis1 = normalize3(col0(&r1));
                let align_cross = cross3(axis1, axis0);
                let sin_err = len3(align_cross);
                if sin_err > 1.0e-5 {
                    let tilt_axis = scale3(align_cross, 1.0 / sin_err);
                    let tilt_ang = sin_err.clamp(-1.0, 1.0).asin();
                    if let ConstraintEndpoint::Assembly { asm_idx, .. } = mc.ep0 {
                        let d = axis_angle_matrix(tilt_axis, -tilt_ang * (inv_i0 / inv_i_sum));
                        assemblies[asm_idx].rot = orthonormalize(mul_mat(&d, &assemblies[asm_idx].rot));
                    }
                    if let ConstraintEndpoint::Assembly { asm_idx, .. } = mc.ep1 {
                        let d = axis_angle_matrix(tilt_axis, tilt_ang * (inv_i1 / inv_i_sum));
                        assemblies[asm_idx].rot = orthonormalize(mul_mat(&d, &assemblies[asm_idx].rot));
                    }
                }
                let rel_w = sub3(w1, w0);
                let off_w = sub3(rel_w, scale3(axis0, dot3(rel_w, axis0)));
                if let ConstraintEndpoint::Assembly { asm_idx, .. } = mc.ep0 {
                    assemblies[asm_idx].ang_vel = add3(
                        assemblies[asm_idx].ang_vel,
                        scale3(off_w, inv_i0 / inv_i_sum),
                    );
                }
                if let ConstraintEndpoint::Assembly { asm_idx, .. } = mc.ep1 {
                    assemblies[asm_idx].ang_vel = sub3(
                        assemblies[asm_idx].ang_vel,
                        scale3(off_w, inv_i1 / inv_i_sum),
                    );
                }

                if limits_enabled && lower_angle_rad <= upper_angle_rad {
                    let (_, r0_now, _, w0_now, _, _) = eval_endpoint(&mc.ep0, assemblies);
                    let (_, r1_now, _, w1_now, _, _) = eval_endpoint(&mc.ep1, assemblies);
                    let cur = hinge_angle_rad(&r0_now, &r1_now);
                    let ang_err = if cur < lower_angle_rad {
                        Some((lower_angle_rad - cur, true))
                    } else if cur > upper_angle_rad {
                        Some((upper_angle_rad - cur, false))
                    } else {
                        None
                    };
                    if let Some((corr, is_lower)) = ang_err {
                        if let ConstraintEndpoint::Assembly { asm_idx, .. } = mc.ep0 {
                            let d = axis_angle_matrix(axis0, -corr * (inv_i0 / inv_i_sum));
                            assemblies[asm_idx].rot =
                                orthonormalize(mul_mat(&d, &assemblies[asm_idx].rot));
                        }
                        if let ConstraintEndpoint::Assembly { asm_idx, .. } = mc.ep1 {
                            let d = axis_angle_matrix(axis0, corr * (inv_i1 / inv_i_sum));
                            assemblies[asm_idx].rot =
                                orthonormalize(mul_mat(&d, &assemblies[asm_idx].rot));
                        }
                        let rw = dot3(sub3(w1_now, w0_now), axis0);
                        if (is_lower && rw < 0.0) || (!is_lower && rw > 0.0) {
                            let dw = -(1.0 + restitution) * rw;
                            if let ConstraintEndpoint::Assembly { asm_idx, .. } = mc.ep0 {
                                assemblies[asm_idx].ang_vel = sub3(
                                    assemblies[asm_idx].ang_vel,
                                    scale3(axis0, dw * (inv_i0 / inv_i_sum)),
                                );
                            }
                            if let ConstraintEndpoint::Assembly { asm_idx, .. } = mc.ep1 {
                                assemblies[asm_idx].ang_vel = add3(
                                    assemblies[asm_idx].ang_vel,
                                    scale3(axis0, dw * (inv_i1 / inv_i_sum)),
                                );
                            }
                        }
                    }
                }
            }

            // Pin Attachment0 and Attachment1 world positions & point velocities together.
            let (p0, _, _, _, inv_m0, _) = eval_endpoint(&mc.ep0, assemblies);
            let (p1, _, _, _, inv_m1, _) = eval_endpoint(&mc.ep1, assemblies);
            let inv_sum = inv_m0 + inv_m1;
            if inv_sum > 0.0 {
                let pin_err = sub3(p1, p0);
                if let ConstraintEndpoint::Assembly { asm_idx, .. } = mc.ep0 {
                    assemblies[asm_idx].pos = add3(
                        assemblies[asm_idx].pos,
                        scale3(pin_err, inv_m0 / inv_sum),
                    );
                }
                if let ConstraintEndpoint::Assembly { asm_idx, .. } = mc.ep1 {
                    assemblies[asm_idx].pos = sub3(
                        assemblies[asm_idx].pos,
                        scale3(pin_err, inv_m1 / inv_sum),
                    );
                }
                let (_, _, v0_pin, _, _, _) = eval_endpoint(&mc.ep0, assemblies);
                let (_, _, v1_pin, _, _, _) = eval_endpoint(&mc.ep1, assemblies);
                let dv = sub3(v1_pin, v0_pin);
                if let ConstraintEndpoint::Assembly { asm_idx, .. } = mc.ep0 {
                    assemblies[asm_idx].lin_vel = add3(
                        assemblies[asm_idx].lin_vel,
                        scale3(dv, inv_m0 / inv_sum),
                    );
                }
                if let ConstraintEndpoint::Assembly { asm_idx, .. } = mc.ep1 {
                    assemblies[asm_idx].lin_vel = sub3(
                        assemblies[asm_idx].lin_vel,
                        scale3(dv, inv_m1 / inv_sum),
                    );
                }
            }
        }
        ConstraintKind::Prismatic {
            limits_enabled,
            lower_limit,
            upper_limit,
            restitution,
            ..
        } => {
            // 1. Lock relative orientation of slider Attachment1 to rail Attachment0.
            let (_, r0_init, _, _, inv_m0, inv_i0) = eval_endpoint(&mc.ep0, assemblies);
            let (_, _, _, _, inv_m1, inv_i1) = eval_endpoint(&mc.ep1, assemblies);
            if inv_i1 > 0.0 && inv_i0 == 0.0 {
                if let ConstraintEndpoint::Assembly {
                    asm_idx,
                    local_rot,
                    ..
                } = mc.ep1
                {
                    assemblies[asm_idx].rot =
                        orthonormalize(mul_mat(&r0_init, &transpose_mat(&local_rot)));
                    assemblies[asm_idx].ang_vel = [0.0; 3];
                }
            } else if inv_i0 > 0.0 && inv_i1 == 0.0 {
                let (_, r1_init, _, _, _, _) = eval_endpoint(&mc.ep1, assemblies);
                if let ConstraintEndpoint::Assembly {
                    asm_idx,
                    local_rot,
                    ..
                } = mc.ep0
                {
                    assemblies[asm_idx].rot =
                        orthonormalize(mul_mat(&r1_init, &transpose_mat(&local_rot)));
                    assemblies[asm_idx].ang_vel = [0.0; 3];
                }
            }

            // 2. Project perpendicular position & velocity onto Attachment0 X-axis, plus linear limits.
            let (p0, r0, v0, _, _, _) = eval_endpoint(&mc.ep0, assemblies);
            let (p1, _, v1, _, _, _) = eval_endpoint(&mc.ep1, assemblies);
            let inv_sum = inv_m0 + inv_m1;
            if inv_sum <= 0.0 {
                return;
            }
            let mut axis = normalize3(col0(&r0));
            if axis == [0.0; 3] {
                axis = [1.0, 0.0, 0.0];
            }
            let delta = sub3(p1, p0);
            let s = dot3(delta, axis);
            let perp = sub3(delta, scale3(axis, s));
            let mut total_pos_err = perp;

            let (lo, hi) = (lower_limit.min(upper_limit), lower_limit.max(upper_limit));
            let mut limit_hit: Option<bool> = None;
            if limits_enabled {
                if s < lo {
                    total_pos_err = add3(total_pos_err, scale3(axis, s - lo));
                    limit_hit = Some(true);
                } else if s > hi {
                    total_pos_err = add3(total_pos_err, scale3(axis, s - hi));
                    limit_hit = Some(false);
                }
            }

            if let ConstraintEndpoint::Assembly { asm_idx, .. } = mc.ep0 {
                assemblies[asm_idx].pos = add3(
                    assemblies[asm_idx].pos,
                    scale3(total_pos_err, inv_m0 / inv_sum),
                );
            }
            if let ConstraintEndpoint::Assembly { asm_idx, .. } = mc.ep1 {
                assemblies[asm_idx].pos = sub3(
                    assemblies[asm_idx].pos,
                    scale3(total_pos_err, inv_m1 / inv_sum),
                );
            }

            let dv = sub3(v1, v0);
            let vs = dot3(dv, axis);
            let mut vel_corr = sub3(dv, scale3(axis, vs));
            if let Some(is_lower) = limit_hit {
                if (is_lower && vs < 0.0) || (!is_lower && vs > 0.0) {
                    let e = if vs.abs() > BOUNCE_VELOCITY_THRESHOLD {
                        restitution
                    } else {
                        0.0
                    };
                    vel_corr = add3(vel_corr, scale3(axis, (1.0 + e) * vs));
                }
            }
            if let ConstraintEndpoint::Assembly { asm_idx, .. } = mc.ep0 {
                assemblies[asm_idx].lin_vel = add3(
                    assemblies[asm_idx].lin_vel,
                    scale3(vel_corr, inv_m0 / inv_sum),
                );
            }
            if let ConstraintEndpoint::Assembly { asm_idx, .. } = mc.ep1 {
                assemblies[asm_idx].lin_vel = sub3(
                    assemblies[asm_idx].lin_vel,
                    scale3(vel_corr, inv_m1 / inv_sum),
                );
            }
        }
    }
}

fn update_constraint_telemetry(
    ctx: &world::WorldRef,
    mc: &MechanicalConstraintSpec,
    assemblies: &[SimulatedAssembly],
) {
    if !ctx.borrow().nodes.is_live(&mc.id) {
        return;
    }
    let (p0, r0, _, _, _, _) = eval_endpoint(&mc.ep0, assemblies);
    let (p1, r1, _, _, _, _) = eval_endpoint(&mc.ep1, assemblies);
    let delta = sub3(p1, p0);
    match mc.kind {
        ConstraintKind::Spring { .. } => {
            let _ = world::set_engine_property(ctx, &mc.id, "CurrentLength", json!(len3(delta)), None);
        }
        ConstraintKind::Rope { .. } | ConstraintKind::Rod { .. } => {
            let _ =
                world::set_engine_property(ctx, &mc.id, "CurrentDistance", json!(len3(delta)), None);
        }
        ConstraintKind::Hinge { .. } => {
            let deg = hinge_angle_rad(&r0, &r1).to_degrees();
            let _ = world::set_engine_property(ctx, &mc.id, "CurrentAngle", json!(deg), None);
        }
        ConstraintKind::Prismatic { .. } => {
            let axis = normalize3(col0(&r0));
            let s = dot3(delta, axis);
            let _ = world::set_engine_property(ctx, &mc.id, "CurrentPosition", json!(s), None);
        }
    }
}

fn read_fallen_parts_destroy_height(ctx: &world::WorldRef, world_root_id: &str) -> Option<f64> {
    if let Ok(v) = world::get_property(ctx, world_root_id, "FallenPartsDestroyHeight") {
        return parse_number_json(&v).filter(|n| !n.is_nan());
    }
    let ws = ctx.borrow().services.get("Workspace").cloned();
    if let Some(ws_id) = ws {
        if let Ok(v) = world::get_property(ctx, &ws_id, "FallenPartsDestroyHeight") {
            return parse_number_json(&v).filter(|n| !n.is_nan());
        }
    }
    Some(DEFAULT_FALLEN_PARTS_DESTROY_HEIGHT)
}

fn read_surface_props(ctx: &world::WorldRef, id: &str) -> SurfaceProps {
    let raw = world::get_property(ctx, id, "CustomPhysicalProperties")
        .ok()
        .filter(|v| !v.is_null());
    if let Some(val) = raw {
        if let Some(arr) = val
            .get("$physical_properties")
            .unwrap_or(&val)
            .as_array()
            .filter(|a| a.len() >= 3)
        {
            let d = arr[0].as_f64().unwrap_or(0.7).clamp(0.0001, 100.0);
            let f = arr[1].as_f64().unwrap_or(0.3).clamp(0.0, 2.0);
            let e = arr[2].as_f64().unwrap_or(0.0).clamp(0.0, 1.0);
            let fw = arr
                .get(3)
                .and_then(Json::as_f64)
                .unwrap_or(1.0)
                .clamp(0.0, 100.0);
            let ew = arr
                .get(4)
                .and_then(Json::as_f64)
                .unwrap_or(1.0)
                .clamp(0.0, 100.0);
            return SurfaceProps {
                density: d,
                friction: f,
                elasticity: e,
                friction_weight: fw,
                elasticity_weight: ew,
                customized: true,
            };
        }
    }
    SurfaceProps::default()
}

#[inline]
fn combine_surface_props(a: SurfaceProps, b: SurfaceProps) -> (f64, f64) {
    let friction = match (a.customized, b.customized) {
        (true, true) => {
            let w = a.friction_weight + b.friction_weight;
            if w > 1.0e-6 {
                (a.friction * a.friction_weight + b.friction * b.friction_weight) / w
            } else {
                0.5 * (a.friction + b.friction)
            }
        }
        (true, false) => a.friction,
        (false, true) => b.friction,
        (false, false) => 0.3,
    };
    let elasticity = match (a.customized, b.customized) {
        (true, true) => {
            let w = a.elasticity_weight + b.elasticity_weight;
            if w > 1.0e-6 {
                (a.elasticity * a.elasticity_weight + b.elasticity * b.elasticity_weight) / w
            } else {
                0.5 * (a.elasticity + b.elasticity)
            }
        }
        (true, false) => a.elasticity,
        (false, true) => b.elasticity,
        (false, false) => 0.0,
    };
    (friction.clamp(0.0, 2.0), elasticity.clamp(0.0, 1.0))
}

#[allow(clippy::too_many_arguments)]
fn prepare_humanoid_controls(
    ctx: &world::WorldRef,
    hid: &str,
    ctrl: &mut HumanoidController,
    root_pos: [f64; 3],
    gravity: f64,
    dt: f64,
    grounded: bool,
    in_physics_state: bool,
) -> (Option<[f64; 2]>, Option<f64>, Option<bool>) {
    let health = read_number(ctx, hid, "Health").unwrap_or(100.0);
    let sit = read_bool(ctx, hid, "Sit").unwrap_or(false);
    let platform_stand = read_bool(ctx, hid, "PlatformStand").unwrap_or(false);
    if health <= 0.0 || sit || platform_stand || in_physics_state {
        return (None, None, None);
    }

    let walk_speed = read_number(ctx, hid, "WalkSpeed")
        .unwrap_or(DEFAULT_WALK_SPEED)
        .clamp(0.0, 10_000.0);

    let mut finished: Option<bool> = None;
    let walk_vel;

    if let Some(mut goal) = ctrl.move_to.take() {
        let world_goal = resolve_move_to_goal(ctx, &goal);
        if let Some(target) = world_goal {
            let dx = target[0] - root_pos[0];
            let dz = target[2] - root_pos[2];
            let dist = dx.hypot(dz);
            if dist <= MOVE_TO_ARRIVAL_RADIUS {
                finished = Some(true);
                walk_vel = Some([0.0, 0.0]);
            } else {
                goal.elapsed += dt;
                if goal.elapsed >= MOVE_TO_TIMEOUT_SECONDS {
                    finished = Some(false);
                    walk_vel = Some([0.0, 0.0]);
                } else {
                    let ux = dx / dist;
                    let uz = dz / dist;
                    let _ = world::set_engine_property(
                        ctx,
                        hid,
                        "MoveDirection",
                        json!({"$vector3": [ux, 0.0, uz]}),
                        None,
                    );
                    let _ = world::set_engine_property(
                        ctx,
                        hid,
                        "__HumanoidMoveInput",
                        json!([ux, 0.0, uz]),
                        None,
                    );
                    walk_vel = Some([ux * walk_speed, uz * walk_speed]);
                    ctrl.move_to = Some(goal);
                }
            }
        } else {
            goal.elapsed += dt;
            if goal.elapsed >= MOVE_TO_TIMEOUT_SECONDS {
                finished = Some(false);
            } else {
                ctrl.move_to = Some(goal);
            }
            walk_vel = Some([0.0, 0.0]);
        }
    } else {
        let input = read_humanoid_move_input(ctx, hid);
        walk_vel = Some([input[0] * walk_speed, input[2] * walk_speed]);
    }

    let jump_requested = read_bool(ctx, hid, "Jump").unwrap_or(false);
    let jump_enabled = read_humanoid_state_enabled(ctx, hid, 3);
    let jump_v = if jump_requested && grounded && jump_enabled {
        let use_power = read_bool(ctx, hid, "UseJumpPower").unwrap_or(true);
        let speed = if use_power {
            read_number(ctx, hid, "JumpPower")
                .unwrap_or(DEFAULT_JUMP_POWER)
                .clamp(0.0, 10_000.0)
        } else {
            let h_jump = read_number(ctx, hid, "JumpHeight")
                .unwrap_or(DEFAULT_JUMP_HEIGHT)
                .max(0.0);
            (2.0 * gravity * h_jump).sqrt()
        };
        (speed > 0.0).then_some(speed)
    } else {
        None
    };

    (walk_vel, jump_v, finished)
}

fn finalize_humanoid_step(
    lua: &Lua,
    ctx: &world::WorldRef,
    state_rc: &Rc<RefCell<LocalPhysicsState>>,
    asm: &SimulatedAssembly,
    hid: &str,
) -> mlua::Result<()> {
    // Check if character arrived within 1.5 studs during this step's integration!
    let mut arrived_after_step = false;
    {
        let mut st = state_rc.borrow_mut();
        if let Some(ctrl) = st.active_humanoids.get_mut(hid) {
            ctrl.grounded = asm.grounded;
            if let Some(ref goal) = ctrl.move_to {
                if let Some(target) = resolve_move_to_goal(ctx, goal) {
                    let dist = (target[0] - asm.pos[0]).hypot(target[2] - asm.pos[2]);
                    if dist <= MOVE_TO_ARRIVAL_RADIUS {
                        ctrl.move_to = None;
                        arrived_after_step = true;
                    }
                }
            }
        }
    }

    if arrived_after_step {
        world::set_engine_property(
            ctx,
            hid,
            "MoveDirection",
            json!({"$vector3": [0.0, 0.0, 0.0]}),
            None,
        )?;
        world::set_engine_property(ctx, hid, "__HumanoidMoveInput", json!([0.0, 0.0, 0.0]), None)?;
        world::set_engine_property(
            ctx,
            &asm.root_id,
            "AssemblyLinearVelocity",
            json!({"$vector3": [0.0, asm.lin_vel[1], 0.0]}),
            None,
        )?;
        signals::fire(
            lua,
            ctx,
            hid,
            "MoveToFinished",
            MultiValue::from_vec(vec![Value::Boolean(true)]),
        )?;
    }

    let cur_state = read_humanoid_state(ctx, hid);
    if !asm.humanoid_flying && !asm.humanoid_physics_state && cur_state != 15 {
        if asm.grounded {
            if !asm.was_grounded && matches!(cur_state, 3 | 5) {
                emit_humanoid_state_change(lua, ctx, hid, 7)?;
            }
            if read_humanoid_state(ctx, hid) != 8 {
                emit_humanoid_state_change(lua, ctx, hid, 8)?;
            }
            let horiz_speed = if arrived_after_step {
                0.0
            } else {
                asm.lin_vel[0].hypot(asm.lin_vel[2])
            };
            let prev_speed = state_rc
                .borrow()
                .active_humanoids
                .get(hid)
                .map_or(-1.0, |c| c.last_speed);
            if (horiz_speed - prev_speed).abs() > 1.0e-3 {
                if let Some(ctrl) = state_rc.borrow_mut().active_humanoids.get_mut(hid) {
                    ctrl.last_speed = horiz_speed;
                }
                world::set_engine_property(
                    ctx,
                    hid,
                    "__HumanoidRunningFeedback",
                    json!(horiz_speed),
                    None,
                )?;
                if signals::has_receivers(lua, ctx, hid, "Running")? {
                    signals::fire(
                        lua,
                        ctx,
                        hid,
                        "Running",
                        MultiValue::from_vec(vec![Value::Number(horiz_speed)]),
                    )?;
                }
            }
        } else if asm.lin_vel[1] <= 0.0 && cur_state != 5 {
            emit_humanoid_state_change(lua, ctx, hid, 5)?;
        }
    }

    // Sleep humanoid controller once grounded and idle with no active MoveTo/Move/Jump/Movers.
    let keep_awake = {
        let st = state_rc.borrow();
        let has_move_to = st
            .active_humanoids
            .get(hid)
            .is_some_and(|c| c.move_to.is_some());
        has_move_to
            || !asm.grounded
            || !asm.movers.is_empty()
            || asm.humanoid_flying
            || (!arrived_after_step
                && (asm.lin_vel[0].abs() > 1.0e-3
                    || asm.lin_vel[1].abs() > 1.0e-3
                    || asm.lin_vel[2].abs() > 1.0e-3))
            || humanoid_has_local_intent(ctx, hid)
    };
    if !keep_awake {
        let mut st = state_rc.borrow_mut();
        st.active_humanoids.remove(hid);
        st.active_roots.remove(&asm.root_id);
    }

    Ok(())
}

fn emit_humanoid_state_change(
    lua: &Lua,
    ctx: &world::WorldRef,
    hid: &str,
    next: i32,
) -> mlua::Result<()> {
    if !read_humanoid_state_enabled(ctx, hid, next) {
        return Ok(());
    }
    let old = humanoid_state::observed(ctx, hid)?.or(Some(8));
    world::set_engine_property(ctx, hid, "__HumanoidStateFeedback", json!(next), None)?;
    humanoid_state::emit(lua, ctx, hid, old, next)
}

fn process_touch_events(
    lua: &Lua,
    ctx: &world::WorldRef,
    state_rc: &Rc<RefCell<LocalPhysicsState>>,
    candidates: &[TouchCandidate],
    substep_contacts: &BTreeSet<(String, String)>,
    root_set: &HashSet<&str>,
) -> mlua::Result<()> {
    let mut new_overlaps = BTreeSet::<(String, String)>::new();
    let cand_by_id: HashMap<&str, &TouchCandidate> =
        candidates.iter().map(|c| (c.id.as_str(), c)).collect();

    // 1. Re-verify existing active touches first so separations always fire TouchEnded.
    let existing: Vec<(String, String)> = state_rc.borrow().active_touches.iter().cloned().collect();
    for (a, b) in &existing {
        if let (Some(ca), Some(cb)) = (cand_by_id.get(a.as_str()), cand_by_id.get(b.as_str())) {
            let same_asm = ca.assembly_idx.is_some() && ca.assembly_idx == cb.assembly_idx;
            if !same_asm && ca.bounds.overlaps(&cb.bounds, TOUCH_MARGIN) {
                new_overlaps.insert((a.clone(), b.clone()));
            }
        } else if root_set.contains(a.as_str())
            && root_set.contains(b.as_str())
            && read_bool(ctx, a, "CanTouch") != Some(false)
            && read_bool(ctx, b, "CanTouch") != Some(false)
        {
            if let (Some(ba), Some(bb)) = (part_world_aabb(ctx, a), part_world_aabb(ctx, b)) {
                if ba.overlaps(&bb, TOUCH_MARGIN) {
                    new_overlaps.insert((a.clone(), b.clone()));
                }
            }
        }
    }

    // 2. Check stepped assembly members against all touch candidates.
    for (i, ca) in candidates.iter().enumerate() {
        if ca.assembly_idx.is_none() {
            continue;
        }
        for (j, cb) in candidates.iter().enumerate() {
            if i == j {
                continue;
            }
            if cb.assembly_idx.is_some() && j < i {
                continue;
            }
            if ca.assembly_idx == cb.assembly_idx {
                continue;
            }
            if new_overlaps.len() >= MAX_ACTIVE_TOUCHES {
                break;
            }
            if ca.bounds.overlaps(&cb.bounds, TOUCH_MARGIN) {
                let pair = if ca.id < cb.id {
                    (ca.id.clone(), cb.id.clone())
                } else {
                    (cb.id.clone(), ca.id.clone())
                };
                new_overlaps.insert(pair);
            }
        }
    }

    let (began, ended) = {
        let mut st = state_rc.borrow_mut();
        let mut began: Vec<(String, String)> = new_overlaps
            .difference(&st.active_touches)
            .cloned()
            .collect();
        let mut ended: Vec<(String, String)> = st
            .active_touches
            .difference(&new_overlaps)
            .cloned()
            .collect();
        for pair in substep_contacts {
            if !st.active_touches.contains(pair) && !new_overlaps.contains(pair) {
                began.push(pair.clone());
                ended.push(pair.clone());
            }
        }
        st.active_touches = new_overlaps;
        (began, ended)
    };

    for (a, b) in began {
        fire_pair_touch(lua, ctx, &a, &b, "Touched")?;
    }
    for (a, b) in ended {
        fire_pair_touch(lua, ctx, &a, &b, "TouchEnded")?;
    }
    Ok(())
}

fn fire_pair_touch(
    lua: &Lua,
    ctx: &world::WorldRef,
    a: &str,
    b: &str,
    signal_name: &str,
) -> mlua::Result<()> {
    let live_a = ctx.borrow().nodes.is_live(a);
    let live_b = ctx.borrow().nodes.is_live(b);
    if !live_a || !live_b {
        return Ok(());
    }
    if signals::has_receivers(lua, ctx, a, signal_name)? {
        let inst_b = world::instance(lua, ctx, b)?;
        signals::fire(lua, ctx, a, signal_name, MultiValue::from_vec(vec![inst_b]))?;
    }
    if ctx.borrow().nodes.is_live(a)
        && ctx.borrow().nodes.is_live(b)
        && signals::has_receivers(lua, ctx, b, signal_name)?
    {
        let inst_a = world::instance(lua, ctx, a)?;
        signals::fire(lua, ctx, b, signal_name, MultiValue::from_vec(vec![inst_a]))?;
    }
    Ok(())
}

// --- Mover & Constraint Parsing ---

fn build_mover_spec(
    ctx: &world::WorldRef,
    id: &str,
    cls: &str,
    root_set: &HashSet<&str>,
) -> Option<(String, MoverSpec)> {
    if cls.starts_with("Body") {
        let part_id = ctx.borrow().nodes.live_parent(id)?;
        if !root_set.contains(part_id.as_str())
            || !world::is_a(ctx, &part_id, "BasePart")
            || world::is_a(ctx, &part_id, "Terrain")
        {
            return None;
        }
        let spec = match cls {
            "BodyVelocity" => {
                let velocity = read_vec3_prop(ctx, id, "Velocity").unwrap_or([0.0, 2.0, 0.0]);
                let max_force =
                    read_vec3_allow_inf(ctx, id, "MaxForce").unwrap_or([4000.0, 4000.0, 4000.0]);
                if max_force.iter().all(|f| *f <= 0.0) {
                    return None;
                }
                MoverSpec::BodyVelocity {
                    velocity,
                    max_force,
                }
            }
            "BodyPosition" => {
                let position = read_vec3_prop(ctx, id, "Position").unwrap_or([0.0, 50.0, 0.0]);
                let max_force =
                    read_vec3_allow_inf(ctx, id, "MaxForce").unwrap_or([4000.0, 4000.0, 4000.0]);
                if max_force.iter().all(|f| *f <= 0.0) {
                    return None;
                }
                let p = read_number(ctx, id, "P").unwrap_or(10_000.0);
                let d = read_number(ctx, id, "D").unwrap_or(1_250.0);
                MoverSpec::BodyPosition {
                    position,
                    max_force,
                    p,
                    d,
                }
            }
            "BodyGyro" => {
                let (_, target_rot) =
                    read_cframe_prop(ctx, id, "CFrame").unwrap_or(([0.0; 3], IDENTITY_ROT));
                let max_torque =
                    read_vec3_allow_inf(ctx, id, "MaxTorque").unwrap_or([400_000.0, 0.0, 400_000.0]);
                if max_torque.iter().all(|t| *t <= 0.0) {
                    return None;
                }
                let p = read_number(ctx, id, "P").unwrap_or(3_000.0);
                MoverSpec::BodyGyro {
                    target_rot,
                    max_torque,
                    p,
                }
            }
            "BodyForce" | "BodyThrust" => {
                let force = read_vec3_prop(ctx, id, "Force").unwrap_or([0.0, 1.0, 0.0]);
                if !non_zero_vec3(force) {
                    return None;
                }
                MoverSpec::BodyForce {
                    force,
                    object_space: cls == "BodyThrust",
                }
            }
            "BodyAngularVelocity" => {
                let ang_vel = read_vec3_prop(ctx, id, "AngularVelocity").unwrap_or([0.0, 2.0, 0.0]);
                let max_torque =
                    read_vec3_allow_inf(ctx, id, "MaxTorque").unwrap_or([4000.0, 4000.0, 4000.0]);
                if max_torque.iter().all(|t| *t <= 0.0) {
                    return None;
                }
                MoverSpec::BodyAngularVelocity {
                    ang_vel,
                    max_torque,
                }
            }
            _ => return None,
        };
        return Some((part_id, spec));
    }

    if read_bool(ctx, id, "Enabled") == Some(false) {
        return None;
    }
    let att0_id = read_ref(ctx, id, "Attachment0")?;
    let part0_id = resolve_attachment_part(ctx, &att0_id)?;
    if !root_set.contains(part0_id.as_str()) {
        return None;
    }
    let (att0_local_pos, att0_local_rot) = read_attachment_local_frame(ctx, &att0_id);
    let att1_id = read_ref(ctx, id, "Attachment1");

    let spec = match cls {
        "LinearVelocity" => {
            let mode = read_enum_val(ctx, id, "VelocityConstraintMode").unwrap_or(2);
            let vec_vel = read_vec3_prop(ctx, id, "VectorVelocity").unwrap_or([0.0; 3]);
            let line_dir = read_vec3_prop(ctx, id, "LineDirection").unwrap_or([1.0, 0.0, 0.0]);
            let line_vel = read_number(ctx, id, "LineVelocity").unwrap_or(0.0);
            let relative_to = read_enum_val(ctx, id, "RelativeTo").unwrap_or(2);
            let force_limits_enabled = read_bool(ctx, id, "ForceLimitsEnabled").unwrap_or(true);
            let force_limit_mode = read_enum_val(ctx, id, "ForceLimitMode").unwrap_or(0);
            let max_force = if force_limit_mode == 1 {
                read_vec3_allow_inf(ctx, id, "MaxAxesForce").unwrap_or([1000.0; 3])
            } else {
                let mf = read_number_allow_inf(ctx, id, "MaxForce").unwrap_or(1000.0);
                [mf, mf, mf]
            };
            if force_limits_enabled && max_force.iter().all(|f| *f <= 0.0) {
                return None;
            }
            let att1_world_rot = att1_id
                .as_deref()
                .and_then(|aid| read_attachment_world_frame(ctx, aid).map(|(_, r)| r));
            MoverSpec::LinearVelocity {
                mode,
                vec_vel,
                line_dir,
                line_vel,
                relative_to,
                att0_local_rot,
                att1_world_rot,
                force_limits_enabled,
                max_force,
            }
        }
        "VectorForce" => {
            let force = read_vec3_prop(ctx, id, "Force")?;
            if !non_zero_vec3(force) {
                return None;
            }
            let relative_to = read_enum_val(ctx, id, "RelativeTo")?;
            let att1_world_rot = att1_id
                .as_deref()
                .and_then(|aid| read_attachment_world_frame(ctx, aid).map(|(_, r)| r));
            MoverSpec::VectorForce {
                force,
                relative_to,
                att0_local_rot,
                att1_world_rot,
            }
        }
        "AlignPosition" => {
            let mode = read_enum_val(
                ctx,
                id,
                "Mode",
            )
            .unwrap_or(if att1_id.is_some() { 1 } else { 0 });
            if mode == 1 && att1_id.is_none() {
                // Allow Position fallback if script authored Position directly without changing Mode!
                let authored_pos = ctx
                    .borrow()
                    .nodes
                    .get(id)
                    .is_some_and(|n| n.local_overrides.contains_key("Position"));
                if !authored_pos {
                    return None;
                }
            }
            let target_pos = read_vec3_prop(ctx, id, "Position").unwrap_or([0.0; 3]);
            let responsiveness = read_number(ctx, id, "Responsiveness").unwrap_or(10.0);
            let max_velocity =
                read_number_allow_inf(ctx, id, "MaxVelocity").unwrap_or(f64::INFINITY);
            let max_force = read_number_allow_inf(ctx, id, "MaxForce").unwrap_or(10_000.0);
            let rigidity = read_bool(ctx, id, "RigidityEnabled").unwrap_or(false);
            if !rigidity && max_force <= 0.0 {
                return None;
            }
            let eff_mode = if att1_id.is_some() && mode == 1 { 1 } else { 0 };
            MoverSpec::AlignPosition {
                mode: eff_mode,
                target_pos,
                att1_id,
                att0_local_pos,
                responsiveness,
                max_velocity,
                max_force,
                rigidity,
            }
        }
        "AlignOrientation" => {
            let mode = read_enum_val(
                ctx,
                id,
                "Mode",
            )
            .unwrap_or(if att1_id.is_some() { 1 } else { 0 });
            if mode == 1 && att1_id.is_none() {
                let authored_cf = ctx
                    .borrow()
                    .nodes
                    .get(id)
                    .is_some_and(|n| n.local_overrides.contains_key("CFrame"));
                if !authored_cf {
                    return None;
                }
            }
            let (_, target_rot) =
                read_cframe_prop(ctx, id, "CFrame").unwrap_or(([0.0; 3], IDENTITY_ROT));
            let responsiveness = read_number(ctx, id, "Responsiveness").unwrap_or(10.0);
            let max_ang_vel =
                read_number_allow_inf(ctx, id, "MaxAngularVelocity").unwrap_or(f64::INFINITY);
            let max_torque = read_number_allow_inf(ctx, id, "MaxTorque").unwrap_or(10_000.0);
            let rigidity = read_bool(ctx, id, "RigidityEnabled").unwrap_or(false);
            if !rigidity && max_torque <= 0.0 {
                return None;
            }
            let eff_mode = if att1_id.is_some() && mode == 1 { 1 } else { 0 };
            MoverSpec::AlignOrientation {
                mode: eff_mode,
                target_rot,
                att1_id,
                att0_local_rot,
                responsiveness,
                max_ang_vel,
                rigidity,
            }
        }
        "AngularVelocity" => {
            let ang_vel = read_vec3_prop(ctx, id, "AngularVelocity").unwrap_or([0.0; 3]);
            let relative_to = read_enum_val(ctx, id, "RelativeTo").unwrap_or(2);
            let max_torque = read_number_allow_inf(ctx, id, "MaxTorque").unwrap_or(0.0);
            if max_torque <= 0.0 {
                return None;
            }
            MoverSpec::AngularVelocity {
                ang_vel,
                relative_to,
                att0_local_rot,
                max_torque,
            }
        }
        "Torque" => {
            let torque = read_vec3_prop(ctx, id, "Torque").unwrap_or([0.0; 3]);
            if !non_zero_vec3(torque) {
                return None;
            }
            let relative_to = read_enum_val(ctx, id, "RelativeTo").unwrap_or(0);
            MoverSpec::Torque {
                torque,
                relative_to,
                att0_local_rot,
            }
        }
        _ => return None,
    };

    Some((part0_id, spec))
}

fn resolve_actuator_basis(
    relative_to: i64,
    part0_rot: &[f64; 9],
    att0_local_rot: &[f64; 9],
    att1_world_rot: Option<&[f64; 9]>,
) -> [f64; 9] {
    match relative_to {
        0 => mul_mat(part0_rot, att0_local_rot),
        1 => att1_world_rot.copied().unwrap_or(IDENTITY_ROT),
        _ => IDENTITY_ROT,
    }
}

// --- World & Geometry Helpers ---

fn collect_world_root_descendants(ctx: &world::WorldRef, world_root_id: &str) -> Vec<String> {
    let w = ctx.borrow();
    let mut membership: HashMap<&str, bool> = HashMap::new();
    membership.insert(world_root_id, true);
    let mut out = Vec::new();

    for id in w.header_order() {
        if id == world_root_id || !w.nodes.is_live(id) {
            continue;
        }
        let mut chain: [&str; 16] = [""; 16];
        let mut depth = 0usize;
        let mut cur = id;
        let mut in_root = false;
        for _ in 0..64 {
            if let Some(&known) = membership.get(cur) {
                in_root = known;
                break;
            }
            if depth < chain.len() {
                chain[depth] = cur;
                depth += 1;
            }
            let Some(parent_cow) = w.nodes.live_parent_str(cur) else {
                break;
            };
            match parent_cow {
                std::borrow::Cow::Borrowed(p) => {
                    if p == world_root_id {
                        in_root = true;
                        break;
                    }
                    cur = p;
                }
                std::borrow::Cow::Owned(ref p) => {
                    in_root = is_descendant_slow(&w, p, world_root_id);
                    break;
                }
            }
        }
        for cached in &chain[..depth] {
            membership.insert(cached, in_root);
        }
        if in_root {
            out.push(id.to_owned());
        }
    }
    out
}

fn is_descendant_slow(w: &world::World, start: &str, ancestor: &str) -> bool {
    if start == ancestor {
        return true;
    }
    let mut cur = Some(start.to_owned());
    for _ in 0..64 {
        let Some(id) = cur else { return false };
        if id == ancestor {
            return true;
        }
        cur = w.nodes.live_parent(&id);
    }
    false
}

fn model_ancestor(ctx: &world::WorldRef, id: &str, stop_at: &str) -> Option<String> {
    let w = ctx.borrow();
    let mut cur = w.nodes.live_parent(id);
    let mut top_model = None;
    for _ in 0..32 {
        let Some(cid) = cur else { break };
        if cid == stop_at {
            break;
        }
        if w.nodes.class_name(&cid) == Some("Model") {
            top_model = Some(cid.clone());
        }
        cur = w.nodes.live_parent(&cid);
    }
    top_model
}

fn choose_assembly_root(ctx: &world::WorldRef, members: &[String]) -> String {
    let mut best_id = members[0].clone();
    let mut best_score = (i64::MIN, -1.0f64);
    for id in members {
        let prio = read_number(ctx, id, "RootPriority").unwrap_or(0.0) as i64;
        let vol = read_part_size(ctx, id)
            .map(|s| s[0] * s[1] * s[2])
            .unwrap_or(0.0);
        let score = (prio, vol);
        if score > best_score {
            best_score = score;
            best_id = id.clone();
        }
    }
    best_id
}

fn estimate_part_mass(ctx: &world::WorldRef, id: &str, size: [f64; 3]) -> f64 {
    if let Some(m) = read_number(ctx, id, "Mass").filter(|m| *m > 0.0) {
        return m;
    }
    let density = read_surface_props(ctx, id).density;
    (size[0] * size[1] * size[2] * density).max(0.1)
}

fn compute_humanoid_foot_clearance(ctx: &world::WorldRef, hid: &str, char_id: &str) -> f64 {
    let hip = read_number(ctx, hid, "HipHeight")
        .unwrap_or(0.0)
        .max(0.0);
    let rig = read_enum_val(ctx, hid, "RigType");
    let mut leg_h = 0.0;
    if rig == Some(0) || hip == 0.0 {
        for child in world::children(ctx, char_id) {
            if ctx.borrow().nodes.name_matches(&child, "Left Leg") {
                if let Some(sz) = read_part_size(ctx, &child) {
                    leg_h = sz[1];
                    break;
                }
            }
        }
    }
    hip + leg_h
}

fn check_standing_on_ground(
    pos: [f64; 3],
    ext: [f64; 3],
    foot_clearance: f64,
    exclude_char: Option<&str>,
    colliders: &[StaticCollider],
) -> bool {
    let foot = pos[1] - ext[1] - foot_clearance;
    colliders.iter().any(|col| {
        if exclude_char.is_some() && col.character_ancestor.as_deref() == exclude_char {
            return false;
        }
        let b = &col.bounds;
        pos[0] + ext[0] > b.min[0]
            && pos[0] - ext[0] < b.max[0]
            && pos[2] + ext[2] > b.min[2]
            && pos[2] - ext[2] < b.max[2]
            && (foot - b.max[1]).abs() <= 0.25
    })
}

fn resolve_move_to_goal(ctx: &world::WorldRef, goal: &MoveToGoal) -> Option<[f64; 3]> {
    let Some(ref part_id) = goal.part_id else {
        return Some(goal.point);
    };
    if !ctx.borrow().nodes.is_live(part_id) {
        return None;
    }
    let (p, r) = read_part_frame(ctx, part_id)?;
    let offset = mul_mat_vec(&r, goal.point);
    Some([p[0] + offset[0], p[1] + offset[1], p[2] + offset[2]])
}

fn read_humanoid_move_input(ctx: &world::WorldRef, hid: &str) -> [f64; 3] {
    if let Ok(v) = world::get_property(ctx, hid, "__HumanoidMoveInput") {
        if let Some(raw) = parse_vec3_any(Some(&v)) {
            return crate::movement_math::horizontal_input(raw);
        }
    }
    if let Some(dir) = read_vec3_prop(ctx, hid, "MoveDirection") {
        return crate::movement_math::horizontal_input(dir);
    }
    [0.0; 3]
}

fn read_humanoid_state(ctx: &world::WorldRef, hid: &str) -> i32 {
    humanoid_state::observed(ctx, hid)
        .ok()
        .flatten()
        .unwrap_or(8)
}

fn read_humanoid_state_enabled(ctx: &world::WorldRef, hid: &str, state_val: i32) -> bool {
    let key = format!("__HumanoidStateEnabled_{state_val}");
    ctx.borrow()
        .nodes
        .get(hid)
        .and_then(|n| n.local_overrides.get(&key))
        .and_then(Json::as_bool)
        .unwrap_or(true)
}

fn read_gravity(ctx: &world::WorldRef, world_root_id: &str) -> f64 {
    if let Some(g) = read_number(ctx, world_root_id, "Gravity") {
        return g.clamp(0.0, 1_000_000.0);
    }
    let ws = ctx.borrow().services.get("Workspace").cloned();
    if let Some(ws) = ws {
        if let Some(g) = read_number(ctx, &ws, "Gravity") {
            return g.clamp(0.0, 1_000_000.0);
        }
    }
    DEFAULT_GRAVITY
}

fn read_terrain_bounds(ctx: &world::WorldRef, id: &str) -> Option<Aabb3> {
    let explicit_size = {
        let w = ctx.borrow();
        w.nodes.get(id).and_then(|n| {
            n.local_overrides
                .get("Size")
                .or_else(|| n.properties.get("Size"))
                .and_then(|v| parse_vec3_any(Some(v)))
        })
    };
    if let Some(size) = explicit_size.filter(|s| s[0] > 0.0 && s[1] > 0.0 && s[2] > 0.0) {
        let (pos, rot) = read_part_frame(ctx, id).unwrap_or(([0.0; 3], IDENTITY_ROT));
        let half = [size[0] * 0.5, size[1] * 0.5, size[2] * 0.5];
        return Some(Aabb3::from_center_extents(pos, world_extents(&rot, half)));
    }
    Some(Aabb3 {
        min: [-2048.0, -512.0, -2048.0],
        max: [2048.0, 0.0, 2048.0],
    })
}

fn part_world_aabb(ctx: &world::WorldRef, id: &str) -> Option<Aabb3> {
    let (pos, rot) = read_part_frame(ctx, id)?;
    let size = read_part_size(ctx, id)?;
    let half = [size[0] * 0.5, size[1] * 0.5, size[2] * 0.5];
    Some(Aabb3::from_center_extents(pos, world_extents(&rot, half)))
}

fn read_attachment_local_frame(ctx: &world::WorldRef, att_id: &str) -> ([f64; 3], [f64; 9]) {
    if let Some((p, r)) = read_cframe_prop(ctx, att_id, "CFrame") {
        return (p, r);
    }
    let p = read_vec3_prop(ctx, att_id, "Position").unwrap_or([0.0; 3]);
    (p, IDENTITY_ROT)
}

fn read_attachment_world_frame(ctx: &world::WorldRef, att_id: &str) -> Option<([f64; 3], [f64; 9])> {
    let part_id = resolve_attachment_part(ctx, att_id)?;
    let (pp, pr) = read_part_frame(ctx, &part_id)?;
    let (lp, lr) = read_attachment_local_frame(ctx, att_id);
    Some(compose_frame(pp, pr, lp, lr))
}

fn read_bool(ctx: &world::WorldRef, id: &str, key: &str) -> Option<bool> {
    world::get_property(ctx, id, key)
        .ok()
        .and_then(|v| v.as_bool())
        .or_else(|| {
            let w = ctx.borrow();
            if w.nodes.server_owned(id) == Some(true) {
                return None;
            }
            let cls = w.nodes.class_name(id)?.to_owned();
            drop(w);
            world::constructor_default(&cls, key)
                .ok()
                .and_then(|(v, _)| v.as_bool())
        })
}

fn read_number(ctx: &world::WorldRef, id: &str, key: &str) -> Option<f64> {
    world::get_property(ctx, id, key)
        .ok()
        .and_then(|v| parse_number_json(&v))
        .filter(|n| n.is_finite())
}

fn read_number_allow_inf(ctx: &world::WorldRef, id: &str, key: &str) -> Option<f64> {
    world::get_property(ctx, id, key)
        .ok()
        .and_then(|v| parse_number_json(&v))
        .filter(|n| !n.is_nan())
        .or_else(|| {
            let w = ctx.borrow();
            if w.nodes.server_owned(id) == Some(true) {
                return None;
            }
            let cls = w.nodes.class_name(id)?.to_owned();
            drop(w);
            world::constructor_default(&cls, key)
                .ok()
                .and_then(|(v, _)| parse_number_json(&v))
                .filter(|n| !n.is_nan())
        })
}

fn read_ref(ctx: &world::WorldRef, id: &str, key: &str) -> Option<String> {
    world::get_property(ctx, id, key)
        .ok()
        .and_then(|v| v.get("$ref").and_then(Json::as_str).map(str::to_owned))
}

fn read_enum_val(ctx: &world::WorldRef, id: &str, key: &str) -> Option<i64> {
    let v = world::get_property(ctx, id, key).ok().or_else(|| {
        let w = ctx.borrow();
        if w.nodes.server_owned(id) == Some(true) {
            return None;
        }
        let cls = w.nodes.class_name(id)?.to_owned();
        drop(w);
        joint_graph::local_mode_default(&cls, key).or_else(|| {
            world::constructor_default(&cls, key)
                .ok()
                .map(|(val, _)| val)
        })
    })?;
    v.get("$enum")
        .and_then(|e| e.get("value"))
        .or(Some(&v))
        .and_then(Json::as_i64)
}

fn read_vec3_prop(ctx: &world::WorldRef, id: &str, key: &str) -> Option<[f64; 3]> {
    world::get_property(ctx, id, key)
        .ok()
        .and_then(|v| parse_vec3_any(Some(&v)))
        .or_else(|| {
            let w = ctx.borrow();
            if w.nodes.server_owned(id) == Some(true) {
                return None;
            }
            let cls = w.nodes.class_name(id)?.to_owned();
            drop(w);
            world::constructor_default(&cls, key)
                .ok()
                .and_then(|(v, _)| parse_vec3_any(Some(&v)))
        })
}

fn read_vec3_allow_inf(ctx: &world::WorldRef, id: &str, key: &str) -> Option<[f64; 3]> {
    world::get_property(ctx, id, key)
        .ok()
        .and_then(|v| parse_vec3_inf(Some(&v)))
        .or_else(|| {
            let w = ctx.borrow();
            if w.nodes.server_owned(id) == Some(true) {
                return None;
            }
            let cls = w.nodes.class_name(id)?.to_owned();
            drop(w);
            world::constructor_default(&cls, key)
                .ok()
                .and_then(|(v, _)| parse_vec3_inf(Some(&v)))
        })
}

fn read_part_size(ctx: &world::WorldRef, id: &str) -> Option<[f64; 3]> {
    read_vec3_prop(ctx, id, "Size")
        .or_else(|| read_vec3_prop(ctx, id, "size"))
        .filter(|s| s.iter().all(|c| c.is_finite() && *c >= 0.0))
}

fn read_part_frame(ctx: &world::WorldRef, id: &str) -> Option<([f64; 3], [f64; 9])> {
    if let Some(cf) = read_cframe_prop(ctx, id, "CFrame") {
        return Some(cf);
    }
    let pos = read_vec3_prop(ctx, id, "Position")?;
    Some((pos, IDENTITY_ROT))
}

fn read_cframe_prop(ctx: &world::WorldRef, id: &str, key: &str) -> Option<([f64; 3], [f64; 9])> {
    let val = world::get_property(ctx, id, key).ok()?;
    parse_cframe_json(&val)
}

fn parse_number_json(v: &Json) -> Option<f64> {
    if let Some(n) = v.as_f64() {
        return Some(n);
    }
    if let Some(tag) = v.get("$number").and_then(Json::as_str) {
        return match tag {
            "inf" => Some(f64::INFINITY),
            "-inf" => Some(f64::NEG_INFINITY),
            _ => None,
        };
    }
    None
}

fn parse_vec3_any(v: Option<&Json>) -> Option<[f64; 3]> {
    let v = v?;
    let arr = v.get("$vector3").unwrap_or(v).as_array()?;
    if arr.len() != 3 {
        return None;
    }
    let mut out = [0.0; 3];
    for (dst, item) in out.iter_mut().zip(arr) {
        *dst = parse_number_json(item).filter(|n| n.is_finite())?;
    }
    Some(out)
}

fn parse_vec3_inf(v: Option<&Json>) -> Option<[f64; 3]> {
    let v = v?;
    let arr = v.get("$vector3").unwrap_or(v).as_array()?;
    if arr.len() != 3 {
        return None;
    }
    let mut out = [0.0; 3];
    for (dst, item) in out.iter_mut().zip(arr) {
        *dst = parse_number_json(item).filter(|n| !n.is_nan())?;
    }
    Some(out)
}

fn parse_cframe_json(v: &Json) -> Option<([f64; 3], [f64; 9])> {
    let raw = v.get("$cframe").unwrap_or(v);
    let pos = parse_vec3_any(raw.get("position"))?;
    if let Some(rot_arr) = raw.get("rotation").and_then(Json::as_array) {
        if rot_arr.len() != 9 {
            return None;
        }
        let mut rot = [0.0; 9];
        for (dst, item) in rot.iter_mut().zip(rot_arr) {
            *dst = item.as_f64().filter(|n| n.is_finite())?;
        }
        return Some((pos, rot));
    }
    if let Some(rot_id) = raw.get("rotation_id").and_then(Json::as_u64) {
        if let Ok(id_u8) = u8::try_from(rot_id) {
            if let Some(rot) = orient_id_matrix(id_u8) {
                return Some((pos, rot));
            }
        }
        return Some((pos, IDENTITY_ROT));
    }
    Some((pos, IDENTITY_ROT))
}

fn orient_id_matrix(selector: u8) -> Option<[f64; 9]> {
    if !(1..=36).contains(&selector) {
        return None;
    }
    let code = usize::from(selector - 1);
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
    if dot3(first, second) != 0.0 {
        return None;
    }
    let third = cross3(first, second);
    Some([
        first[0], second[0], third[0], first[1], second[1], third[1], first[2], second[2],
        third[2],
    ])
}

// --- Linear Algebra & Pose Serialization ---

#[inline]
fn non_zero_vec3(v: [f64; 3]) -> bool {
    v[0].abs() > 1.0e-6 || v[1].abs() > 1.0e-6 || v[2].abs() > 1.0e-6
}

#[inline]
fn add3(a: [f64; 3], b: [f64; 3]) -> [f64; 3] {
    [a[0] + b[0], a[1] + b[1], a[2] + b[2]]
}

#[inline]
fn sub3(a: [f64; 3], b: [f64; 3]) -> [f64; 3] {
    [a[0] - b[0], a[1] - b[1], a[2] - b[2]]
}

#[inline]
fn scale3(v: [f64; 3], s: f64) -> [f64; 3] {
    [v[0] * s, v[1] * s, v[2] * s]
}

#[inline]
fn len3(v: [f64; 3]) -> f64 {
    (v[0] * v[0] + v[1] * v[1] + v[2] * v[2]).sqrt()
}

#[inline]
fn dot3(a: [f64; 3], b: [f64; 3]) -> f64 {
    a[0] * b[0] + a[1] * b[1] + a[2] * b[2]
}

#[inline]
fn col0(r: &[f64; 9]) -> [f64; 3] {
    [r[0], r[3], r[6]]
}

#[inline]
fn col1(r: &[f64; 9]) -> [f64; 3] {
    [r[1], r[4], r[7]]
}

#[inline]
fn hinge_angle_rad(r0: &[f64; 9], r1: &[f64; 9]) -> f64 {
    let x0 = normalize3(col0(r0));
    let y0 = normalize3(col1(r0));
    let z0 = cross3(x0, y0);
    let y1 = col1(r1);
    let s = dot3(y1, z0);
    let c = dot3(y1, y0);
    if s.abs() < 1.0e-12 && c.abs() < 1.0e-12 {
        0.0
    } else {
        s.atan2(c)
    }
}

#[inline]
fn wrap_pi(angle: f64) -> f64 {
    if !angle.is_finite() {
        return 0.0;
    }
    let two_pi = std::f64::consts::TAU;
    let mut a = (angle + std::f64::consts::PI).rem_euclid(two_pi) - std::f64::consts::PI;
    if a <= -std::f64::consts::PI {
        a += two_pi;
    }
    a
}

#[inline]
fn cross3(a: [f64; 3], b: [f64; 3]) -> [f64; 3] {
    [
        a[1] * b[2] - a[2] * b[1],
        a[2] * b[0] - a[0] * b[2],
        a[0] * b[1] - a[1] * b[0],
    ]
}

#[inline]
fn normalize3(v: [f64; 3]) -> [f64; 3] {
    let len = (v[0] * v[0] + v[1] * v[1] + v[2] * v[2]).sqrt();
    if len > 1.0e-12 && len.is_finite() {
        [v[0] / len, v[1] / len, v[2] / len]
    } else {
        [0.0; 3]
    }
}

#[inline]
fn mul_mat_vec(r: &[f64; 9], v: [f64; 3]) -> [f64; 3] {
    [
        r[0] * v[0] + r[1] * v[1] + r[2] * v[2],
        r[3] * v[0] + r[4] * v[1] + r[5] * v[2],
        r[6] * v[0] + r[7] * v[1] + r[8] * v[2],
    ]
}

#[inline]
fn mul_mat(a: &[f64; 9], b: &[f64; 9]) -> [f64; 9] {
    let mut out = [0.0; 9];
    for i in 0..3 {
        for j in 0..3 {
            out[i * 3 + j] =
                a[i * 3] * b[j] + a[i * 3 + 1] * b[3 + j] + a[i * 3 + 2] * b[6 + j];
        }
    }
    out
}

#[inline]
fn transpose_mat(r: &[f64; 9]) -> [f64; 9] {
    [r[0], r[3], r[6], r[1], r[4], r[7], r[2], r[5], r[8]]
}

#[inline]
fn compose_frame(
    ap: [f64; 3],
    ar: [f64; 9],
    bp: [f64; 3],
    br: [f64; 9],
) -> ([f64; 3], [f64; 9]) {
    let off = mul_mat_vec(&ar, bp);
    (
        [ap[0] + off[0], ap[1] + off[1], ap[2] + off[2]],
        orthonormalize(mul_mat(&ar, &br)),
    )
}

#[inline]
fn invert_frame(p: [f64; 3], r: [f64; 9]) -> ([f64; 3], [f64; 9]) {
    let rt = transpose_mat(&r);
    let neg_p = mul_mat_vec(&rt, [-p[0], -p[1], -p[2]]);
    (neg_p, rt)
}

#[inline]
fn world_extents(r: &[f64; 9], half: [f64; 3]) -> [f64; 3] {
    [
        r[0].abs() * half[0] + r[1].abs() * half[1] + r[2].abs() * half[2],
        r[3].abs() * half[0] + r[4].abs() * half[1] + r[5].abs() * half[2],
        r[6].abs() * half[0] + r[7].abs() * half[1] + r[8].abs() * half[2],
    ]
}

fn orthonormalize(r: [f64; 9]) -> [f64; 9] {
    let mut c0 = normalize3([r[0], r[3], r[6]]);
    if c0 == [0.0; 3] {
        return IDENTITY_ROT;
    }
    let raw_c1 = [r[1], r[4], r[7]];
    let proj = dot3(c0, raw_c1);
    let mut c1 = normalize3([
        raw_c1[0] - proj * c0[0],
        raw_c1[1] - proj * c0[1],
        raw_c1[2] - proj * c0[2],
    ]);
    if c1 == [0.0; 3] {
        let fallback = if c0[0].abs() < 0.9 {
            [1.0, 0.0, 0.0]
        } else {
            [0.0, 1.0, 0.0]
        };
        c1 = normalize3(cross3(c0, fallback));
        if c1 == [0.0; 3] {
            c0 = [1.0, 0.0, 0.0];
            c1 = [0.0, 1.0, 0.0];
        }
    }
    let c2 = cross3(c0, c1);
    [
        c0[0], c1[0], c2[0], c0[1], c1[1], c2[1], c0[2], c1[2], c2[2],
    ]
}

fn axis_angle_matrix(axis: [f64; 3], angle: f64) -> [f64; 9] {
    let (s, c) = angle.sin_cos();
    let t = 1.0 - c;
    let [x, y, z] = axis;
    [
        t * x * x + c,
        t * x * y - s * z,
        t * x * z + s * y,
        t * x * y + s * z,
        t * y * y + c,
        t * y * z - s * x,
        t * x * z - s * y,
        t * y * z + s * x,
        t * z * z + c,
    ]
}

fn slerp_orthonormal(
    cur: [f64; 9],
    target: [f64; 9],
    alpha: f64,
    max_angle: Option<f64>,
) -> [f64; 9] {
    let rel = mul_mat(&target, &transpose_mat(&cur));
    let trace = rel[0] + rel[4] + rel[8];
    let cos_theta = ((trace - 1.0) * 0.5).clamp(-1.0, 1.0);
    let theta = cos_theta.acos();
    if theta < 1.0e-6 {
        return orthonormalize(target);
    }
    let mut step = theta * alpha.clamp(0.0, 1.0);
    if let Some(limit) = max_angle {
        step = step.min(limit);
    }
    let axis = normalize3([rel[7] - rel[5], rel[2] - rel[6], rel[3] - rel[1]]);
    if axis == [0.0; 3] {
        return orthonormalize(cur);
    }
    let delta = axis_angle_matrix(axis, step);
    orthonormalize(mul_mat(&delta, &cur))
}

fn euler_angles_deg(rotation: [f64; 9], yxz: bool) -> [f64; 3] {
    let (x, y, z) = if yxz {
        let x = (-rotation[5]).clamp(-1.0, 1.0).asin();
        if x.cos().abs() > 1.0e-7 {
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
        if y.cos().abs() > 1.0e-7 {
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

fn encode_part_pose(pos: [f64; 3], rot: [f64; 9]) -> [(&'static str, Json); 4] {
    let cf = CFrameValue::new(pos, rot);
    [
        (
            "CFrame",
            json!({"$cframe": {"position": cf.position, "rotation": cf.rotation}}),
        ),
        ("Position", json!({"$vector3": cf.position})),
        (
            "Orientation",
            json!({"$vector3": euler_angles_deg(cf.rotation, true)}),
        ),
        (
            "Rotation",
            json!({"$vector3": euler_angles_deg(cf.rotation, false)}),
        ),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rust_host::{frame_phases, scheduler};
    use std::time::{Duration, Instant};

    fn setup_world(extra_nodes: Vec<Json>) -> (Lua, world::WorldRef, scheduler::SchedulerRef) {
        let mut nodes = vec![
            json!({"id":"game","class_name":"DataModel","name":"game"}),
            json!({"id":"ws","class_name":"Workspace","name":"Workspace","parent":"game","properties":{"Gravity":196.2}}),
            json!({"id":"run","class_name":"RunService","name":"RunService","parent":"game"}),
            json!({"id":"players","class_name":"Players","name":"Players","parent":"game"}),
            json!({
                "id":"floor","class_name":"Part","name":"Baseplate","parent":"ws",
                "properties":{
                    "Anchored":true,"CanCollide":true,"CanTouch":true,
                    "Size":{"$vector3":[512.0,4.0,512.0]},
                    "Position":{"$vector3":[0.0,-2.0,0.0]},
                    "CFrame":{"$cframe":{"position":[0.0,-2.0,0.0],"rotation":[1,0,0,0,1,0,0,0,1]}}
                }
            }),
        ];
        nodes.extend(extra_nodes);
        let snapshot = json!({
            "version": 1,
            "sequence": 0,
            "services": {"Workspace": "ws", "RunService": "run", "Players": "players"},
            "nodes": nodes
        });
        let lua = Lua::new();
        let sched = Rc::new(RefCell::new(scheduler::Scheduler::new()));
        scheduler::install(&lua, &sched).unwrap();
        let ctx = Rc::new(RefCell::new(
            world::World::from_snapshot(&snapshot, None).unwrap(),
        ));
        crate::rust_host::install_bindings(&lua, &ctx).unwrap();
        frame_phases::install_world(&ctx);
        (lua, ctx, sched)
    }

    fn pump_frames(
        lua: &Lua,
        ctx: &world::WorldRef,
        sched: &scheduler::SchedulerRef,
        n: usize,
        dt: f64,
    ) {
        let started = Instant::now();
        for _ in 0..n {
            let report =
                frame_phases::step(lua, ctx, sched, started, dt, Duration::from_millis(20))
                    .unwrap();
            assert!(report.errors.is_empty(), "frame errors: {:?}", report.errors);
        }
    }

    #[test]
    fn passive_unanchored_parts_stay_stationary_until_physics_enabled_or_stepped() {
        let (lua, ctx, sched) = setup_world(vec![json!({
            "id":"box","class_name":"Part","name":"PassiveBox","parent":"ws",
            "properties":{
                "Anchored":false,"CanCollide":true,"Size":{"$vector3":[2.0,2.0,2.0]},
                "Position":{"$vector3":[0.0,15.0,0.0]},
                "CFrame":{"$cframe":{"position":[0.0,15.0,0.0],"rotation":[1,0,0,0,1,0,0,0,1]}},
                "AssemblyLinearVelocity":{"$vector3":[0.0,0.0,0.0]},
                "AssemblyAngularVelocity":{"$vector3":[0.0,0.0,0.0]}
            }
        })]);

        lua.load(
            r#"
            assert(isexecutorclosure(setphysicsenabled))
            assert(isexecutorclosure(isphysicsenabled))
            assert(isexecutorclosure(stepphysics))
            assert(getrenv().setphysicsenabled == nil)
            assert(getrenv().isphysicsenabled == nil)
            assert(getrenv().stepphysics == nil)
            assert(isphysicsenabled() == false)
        "#,
        )
        .exec()
        .unwrap();

        // Pumping frames without physics enabled leaves passive unanchored parts untouched.
        pump_frames(&lua, &ctx, &sched, 20, 1.0 / 60.0);
        let y_before: f64 = lua.load("return workspace.PassiveBox.Position.Y").eval().unwrap();
        assert!((y_before - 15.0).abs() < 1e-6);

        // Explicit Workspace:StepPhysics steps unanchored parts under Workspace.Gravity and lands on Baseplate.
        lua.load("workspace:StepPhysics(1.0)").exec().unwrap();
        let y_after: f64 = lua.load("return workspace.PassiveBox.Position.Y").eval().unwrap();
        assert!(
            (y_after - 1.0).abs() < 1e-3,
            "expected box of height 2 to rest at Y=1 on Baseplate top Y=0, got {y_after}"
        );

        // Enabling setphysicsenabled(true) makes newly placed unanchored parts fall automatically on frames.
        lua.load(
            r#"
            setphysicsenabled(true)
            assert(isphysicsenabled() == true)
            local p = Instance.new("Part")
            p.Name = "FallingBall"
            p.Anchored = false
            p.Size = Vector3.new(2, 2, 2)
            p.CFrame = CFrame.new(5, 12, 0)
            p.Parent = workspace
        "#,
        )
        .exec()
        .unwrap();
        pump_frames(&lua, &ctx, &sched, 45, 1.0 / 60.0);
        let y_landed: f64 = lua.load("return workspace.FallingBall.Position.Y").eval().unwrap();
        assert!((y_landed - 1.0).abs() < 1e-3, "got {y_landed}");
    }

    #[test]
    fn legacy_body_movers_and_modern_constraints_drive_unanchored_assemblies() {
        let (lua, ctx, sched) = setup_world(vec![]);
        lua.load(
            r#"
            -- 1. BodyVelocity + welded follower part
            local root = Instance.new("Part")
            root.Name = "FlyRoot"
            root.Anchored = false
            root.Size = Vector3.new(2, 2, 2)
            root.CFrame = CFrame.new(0, 10, 0)
            root.Parent = workspace

            local wing = Instance.new("Part")
            wing.Name = "FlyWing"
            wing.Anchored = false
            wing.Size = Vector3.new(1, 1, 1)
            wing.CFrame = CFrame.new(3, 10, 0)
            wing.Parent = workspace

            local weld = Instance.new("WeldConstraint")
            weld.Part0 = root
            weld.Part1 = wing
            weld.Parent = root

            local bv = Instance.new("BodyVelocity")
            bv.MaxForce = Vector3.new(math.huge, math.huge, math.huge)
            bv.Velocity = Vector3.new(20, 5, 0)
            bv.Parent = root

            -- 2. BodyPosition + BodyGyro
            local hover = Instance.new("Part")
            hover.Name = "HoverPart"
            hover.Anchored = false
            hover.Size = Vector3.new(2, 2, 2)
            hover.CFrame = CFrame.new(0, 5, 10)
            hover.Parent = workspace

            local bp = Instance.new("BodyPosition")
            bp.MaxForce = Vector3.new(1e6, 1e6, 1e6)
            bp.Position = Vector3.new(10, 20, 10)
            bp.Parent = hover

            local bg = Instance.new("BodyGyro")
            bg.MaxTorque = Vector3.new(4e5, 4e5, 4e5)
            bg.CFrame = CFrame.Angles(0, math.pi / 2, 0)
            bg.Parent = hover

            -- 3. Modern LinearVelocity + AlignPosition
            local mod_vel = Instance.new("Part")
            mod_vel.Name = "ModernVel"
            mod_vel.Anchored = false
            mod_vel.Size = Vector3.new(2, 2, 2)
            mod_vel.CFrame = CFrame.new(0, 10, -10)
            mod_vel.Parent = workspace
            local att0 = Instance.new("Attachment", mod_vel)
            local lv = Instance.new("LinearVelocity")
            lv.Attachment0 = att0
            lv.MaxForce = math.huge
            lv.VectorVelocity = Vector3.new(0, 0, -30)
            lv.Parent = mod_vel

            local mod_align = Instance.new("Part")
            mod_align.Name = "ModernAlign"
            mod_align.Anchored = false
            mod_align.Size = Vector3.new(2, 2, 2)
            mod_align.CFrame = CFrame.new(-10, 5, 0)
            mod_align.Parent = workspace
            local a0 = Instance.new("Attachment", mod_align)
            local ap = Instance.new("AlignPosition")
            ap.Mode = Enum.PositionAlignmentMode.OneAttachment
            ap.Attachment0 = a0
            ap.Responsiveness = 40
            ap.MaxForce = 1e6
            ap.Position = Vector3.new(-10, 25, 0)
            ap.Parent = mod_align
        "#,
        )
        .exec()
        .unwrap();

        pump_frames(&lua, &ctx, &sched, 30, 1.0 / 60.0);

        lua.load(
            r#"
            -- FlyRoot moved ~10 studs X, ~2.5 studs Y in 0.5s, and welded FlyWing stayed +3 X offset!
            assert(math.abs(workspace.FlyRoot.Position.X - 10.0) < 0.2, tostring(workspace.FlyRoot.Position))
            assert(math.abs(workspace.FlyRoot.Position.Y - 12.5) < 0.2, tostring(workspace.FlyRoot.Position))
            assert(math.abs((workspace.FlyWing.Position.X - workspace.FlyRoot.Position.X) - 3.0) < 1e-3)
            assert(math.abs(workspace.FlyWing.Position.Y - workspace.FlyRoot.Position.Y) < 1e-3)

            -- HoverPart approached (10, 20, 10) and rotated toward +90 deg Y
            assert((workspace.HoverPart.Position - Vector3.new(10, 20, 10)).Magnitude < 1.5, tostring(workspace.HoverPart.Position))
            assert((workspace.HoverPart.CFrame.LookVector - Vector3.new(-1, 0, 0)).Magnitude < 0.15)

            -- ModernVel flew -15 studs along Z without falling
            assert(math.abs(workspace.ModernVel.Position.Z - (-25.0)) < 0.2)
            assert(math.abs(workspace.ModernVel.Position.Y - 10.0) < 0.1)

            -- ModernAlign rose to Y=25
            assert(math.abs(workspace.ModernAlign.Position.Y - 25.0) < 0.5)
        "#,
        )
        .exec()
        .unwrap();
    }

    #[test]
    fn standalone_humanoid_walks_moves_to_target_jumps_lands_and_flies() {
        let (lua, ctx, sched) = setup_world(vec![
            json!({"id":"char","class_name":"Model","name":"Hero","parent":"ws","properties":{"PrimaryPart":{"$ref":"hrp"}}}),
            json!({
                "id":"hum","class_name":"Humanoid","name":"Humanoid","parent":"char",
                "properties":{"Health":100.0,"MaxHealth":100.0,"WalkSpeed":20.0,"JumpPower":50.0,"UseJumpPower":true,"HipHeight":2.0,"HumanoidStateType":8}
            }),
            json!({
                "id":"hrp","class_name":"Part","name":"HumanoidRootPart","parent":"char",
                "properties":{
                    "Anchored":false,"CanCollide":false,"Size":{"$vector3":[2.0,2.0,1.0]},
                    "Position":{"$vector3":[0.0,3.0,0.0]},
                    "CFrame":{"$cframe":{"position":[0.0,3.0,0.0],"rotation":[1,0,0,0,1,0,0,0,1]}},
                    "AssemblyLinearVelocity":{"$vector3":[0.0,0.0,0.0]}
                }
            }),
        ]);

        lua.load(
            r#"
            arrived = false
            states = {}
            local hum = workspace.Hero.Humanoid
            hum.MoveToFinished:Connect(function(ok) arrived = ok end)
            hum.StateChanged:Connect(function(old, new) table.insert(states, new.Name) end)
            hum:MoveTo(Vector3.new(10, 3, 0))
        "#,
        )
        .exec()
        .unwrap();

        pump_frames(&lua, &ctx, &sched, 40, 1.0 / 60.0);
        lua.load(
            r#"
            assert(arrived == true, "MoveToFinished(true) should have fired")
            assert((Vector3.new(workspace.Hero.HumanoidRootPart.Position.X, 0, workspace.Hero.HumanoidRootPart.Position.Z) - Vector3.new(10, 0, 0)).Magnitude <= 1.55)
            -- Jump!
            workspace.Hero.Humanoid.Jump = true
        "#,
        )
        .exec()
        .unwrap();

        pump_frames(&lua, &ctx, &sched, 10, 1.0 / 60.0);
        let peak_y: f64 = lua
            .load("return workspace.Hero.HumanoidRootPart.Position.Y")
            .eval()
            .unwrap();
        assert!(peak_y > 7.0, "expected jump ascent above 7.0, got {peak_y}");

        // Let character fall back down and land on Baseplate (HipHeight=2 + half_y=1 => Y=3.0).
        pump_frames(&lua, &ctx, &sched, 60, 1.0 / 60.0);
        lua.load(
            r#"
            assert(math.abs(workspace.Hero.HumanoidRootPart.Position.Y - 3.0) < 0.05)
            assert(workspace.Hero.Humanoid:GetState() == Enum.HumanoidStateType.Running)
            local joined = table.concat(states, ",")
            assert(string.find(joined, "Jumping") ~= nil and string.find(joined, "Freefall") ~= nil, joined)
        "#,
        )
        .exec()
        .unwrap();
    }

    #[test]
    fn touched_and_touch_ended_signals_fire_on_collision_and_separation() {
        let (lua, ctx, sched) = setup_world(vec![json!({
            "id":"sensor","class_name":"Part","name":"Sensor","parent":"ws",
            "properties":{
                "Anchored":true,"CanCollide":false,"CanTouch":true,"Size":{"$vector3":[4.0,4.0,4.0]},
                "Position":{"$vector3":[10.0,4.0,0.0]},
                "CFrame":{"$cframe":{"position":[10.0,4.0,0.0],"rotation":[1,0,0,0,1,0,0,0,1]}}
            }
        })]);

        lua.load(
            r#"
            touched_names = {}
            ended_names = {}
            workspace.Sensor.Touched:Connect(function(other)
                table.insert(touched_names, other.Name)
            end)
            workspace.Sensor.TouchEnded:Connect(function(other)
                table.insert(ended_names, other.Name)
            end)

            local probe = Instance.new("Part")
            probe.Name = "Probe"
            probe.Anchored = false
            probe.Size = Vector3.new(2, 2, 2)
            probe.CFrame = CFrame.new(0, 4, 0)
            probe.Parent = workspace

            local bv = Instance.new("BodyVelocity")
            bv.MaxForce = Vector3.new(1e6, 1e6, 1e6)
            bv.Velocity = Vector3.new(30, 0, 0)
            bv.Parent = probe
        "#,
        )
        .exec()
        .unwrap();

        // At 30 studs/s: enters Sensor [8..12] around 0.25s and exits past X=13 by 0.6s.
        pump_frames(&lua, &ctx, &sched, 20, 1.0 / 60.0);
        lua.load("assert(#touched_names == 1 and touched_names[1] == 'Probe' and #ended_names == 0)")
            .exec()
            .unwrap();

        pump_frames(&lua, &ctx, &sched, 25, 1.0 / 60.0);
        lua.load("assert(#touched_names == 1 and #ended_names == 1 and ended_names[1] == 'Probe')")
            .exec()
            .unwrap();
    }

    #[test]
    fn flying_humanoid_hover_two_attachment_constraints_filtered_step_and_fast_idle() {
        let (lua, ctx, sched) = setup_world(vec![
            json!({"id":"terrain","class_name":"Terrain","name":"Terrain","parent":"ws","properties":{}}),
            json!({"id":"char","class_name":"Model","name":"Flyer","parent":"ws","properties":{"PrimaryPart":{"$ref":"hrp"}}}),
            json!({"id":"hum","class_name":"Humanoid","name":"Humanoid","parent":"char","properties":{"Health":100.0,"MaxHealth":100.0,"WalkSpeed":24.0,"HumanoidStateType":8}}),
            json!({
                "id":"hrp","class_name":"Part","name":"HumanoidRootPart","parent":"char",
                "properties":{
                    "Anchored":false,"CanCollide":false,"Size":{"$vector3":[2.0,2.0,1.0]},
                    "Position":{"$vector3":[0.0,20.0,0.0]},
                    "CFrame":{"$cframe":{"position":[0.0,20.0,0.0],"rotation":[1,0,0,0,1,0,0,0,1]}},
                    "AssemblyLinearVelocity":{"$vector3":[0.0,0.0,0.0]}
                }
            }),
        ]);

        // 1. Flying state suppresses gravity while Move drives horizontal velocity!
        lua.load(
            r#"
            local hum = workspace.Flyer.Humanoid
            hum:ChangeState(Enum.HumanoidStateType.Flying)
            hum:Move(Vector3.new(0, 0, 1))
        "#,
        )
        .exec()
        .unwrap();
        pump_frames(&lua, &ctx, &sched, 30, 1.0 / 60.0);
        lua.load(
            r#"
            assert(workspace.Flyer.Humanoid:GetState() == Enum.HumanoidStateType.Flying)
            assert(math.abs(workspace.Flyer.HumanoidRootPart.Position.Y - 20.0) < 1e-4)
            assert(math.abs(workspace.Flyer.HumanoidRootPart.Position.Z - 12.0) < 0.25)
        "#,
        )
        .exec()
        .unwrap();

        // 2. TwoAttachment AlignPosition + AlignOrientation + VectorForce + stepphysics(dt, {onlyOne})
        lua.load(
            r#"
            local goal = Instance.new("Part")
            goal.Anchored = true
            goal.CanCollide = false
            goal.CFrame = CFrame.new(30, 15, 0) * CFrame.Angles(0, 0, math.pi / 4)
            goal.Parent = workspace
            local att1 = Instance.new("Attachment", goal)

            local follower = Instance.new("Part")
            follower.Name = "Follower"
            follower.Anchored = false
            follower.Size = Vector3.new(2, 2, 2)
            follower.CFrame = CFrame.new(20, 15, 0)
            follower.Parent = workspace
            local att0 = Instance.new("Attachment", follower)

            local ap = Instance.new("AlignPosition")
            ap.Attachment0 = att0
            ap.Attachment1 = att1
            ap.Responsiveness = 50
            ap.MaxForce = 1e6
            ap.Parent = follower

            local ao = Instance.new("AlignOrientation")
            ao.Attachment0 = att0
            ao.Attachment1 = att1
            ao.Responsiveness = 50
            ao.MaxTorque = 1e6
            ao.Parent = follower

            local a = Instance.new("Part")
            a.Name = "OnlyStepped"
            a.Anchored = false
            a.Size = Vector3.new(2, 2, 2)
            a.CFrame = CFrame.new(-20, 10, 0)
            a.Parent = workspace

            local b = Instance.new("Part")
            b.Name = "UntouchedOther"
            b.Anchored = false
            b.Size = Vector3.new(2, 2, 2)
            b.CFrame = CFrame.new(-30, 10, 0)
            b.Parent = workspace

            stepphysics(0.5, {a})
            assert(a.Position.Y < 5.0)
            assert(math.abs(b.Position.Y - 10.0) < 1e-6)
        "#,
        )
        .exec()
        .unwrap();

        pump_frames(&lua, &ctx, &sched, 30, 1.0 / 60.0);
        lua.load(
            r#"
            assert((workspace.Follower.Position - Vector3.new(30, 15, 0)).Magnitude < 0.5)
            assert(math.abs(workspace.Follower.CFrame.UpVector.X - (-math.sqrt(0.5))) < 0.15)
        "#,
        )
        .exec()
        .unwrap();

        // 2b. VectorForce + BodyThrust + Line LinearVelocity + direct AssemblyLinearVelocity
        lua.load(
            r#"
            local vf_part = Instance.new("Part")
            vf_part.Name = "ForcePart"
            vf_part.Anchored = false
            vf_part.CanCollide = false
            vf_part.Size = Vector3.new(2, 2, 2)
            vf_part.CFrame = CFrame.new(0, 50, 50)
            vf_part.Parent = workspace
            local vf_att = Instance.new("Attachment", vf_part)
            local vf = Instance.new("VectorForce")
            vf.Attachment0 = vf_att
            vf.RelativeTo = Enum.ActuatorRelativeTo.World
            vf.Force = Vector3.new(500, 2000, 0)
            vf.Parent = vf_part

            local line_part = Instance.new("Part")
            line_part.Name = "LinePart"
            line_part.Anchored = false
            line_part.CanCollide = false
            line_part.Size = Vector3.new(2, 2, 2)
            line_part.CFrame = CFrame.new(0, 40, -50)
            line_part.Parent = workspace
            local l_att = Instance.new("Attachment", line_part)
            local llv = Instance.new("LinearVelocity")
            llv.Attachment0 = l_att
            llv.VelocityConstraintMode = Enum.VelocityConstraintMode.Line
            llv.LineDirection = Vector3.new(0, 1, 0)
            llv.LineVelocity = 12
            llv.MaxForce = 1e6
            llv.Parent = line_part

            local impulse_part = Instance.new("Part")
            impulse_part.Name = "ImpulsePart"
            impulse_part.Anchored = false
            impulse_part.Size = Vector3.new(2, 2, 2)
            impulse_part.CFrame = CFrame.new(50, 10, 0)
            impulse_part.AssemblyLinearVelocity = Vector3.new(15, 0, 0)
            impulse_part.AssemblyAngularVelocity = Vector3.new(0, 4, 0)
            impulse_part.Parent = workspace
        "#,
        )
        .exec()
        .unwrap();
        pump_frames(&lua, &ctx, &sched, 30, 1.0 / 60.0);
        lua.load(
            r#"
            assert(workspace.ForcePart.Position.X > 5.0 and workspace.ForcePart.Position.Y > 52.0)
            assert(math.abs(workspace.LinePart.Position.Y - 46.0) < 0.25)
            assert(workspace.ImpulsePart.Position.X > 55.0 and workspace.ImpulsePart.Position.Y < 8.0)
        "#,
        )
        .exec()
        .unwrap();

        // 3. Fast O(1) exit benchmark on an idle world with 500 passive parts.
        let mut passive = Vec::with_capacity(500);
        for i in 0..500 {
            passive.push(json!({
                "id": format!("p{i}"),
                "class_name": "Part",
                "name": format!("P{i}"),
                "parent": "ws",
                "properties": {
                    "Anchored": false,
                    "Size": {"$vector3": [2.0, 2.0, 2.0]},
                    "CFrame": {"$cframe": {"position": [i as f64, 10.0, 0.0], "rotation": [1,0,0,0,1,0,0,0,1]}}
                }
            }));
        }
        let (idle_lua, idle_ctx, _) = setup_world(passive);
        // Prime initial scan once, then time 1,000 idle step_auto calls.
        step_auto(&idle_lua, &idle_ctx, 1.0 / 60.0).unwrap();
        let t0 = Instant::now();
        for _ in 0..1_000 {
            step_auto(&idle_lua, &idle_ctx, 1.0 / 60.0).unwrap();
        }
        let per_call = t0.elapsed().as_secs_f64() / 1_000.0;
        assert!(
            per_call < 5.0e-6,
            "expected < 5 µs idle step_auto, got {:.3} µs",
            per_call * 1.0e6
        );
    }

    #[test]
    fn spring_rope_and_rod_constraints_enforce_forces_limits_and_lengths() {
        let (lua, ctx, sched) = setup_world(vec![]);
        lua.load(
            r#"
            workspace.Gravity = 0

            -- 1. SpringConstraint pulls stretched part to FreeLength with damping + LimitsEnabled
            local s_anchor = Instance.new("Part", workspace)
            s_anchor.Name = "SpringAnchor"
            s_anchor.Anchored = true
            s_anchor.CanCollide = false
            s_anchor.CFrame = CFrame.new(0, 20, 0)
            local sa0 = Instance.new("Attachment", s_anchor)

            local s_bob = Instance.new("Part", workspace)
            s_bob.Name = "SpringBob"
            s_bob.Anchored = false
            s_bob.CanCollide = false
            s_bob.Size = Vector3.new(2, 2, 2)
            s_bob.CFrame = CFrame.new(12, 20, 0)
            local sa1 = Instance.new("Attachment", s_bob)

            local spring = Instance.new("SpringConstraint", s_bob)
            spring.Attachment0 = sa0
            spring.Attachment1 = sa1
            spring.FreeLength = 4
            spring.Stiffness = 400
            spring.Damping = 45
            spring.MaxForce = 1e6
            spring.LimitsEnabled = true
            spring.MinLength = 2
            spring.MaxLength = 9

            -- 2. RopeConstraint allows slack < Length, clamps > Length with Restitution bounce
            local rope_anchor = Instance.new("Part", workspace)
            rope_anchor.Anchored = true
            rope_anchor.CanCollide = false
            rope_anchor.CFrame = CFrame.new(0, 40, 20)
            local ra0 = Instance.new("Attachment", rope_anchor)

            local rope_bob = Instance.new("Part", workspace)
            rope_bob.Name = "RopeBob"
            rope_bob.Anchored = false
            rope_bob.CanCollide = false
            rope_bob.Size = Vector3.new(2, 2, 2)
            rope_bob.CFrame = CFrame.new(0, 32, 20) -- dist = 8 > Length 5
            rope_bob.AssemblyLinearVelocity = Vector3.new(0, -20, 0)
            local ra1 = Instance.new("Attachment", rope_bob)

            local rope = Instance.new("RopeConstraint", rope_bob)
            rope.Attachment0 = ra0
            rope.Attachment1 = ra1
            rope.Length = 5
            rope.Restitution = 0.5

            -- 3. RodConstraint enforces exact Length whether stretched or compressed
            local rod_a = Instance.new("Part", workspace)
            rod_a.Name = "RodA"
            rod_a.Anchored = false
            rod_a.CanCollide = false
            rod_a.Size = Vector3.new(2, 2, 2)
            rod_a.CFrame = CFrame.new(0, 20, -20)
            local rda0 = Instance.new("Attachment", rod_a)

            local rod_b = Instance.new("Part", workspace)
            rod_b.Name = "RodB"
            rod_b.Anchored = false
            rod_b.CanCollide = false
            rod_b.Size = Vector3.new(2, 2, 2)
            rod_b.CFrame = CFrame.new(2, 20, -20) -- compressed to 2 < Length 6
            local rda1 = Instance.new("Attachment", rod_b)

            local rod = Instance.new("RodConstraint", rod_a)
            rod.Attachment0 = rda0
            rod.Attachment1 = rda1
            rod.Length = 6
        "#,
        )
        .exec()
        .unwrap();

        // First frame immediately clamps Spring MaxLength (9), Rope Length (5) with bounce (+10 Y), and Rod Length (6)!
        pump_frames(&lua, &ctx, &sched, 1, 1.0 / 60.0);
        lua.load(
            r#"
            assert(workspace.SpringBob.Position.X <= 9.01, tostring(workspace.SpringBob.Position))
            local rope_dist = (workspace.RopeBob.Position - Vector3.new(0, 40, 20)).Magnitude
            assert(math.abs(rope_dist - 5.0) < 1e-3, tostring(rope_dist))
            assert(workspace.RopeBob.AssemblyLinearVelocity.Y > 8.0, tostring(workspace.RopeBob.AssemblyLinearVelocity))
            local rod_dist = (workspace.RodB.Position - workspace.RodA.Position).Magnitude
            assert(math.abs(rod_dist - 6.0) < 1e-3, tostring(rod_dist))
        "#,
        )
        .exec()
        .unwrap();

        // Pump 90 more frames: damped Spring settles cleanly at FreeLength = 4.0!
        pump_frames(&lua, &ctx, &sched, 90, 1.0 / 60.0);
        lua.load(
            r#"
            assert(math.abs(workspace.SpringBob.Position.X - 4.0) < 0.05, tostring(workspace.SpringBob.Position))
            assert(math.abs(workspace.SpringBob.SpringConstraint.CurrentLength - 4.0) < 0.05)
            local rod_dist = (workspace.RodB.Position - workspace.RodA.Position).Magnitude
            assert(math.abs(rod_dist - 6.0) < 1e-3)
        "#,
        )
        .exec()
        .unwrap();
    }

    #[test]
    fn hinge_and_prismatic_constraints_drive_motors_servos_and_limits() {
        let (lua, ctx, sched) = setup_world(vec![]);
        lua.load(
            r#"
            -- 1. HingeConstraint Motor + Servo + Limits
            local post = Instance.new("Part", workspace)
            post.Anchored = true
            post.CanCollide = false
            post.CFrame = CFrame.new(0, 25, 0)
            local ha0 = Instance.new("Attachment", post)

            local wheel = Instance.new("Part", workspace)
            wheel.Name = "Wheel"
            wheel.Anchored = false
            wheel.CanCollide = false
            wheel.Size = Vector3.new(2, 4, 4)
            wheel.CFrame = CFrame.new(0, 25, 0)
            local ha1 = Instance.new("Attachment", wheel)

            local hinge = Instance.new("HingeConstraint", post)
            hinge.Attachment0 = ha0
            hinge.Attachment1 = ha1
            hinge.ActuatorType = Enum.ActuatorType.Motor
            hinge.MotorMaxTorque = 1e6
            hinge.AngularVelocity = 4.0

            -- 2. PrismaticConstraint Servo + Limits along +X
            local rail = Instance.new("Part", workspace)
            rail.Anchored = true
            rail.CanCollide = false
            rail.CFrame = CFrame.new(0, 15, 25)
            local pa0 = Instance.new("Attachment", rail)

            local carriage = Instance.new("Part", workspace)
            carriage.Name = "Carriage"
            carriage.Anchored = false
            carriage.CanCollide = false
            carriage.Size = Vector3.new(2, 2, 2)
            carriage.CFrame = CFrame.new(0, 15, 25)
            local pa1 = Instance.new("Attachment", carriage)

            local prism = Instance.new("PrismaticConstraint", rail)
            prism.Name = "Slider"
            prism.Attachment0 = pa0
            prism.Attachment1 = pa1
            prism.ActuatorType = Enum.ActuatorType.Servo
            prism.ServoMaxForce = 1e6
            prism.Speed = 25
            prism.TargetPosition = 8
            prism.LimitsEnabled = true
            prism.LowerLimit = -2
            prism.UpperLimit = 6
        "#,
        )
        .exec()
        .unwrap();

        pump_frames(&lua, &ctx, &sched, 35, 1.0 / 60.0);
        lua.load(
            r#"
            -- Wheel stayed pinned at (0, 25, 0) against gravity and spun around X!
            assert((workspace.Wheel.Position - Vector3.new(0, 25, 0)).Magnitude < 1e-3)
            assert(math.abs(workspace.Wheel.AssemblyAngularVelocity.X - 4.0) < 0.05)

            -- Carriage slid along +X without sagging in Y/Z and stopped at UpperLimit = 6!
            assert(math.abs(workspace.Carriage.Position.X - 6.0) < 0.05, tostring(workspace.Carriage.Position))
            assert(math.abs(workspace.Carriage.Position.Y - 15.0) < 1e-3)
            assert(math.abs(workspace.Carriage.Position.Z - 25.0) < 1e-3)

            -- Switch Hinge to Servo with TargetAngle = 60 clamped by UpperAngle = 45, and Prismatic to Motor (-10)
            local hinge = workspace:FindFirstChildWhichIsA("HingeConstraint", true)
            hinge.ActuatorType = Enum.ActuatorType.Servo
            hinge.ServoMaxTorque = 1e6
            hinge.AngularSpeed = 20
            hinge.LimitsEnabled = true
            hinge.LowerAngle = -30
            hinge.UpperAngle = 45
            hinge.TargetAngle = 60

            local slider = workspace:FindFirstChild("Slider", true)
            slider.ActuatorType = Enum.ActuatorType.Motor
            slider.MotorMaxForce = 1e6
            slider.Velocity = -20
        "#,
        )
        .exec()
        .unwrap();

        pump_frames(&lua, &ctx, &sched, 45, 1.0 / 60.0);
        lua.load(
            r#"
            local hinge = workspace:FindFirstChildWhichIsA("HingeConstraint", true)
            assert(math.abs(hinge.CurrentAngle - 45.0) < 1.0, tostring(hinge.CurrentAngle))
            assert(math.abs(workspace.Carriage.Position.X - (-2.0)) < 0.05, tostring(workspace.Carriage.Position))
        "#,
        )
        .exec()
        .unwrap();
    }

    #[test]
    fn custom_physical_properties_bounce_friction_dynamic_collisions_no_collision_and_void_height() {
        let (lua, ctx, sched) = setup_world(vec![json!({
            "id": "server_void_part",
            "class_name": "Part",
            "name": "ServerVoidPart",
            "parent": "ws",
            "server_owned": true,
            "properties": {
                "Anchored": false,
                "CanCollide": false,
                "Size": {"$vector3": [2.0, 2.0, 2.0]},
                "CFrame": {"$cframe": {"position": [0.0, -600.0, 0.0], "rotation": [1,0,0,0,1,0,0,0,1]}}
            }
        })]);

        lua.load(
            r#"
            setphysicsenabled(true)
            workspace.FallenPartsDestroyHeight = -50

            -- 1. Bouncy ball (Elasticity = 0.9) vs dull ball (Elasticity = 0.0) dropped from Y = 11
            local bouncy = Instance.new("Part", workspace)
            bouncy.Name = "BouncyBall"
            bouncy.Anchored = false
            bouncy.Size = Vector3.new(2, 2, 2)
            bouncy.CFrame = CFrame.new(-20, 11, 0)
            bouncy.CustomPhysicalProperties = PhysicalProperties.new(1.0, 0.3, 0.9)

            -- 2. Ice slider (Friction = 0.0) vs Rubber slider (Friction = 2.0) on Baseplate (Y = 1)
            local ice = Instance.new("Part", workspace)
            ice.Name = "IceBlock"
            ice.Anchored = false
            ice.Size = Vector3.new(2, 2, 2)
            ice.CFrame = CFrame.new(0, 1, -30)
            ice.CustomPhysicalProperties = PhysicalProperties.new(1.0, 0.0, 0.0)
            ice.AssemblyLinearVelocity = Vector3.new(20, 0, 0)

            local rubber = Instance.new("Part", workspace)
            rubber.Name = "RubberBlock"
            rubber.Anchored = false
            rubber.Size = Vector3.new(2, 2, 2)
            rubber.CFrame = CFrame.new(0, 1, -40)
            rubber.CustomPhysicalProperties = PhysicalProperties.new(1.0, 2.0, 0.0)
            rubber.AssemblyLinearVelocity = Vector3.new(20, 0, 0)

            -- 3. Dynamic Part-vs-Part elastic collision (CueBall -> TargetBall) + Touched signal
            dyn_touches = 0
            local cue = Instance.new("Part", workspace)
            cue.Name = "CueBall"
            cue.Anchored = false
            cue.Size = Vector3.new(2, 2, 2)
            cue.CFrame = CFrame.new(-5, 1, 30)
            cue.CustomPhysicalProperties = PhysicalProperties.new(1.0, 0.0, 1.0)
            cue.AssemblyLinearVelocity = Vector3.new(24, 0, 0)
            cue.Touched:Connect(function(other)
                if other.Name == "TargetBall" then dyn_touches += 1 end
            end)

            local target = Instance.new("Part", workspace)
            target.Name = "TargetBall"
            target.Anchored = false
            target.Size = Vector3.new(2, 2, 2)
            target.CFrame = CFrame.new(2, 1, 30)
            target.CustomPhysicalProperties = PhysicalProperties.new(1.0, 0.0, 1.0)

            -- 4. NoCollisionConstraint lets GhostA pass straight through GhostB
            local ga = Instance.new("Part", workspace)
            ga.Name = "GhostA"
            ga.Anchored = false
            ga.Size = Vector3.new(2, 2, 2)
            ga.CFrame = CFrame.new(-5, 1, 45)
            ga.CustomPhysicalProperties = PhysicalProperties.new(1.0, 0.0, 0.0)
            ga.AssemblyLinearVelocity = Vector3.new(30, 0, 0)

            local gb = Instance.new("Part", workspace)
            gb.Name = "GhostB"
            gb.Anchored = false
            gb.Size = Vector3.new(2, 2, 2)
            gb.CFrame = CFrame.new(2, 1, 45)
            gb.CustomPhysicalProperties = PhysicalProperties.new(1.0, 0.0, 0.0)

            local ncc = Instance.new("NoCollisionConstraint", ga)
            ncc.Part0 = ga
            ncc.Part1 = gb

            -- 5. Debris spawned off Baseplate falls below FallenPartsDestroyHeight (-50) and gets destroyed!
            local debris = Instance.new("Part", workspace)
            debris.Name = "VoidDebris"
            debris.Anchored = false
            debris.CanCollide = false
            debris.CFrame = CFrame.new(400, -40, 400)
            debris.AssemblyLinearVelocity = Vector3.new(0, -40, 0)
        "#,
        )
        .exec()
        .unwrap();

        // After 28 frames (~0.467s), BouncyBall hit Baseplate around 0.32s and rebounded high above Y = 5!
        pump_frames(&lua, &ctx, &sched, 28, 1.0 / 60.0);
        lua.load(
            r#"
            assert(workspace.BouncyBall.Position.Y > 5.0, "expected bounce > 5, got " .. tostring(workspace.BouncyBall.Position.Y))
            assert(workspace.IceBlock.Position.X > 8.5, tostring(workspace.IceBlock.Position.X))
            assert(workspace.RubberBlock.Position.X < 1.0 and math.abs(workspace.RubberBlock.AssemblyLinearVelocity.X) < 1e-3)
            assert(dyn_touches >= 1, "expected CueBall.Touched to fire on TargetBall")
            assert(workspace.TargetBall.Position.X > 5.0, tostring(workspace.TargetBall.Position.X))
            -- GhostA passed clean through GhostB at X = 2 without moving GhostB!
            assert(workspace.GhostA.Position.X > 7.0, tostring(workspace.GhostA.Position.X))
            assert(math.abs(workspace.GhostB.Position.X - 2.0) < 1e-3, tostring(workspace.GhostB.Position.X))
            -- VoidDebris fell below -50 and was destroyed, while server_owned ServerVoidPart stayed untouched!
            assert(workspace:FindFirstChild("VoidDebris") == nil)
            assert(workspace:FindFirstChild("ServerVoidPart") ~= nil)
        "#,
        )
        .exec()
        .unwrap();
    }
}
