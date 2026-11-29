//! Bounded local 3D `PathfindingService` and `Path` implementation.
//!
//! Queries live `Workspace` collidable `BasePart`s, `PathfindingModifier`s, and
//! `Terrain` geometry without materializing untouched projected part stubs.

use super::{
    cframe::CFrameValue,
    enums,
    sequences::PathWaypoint,
    signals,
    world::{self, World, WorldRef},
};
use mlua::{Lua, MultiValue, Table, Value, Vector};
use serde_json::{json, Value as Json};
use std::{
    cell::RefCell,
    cmp::Ordering,
    collections::{BTreeSet, BinaryHeap, HashMap, HashSet},
    rc::{Rc, Weak},
};

const MAX_EXPANDED_NODES: usize = 16_384;
const MAX_SEARCH_DISTANCE: f64 = 1_024.0;
const MAX_OBSTACLES_IN_QUERY: usize = 8_192;
const MAX_TERRAIN_TRIANGLES: usize = 16_384;
const MAX_WAYPOINTS: usize = 4_096;
const MAX_COST_ENTRIES: usize = 256;
const MAX_LABEL_BYTES: usize = 128;
const MAX_LIVE_PATHS: usize = 512;
const PRUNE_THRESHOLD_PATHS: usize = 128;

const STEP_CLIMB: f64 = 2.5;
const MAX_JUMP_HEIGHT: f64 = 7.2;
const MAX_SAFE_DROP: f64 = 48.0;
const BUCKET_SIZE: f64 = 8.0;
const MAX_LAYERS_PER_CELL: usize = 4;

const ACTION_WALK: i32 = 0;
const ACTION_JUMP: i32 = 1;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PathStatusKind {
    Success = 0,
    ClosestOutOfRange = 2,
    FailStartNotEmpty = 3,
    FailFinishNotEmpty = 4,
    NoPath = 5,
}

impl PathStatusKind {
    fn as_str(self) -> &'static str {
        match self {
            Self::Success => "Success",
            Self::ClosestOutOfRange => "ClosestOutOfRange",
            Self::FailStartNotEmpty => "FailStartNotEmpty",
            Self::FailFinishNotEmpty => "FailFinishNotEmpty",
            Self::NoPath => "NoPath",
        }
    }

    fn to_json(self) -> Json {
        json!({
            "$enum": {
                "type": "PathStatus",
                "name": self.as_str(),
                "value": self as i32
            }
        })
    }
}

#[derive(Clone, Debug)]
struct AgentParameters {
    radius: f64,
    height: f64,
    can_jump: bool,
    can_climb: bool,
    waypoint_spacing: f64,
    costs: HashMap<String, f64>,
}

impl Default for AgentParameters {
    fn default() -> Self {
        Self {
            radius: 2.0,
            height: 5.0,
            can_jump: true,
            can_climb: false,
            waypoint_spacing: 4.0,
            costs: HashMap::new(),
        }
    }
}

#[derive(Clone, Debug)]
struct ComputedWaypoint {
    position: [f64; 3],
    action: i32,
    label: Vec<u8>,
}

struct PathRecord {
    world: Weak<RefCell<World>>,
    params: AgentParameters,
    status: PathStatusKind,
    waypoints: Vec<ComputedWaypoint>,
    occluded: BTreeSet<usize>,
}

#[derive(Default)]
struct PathRegistryState {
    next_id: u64,
    paths: HashMap<(usize, String), PathRecord>,
}

type PathRegistry = Rc<RefCell<PathRegistryState>>;

fn err(message: impl Into<String>) -> mlua::Error {
    mlua::Error::RuntimeError(message.into())
}

fn world_key(ctx: &WorldRef) -> usize {
    Rc::as_ptr(ctx) as usize
}

fn registry(lua: &Lua) -> mlua::Result<PathRegistry> {
    if let Some(reg) = lua.app_data_ref::<PathRegistry>() {
        return Ok(reg.clone());
    }
    let reg = Rc::new(RefCell::new(PathRegistryState::default()));
    lua.set_app_data(reg.clone());
    Ok(reg)
}

fn read_vec3(value: &Value, name: &str) -> mlua::Result<[f64; 3]> {
    match value {
        Value::Vector(v) => {
            let coords = [v.x() as f64, v.y() as f64, v.z() as f64];
            if coords.iter().all(|c| c.is_finite() && c.abs() <= 1_000_000.0) {
                Ok(coords)
            } else {
                Err(err(format!("{name} must have finite coordinates")))
            }
        }
        _ => Err(err(format!("{name} must be a Vector3"))),
    }
}

fn parse_agent_parameters(value: Option<Value>) -> mlua::Result<AgentParameters> {
    let mut params = AgentParameters::default();
    let Some(value) = value else {
        return Ok(params);
    };
    if matches!(value, Value::Nil) {
        return Ok(params);
    }
    let Value::Table(table) = value else {
        return Err(err("agentParameters must be a table or nil"));
    };

    let read_positive_finite = |table: &Table, key: &str| -> mlua::Result<Option<f64>> {
        let raw: Value = table.get(key)?;
        match raw {
            Value::Nil => Ok(None),
            Value::Number(n) if n.is_finite() && n > 0.0 => Ok(Some(n)),
            Value::Integer(n) if n > 0 => Ok(Some(n as f64)),
            _ => Err(err(format!("{key} must be a finite positive number"))),
        }
    };

    if let Some(radius) = read_positive_finite(&table, "AgentRadius")? {
        if radius > 128.0 {
            return Err(err("AgentRadius exceeds maximum supported size"));
        }
        params.radius = radius;
    }
    if let Some(height) = read_positive_finite(&table, "AgentHeight")? {
        if height > 256.0 {
            return Err(err("AgentHeight exceeds maximum supported size"));
        }
        params.height = height;
    }
    match table.get::<Value>("AgentCanJump")? {
        Value::Nil => {}
        Value::Boolean(b) => params.can_jump = b,
        _ => return Err(err("AgentCanJump must be a boolean")),
    }
    match table.get::<Value>("AgentCanClimb")? {
        Value::Nil => {}
        Value::Boolean(b) => params.can_climb = b,
        _ => return Err(err("AgentCanClimb must be a boolean")),
    }
    match table.get::<Value>("WaypointSpacing")? {
        Value::Nil => {}
        Value::Number(n) if !n.is_nan() && n > 0.0 => params.waypoint_spacing = n,
        Value::Integer(n) if n > 0 => params.waypoint_spacing = n as f64,
        _ => return Err(err("WaypointSpacing must be a positive number or math.huge")),
    }
    match table.get::<Value>("Costs")? {
        Value::Nil => {}
        Value::Table(costs_table) => {
            let mut costs = HashMap::new();
            for pair in costs_table.pairs::<Value, Value>() {
                let (k, v) = pair?;
                if costs.len() >= MAX_COST_ENTRIES {
                    return Err(err("Costs table exceeds maximum entry limit"));
                }
                let Value::String(key_str) = k else {
                    return Err(err("Costs keys must be strings"));
                };
                let key_text = key_str
                    .to_str()
                    .map_err(|_| err("Costs keys must be valid UTF-8"))?
                    .to_owned();
                if key_text.is_empty() || key_text.len() > MAX_LABEL_BYTES {
                    return Err(err("Costs key length must be 1..=128 bytes"));
                }
                let cost = match v {
                    Value::Number(n) if !n.is_nan() && n > 0.0 => n,
                    Value::Integer(n) if n > 0 => n as f64,
                    _ => return Err(err("Costs values must be positive numbers or math.huge")),
                };
                costs.insert(key_text, cost);
            }
            costs.shrink_to_fit();
            params.costs = costs;
        }
        _ => return Err(err("Costs must be a table")),
    }
    Ok(params)
}

fn prune_paths(lua: &Lua, ctx: &WorldRef, reg: &PathRegistry) -> mlua::Result<()> {
    let wkey = world_key(ctx);
    let mut dead_world_ids = Vec::new();
    {
        let mut state = reg.borrow_mut();
        let world_borrow = ctx.borrow();
        state.paths.retain(|(owner, id), record| {
            let Some(world_rc) = record.world.upgrade() else {
                return false;
            };
            if *owner != wkey || !Rc::ptr_eq(&world_rc, ctx) {
                return true;
            }
            if !world_borrow.nodes.is_live(id) {
                dead_world_ids.push(id.clone());
                return false;
            }
            true
        });
    }
    if !dead_world_ids.is_empty() {
        let mut world_borrow = ctx.borrow_mut();
        for id in dead_world_ids {
            if world_borrow
                .nodes
                .peek(&id)
                .is_some_and(|n| n.destroyed && n.parent.is_none())
            {
                world_borrow.nodes.remove(&id);
            }
        }
    }

    let world_count = reg
        .borrow()
        .paths
        .keys()
        .filter(|(owner, _)| *owner == wkey)
        .count();
    if world_count >= PRUNE_THRESHOLD_PATHS {
        let cached: HashSet<String> = world::cached_instance_ids(lua, ctx)?.into_iter().collect();
        let candidate_ids: Vec<String> = reg
            .borrow()
            .paths
            .keys()
            .filter(|(owner, _)| *owner == wkey)
            .map(|(_, id)| id.clone())
            .collect();
        let mut removable = Vec::new();
        for id in candidate_ids {
            if cached.contains(&id) {
                continue;
            }
            let unparented = ctx.borrow().nodes.parent(&id).flatten().is_none();
            if !unparented {
                continue;
            }
            let has_listeners = signals::has_listeners(lua, ctx, &id, "Blocked")?
                || signals::has_listeners(lua, ctx, &id, "Unblocked")?
                || signals::has_listeners(lua, ctx, &id, "Changed")?
                || signals::has_listeners(lua, ctx, &id, "property:Status")?;
            if !has_listeners {
                removable.push(id);
            }
        }
        if !removable.is_empty() {
            let mut state = reg.borrow_mut();
            let mut world_borrow = ctx.borrow_mut();
            for id in removable {
                state.paths.remove(&(wkey, id.clone()));
                world_borrow.nodes.remove(&id);
            }
            if state.paths.capacity() > state.paths.len().saturating_mul(2).max(16) {
                state.paths.shrink_to_fit();
            }
        }
    }
    Ok(())
}

fn create_path_instance(
    lua: &Lua,
    ctx: &WorldRef,
    params: AgentParameters,
) -> mlua::Result<(String, Value)> {
    let reg = registry(lua)?;
    prune_paths(lua, ctx, &reg)?;
    let wkey = world_key(ctx);
    let live_for_world = reg
        .borrow()
        .paths
        .keys()
        .filter(|(owner, _)| *owner == wkey)
        .count();
    if live_for_world >= MAX_LIVE_PATHS {
        return Err(err("Path instance limit exceeded"));
    }

    let id = {
        let mut state = reg.borrow_mut();
        state.next_id = state.next_id.saturating_add(1);
        format!("__path_{}", state.next_id)
    };

    let mut properties = serde_json::Map::new();
    properties.insert("Archivable".into(), json!(true));
    properties.insert("Status".into(), PathStatusKind::NoPath.to_json());
    let node = world::Node {
        id: id.clone(),
        class_name: "Path".into(),
        name: "Path".into(),
        parent: None,
        destroyed: false,
        server_owned: false,
        received_creation_complete: false,
        attributes_known: true,
        collection_tags_known: true,
        projected: None,
        data: world::NodeData {
            properties: properties.into(),
            local_overrides: Default::default(),
            attributes: Default::default(),
            revisions: Default::default(),
            local_revision: 0,
            collection_tags: Default::default(),
        }
        .pack(),
    };
    ctx.borrow_mut().nodes.insert(id.clone(), node);
    reg.borrow_mut().paths.insert(
        (wkey, id.clone()),
        PathRecord {
            world: Rc::downgrade(ctx),
            params,
            status: PathStatusKind::NoPath,
            waypoints: Vec::new(),
            occluded: BTreeSet::new(),
        },
    );
    let inst = world::instance(lua, ctx, &id)?;
    Ok((id, inst))
}

fn update_path_status(
    lua: &Lua,
    ctx: &WorldRef,
    id: &str,
    status: PathStatusKind,
    waypoints: Vec<ComputedWaypoint>,
) -> mlua::Result<()> {
    let reg = registry(lua)?;
    let wkey = world_key(ctx);
    let changed = {
        let mut state = reg.borrow_mut();
        let Some(record) = state.paths.get_mut(&(wkey, id.to_owned())) else {
            return Err(err("Path state is unavailable"));
        };
        let prev = record.status;
        record.status = status;
        record.waypoints = waypoints;
        record. waypoints.shrink_to_fit();
        record.occluded.clear();
        prev != status
    };
    if let Some(node) = ctx.borrow_mut().nodes.get_mut(id) {
        node.properties.insert("Status".into(), status.to_json());
    }
    if changed {
        world::emit_property_changed(lua, ctx, id, "Status")?;
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Non-materializing World & Obstacle Geometry Extraction
// ---------------------------------------------------------------------------

#[derive(Clone, Copy)]
struct Bounds {
    low: [f64; 3],
    high: [f64; 3],
}

impl Bounds {
    fn overlaps(&self, other: &Self) -> bool {
        (0..3).all(|i| self.low[i] <= other.high[i] && other.low[i] <= self.high[i])
    }
}

#[derive(Clone)]
enum ShapeGeometry {
    AxisAlignedYBox {
        center: [f64; 3],
        rot_xz: [f64; 4], // [r00, r02, r20, r22] mapping local (x, z) <-> world (x, z)
        half: [f64; 3],
    },
    Polyhedron {
        frame: CFrameValue,
        half: [f64; 3],
        shape: i64, // 1 = Block, 3 = Wedge, 4 = CornerWedge
        vertices: Vec<[f64; 3]>,
        edges: &'static [(usize, usize)],
    },
    Curved {
        frame: CFrameValue,
        half: [f64; 3],
        shape: i64, // 0 = Ball, 2 = Cylinder
    },
    Triangle {
        pts: [[f64; 3]; 3],
    },
}

struct SolidObstacle {
    bounds: Bounds,
    geom: ShapeGeometry,
    cost_mult: f64,
    label: String,
    is_truss: bool,
}

struct ModifierZone {
    bounds: Bounds,
    geom: ShapeGeometry,
    cost_mult: f64,
    label: String,
}

#[derive(Clone, Default)]
struct ModifierInfo {
    pass_through: bool,
    label: String,
}

static BLOCK_EDGES: &[(usize, usize)] = &[
    (0, 1),
    (2, 3),
    (4, 5),
    (6, 7),
    (0, 2),
    (1, 3),
    (4, 6),
    (5, 7),
    (0, 4),
    (1, 5),
    (2, 6),
    (3, 7),
];

static WEDGE_EDGES: &[(usize, usize)] = &[
    (0, 1),
    (2, 3),
    (4, 5),
    (0, 2),
    (1, 3),
    (2, 4),
    (3, 5),
    (0, 4),
    (1, 5),
];

static CORNER_WEDGE_EDGES: &[(usize, usize)] = &[
    (0, 1),
    (1, 3),
    (3, 2),
    (2, 0),
    (0, 4),
    (1, 4),
    (2, 4),
    (3, 4),
];

fn material_names() -> &'static HashMap<i64, String> {
    static MAP: std::sync::OnceLock<HashMap<i64, String>> = std::sync::OnceLock::new();
    MAP.get_or_init(|| {
        enums::catalog_items("Material")
            .unwrap_or_default()
            .into_iter()
            .map(|(name, val)| (val as i64, name))
            .collect()
    })
}

fn material_name_from_json(value: &Json) -> Option<String> {
    if let Some(name) = value
        .get("$enum")
        .and_then(|e| e.get("name"))
        .and_then(Json::as_str)
    {
        return Some(name.to_owned());
    }
    let code = value
        .get("$enum")
        .and_then(|e| e.get("value"))
        .or(Some(value))
        .and_then(Json::as_i64)?;
    material_names().get(&code).cloned()
}

fn read_prop_non_materializing(world: &World, id: &str, class: &str, key: &str) -> Option<Json> {
    if world.nodes.is_materialized(id) {
        return world::get_property_from_world(world, id, key).ok();
    }
    if let Some(projected) = world.nodes.projected(id) {
        if let Ok(Some(value)) = projected.property(key) {
            if !value.is_null() {
                return Some(value);
            }
        }
        if key == "CFrame" {
            if let Ok(Some(pos)) = projected.property("Position") {
                if let Some(arr) = pos.get("$vector3").and_then(Json::as_array) {
                    if arr.len() == 3 {
                        return Some(json!({
                            "$cframe": {
                                "position": arr,
                                "rotation": [1.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 1.0]
                            }
                        }));
                    }
                }
            }
        }
    }
    world::constructor_default(class, key).ok().map(|(v, _)| v)
}

fn parse_size(value: &Json) -> Option<[f64; 3]> {
    let arr = value.get("$vector3")?.as_array()?;
    if arr.len() != 3 {
        return None;
    }
    let mut out = [0.0; 3];
    for i in 0..3 {
        let v = arr[i].as_f64()?;
        if !v.is_finite() || v <= 0.0 || v > f32::MAX as f64 {
            return None;
        }
        out[i] = v;
    }
    Some(out)
}

fn parse_cframe(value: &Json) -> Option<CFrameValue> {
    let cf = value.get("$cframe")?;
    let pos_arr = cf.get("position")?.as_array()?;
    if pos_arr.len() != 3 {
        return None;
    }
    let mut pos = [0.0; 3];
    for i in 0..3 {
        let v = pos_arr[i].as_f64()?;
        if !v.is_finite() || v.abs() > f32::MAX as f64 {
            return None;
        }
        pos[i] = v;
    }
    let mut rot = [1.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 1.0];
    if let Some(rot_arr) = cf.get("rotation").and_then(Json::as_array) {
        if rot_arr.len() != 9 {
            return None;
        }
        for i in 0..9 {
            let v = rot_arr[i].as_f64()?;
            if !v.is_finite() {
                return None;
            }
            rot[i] = v;
        }
    }
    Some(CFrameValue::new(pos, rot))
}

fn mul_rot(r: &[f64; 9], v: [f64; 3]) -> [f64; 3] {
    [
        r[0] * v[0] + r[1] * v[1] + r[2] * v[2],
        r[3] * v[0] + r[4] * v[1] + r[5] * v[2],
        r[6] * v[0] + r[7] * v[1] + r[8] * v[2],
    ]
}

fn mul_rot_t(r: &[f64; 9], v: [f64; 3]) -> [f64; 3] {
    [
        r[0] * v[0] + r[3] * v[1] + r[6] * v[2],
        r[1] * v[0] + r[4] * v[1] + r[7] * v[2],
        r[2] * v[0] + r[5] * v[1] + r[8] * v[2],
    ]
}

fn build_shape_geometry(frame: CFrameValue, half: [f64; 3], shape: i64) -> (Bounds, ShapeGeometry) {
    // Fast exact path for unrotated or pure Y-rotated blocks (r[4] == +1).
    let y_aligned = shape == 1
        && (frame.rotation[4] - 1.0).abs() < 1e-6
        && frame.rotation[1].abs() < 1e-6
        && frame.rotation[3].abs() < 1e-6
        && frame.rotation[5].abs() < 1e-6
        && frame.rotation[7].abs() < 1e-6;
    if y_aligned {
        let ex = frame.rotation[0].abs() * half[0] + frame.rotation[2].abs() * half[2];
        let ez = frame.rotation[6].abs() * half[0] + frame.rotation[8].abs() * half[2];
        let bounds = Bounds {
            low: [
                frame.position[0] - ex,
                frame.position[1] - half[1],
                frame.position[2] - ez,
            ],
            high: [
                frame.position[0] + ex,
                frame.position[1] + half[1],
                frame.position[2] + ez,
            ],
        };
        let geom = ShapeGeometry::AxisAlignedYBox {
            center: frame.position,
            rot_xz: [
                frame.rotation[0],
                frame.rotation[2],
                frame.rotation[6],
                frame.rotation[8],
            ],
            half,
        };
        return (bounds, geom);
    }

    if matches!(shape, 1 | 3 | 4) {
        let local_verts: Vec<[f64; 3]> = match shape {
            3 => vec![
                [-half[0], -half[1], -half[2]],
                [half[0], -half[1], -half[2]],
                [-half[0], -half[1], half[2]],
                [half[0], -half[1], half[2]],
                [-half[0], half[1], half[2]],
                [half[0], half[1], half[2]],
            ],
            4 => vec![
                [-half[0], -half[1], -half[2]],
                [half[0], -half[1], -half[2]],
                [-half[0], -half[1], half[2]],
                [half[0], -half[1], half[2]],
                [half[0], half[1], -half[2]],
            ],
            _ => vec![
                [-half[0], -half[1], -half[2]],
                [half[0], -half[1], -half[2]],
                [-half[0], -half[1], half[2]],
                [half[0], -half[1], half[2]],
                [-half[0], half[1], -half[2]],
                [half[0], half[1], -half[2]],
                [-half[0], half[1], half[2]],
                [half[0], half[1], half[2]],
            ],
        };
        let mut low = [f64::INFINITY; 3];
        let mut high = [f64::NEG_INFINITY; 3];
        let mut vertices = Vec::with_capacity(local_verts.len());
        for lv in local_verts {
            let rv = mul_rot(&frame.rotation, lv);
            let wv = [
                frame.position[0] + rv[0],
                frame.position[1] + rv[1],
                frame.position[2] + rv[2],
            ];
            for i in 0..3 {
                low[i] = low[i].min(wv[i]);
                high[i] = high[i].max(wv[i]);
            }
            vertices.push(wv);
        }
        let edges = match shape {
            3 => WEDGE_EDGES,
            4 => CORNER_WEDGE_EDGES,
            _ => BLOCK_EDGES,
        };
        return (
            Bounds { low, high },
            ShapeGeometry::Polyhedron {
                frame,
                half,
                shape,
                vertices,
                edges,
            },
        );
    }

    let ex = frame.rotation[0].abs() * half[0]
        + frame.rotation[1].abs() * half[1]
        + frame.rotation[2].abs() * half[2];
    let ey = frame.rotation[3].abs() * half[0]
        + frame.rotation[4].abs() * half[1]
        + frame.rotation[5].abs() * half[2];
    let ez = frame.rotation[6].abs() * half[0]
        + frame.rotation[7].abs() * half[1]
        + frame.rotation[8].abs() * half[2];
    (
        Bounds {
            low: [
                frame.position[0] - ex,
                frame.position[1] - ey,
                frame.position[2] - ez,
            ],
            high: [
                frame.position[0] + ex,
                frame.position[1] + ey,
                frame.position[2] + ez,
            ],
        },
        ShapeGeometry::Curved { frame, half, shape },
    )
}

impl ShapeGeometry {
    /// Exact vertical interval `[y_bottom, y_top]` where `(x, *, z)` lies inside this shape.
    fn vertical_span_at(&self, x: f64, z: f64) -> Option<(f64, f64)> {
        match self {
            Self::AxisAlignedYBox {
                center,
                rot_xz,
                half,
            } => {
                let dx = x - center[0];
                let dz = z - center[2];
                let lx = rot_xz[0] * dx + rot_xz[2] * dz;
                let lz = rot_xz[1] * dx + rot_xz[3] * dz;
                if lx.abs() <= half[0] + 1e-7 && lz.abs() <= half[2] + 1e-7 {
                    Some((center[1] - half[1], center[1] + half[1]))
                } else {
                    None
                }
            }
            Self::Polyhedron {
                frame, half, shape, ..
            } => {
                // Intersect world vertical line p(y) = (x, y, z) with local planes.
                let o = mul_rot_t(
                    &frame.rotation,
                    [
                        x - frame.position[0],
                        -frame.position[1],
                        z - frame.position[2],
                    ],
                );
                let d = [frame.rotation[3], frame.rotation[4], frame.rotation[5]];
                let mut y_lo = f64::NEG_INFINITY;
                let mut y_hi = f64::INFINITY;
                let mut clip_plane = |n: [f64; 3], e: f64| -> bool {
                    let den = n[0] * d[0] + n[1] * d[1] + n[2] * d[2];
                    let gap = e - (n[0] * o[0] + n[1] * o[1] + n[2] * o[2]);
                    if den.abs() < 1e-12 {
                        return gap >= -1e-7;
                    }
                    let y = gap / den;
                    if den > 0.0 {
                        y_hi = y_hi.min(y);
                    } else {
                        y_lo = y_lo.max(y);
                    }
                    y_lo <= y_hi + 1e-7
                };
                if !clip_plane([1.0, 0.0, 0.0], half[0])
                    || !clip_plane([-1.0, 0.0, 0.0], half[0])
                    || !clip_plane([0.0, 1.0, 0.0], half[1])
                    || !clip_plane([0.0, -1.0, 0.0], half[1])
                    || !clip_plane([0.0, 0.0, 1.0], half[2])
                    || !clip_plane([0.0, 0.0, -1.0], half[2])
                {
                    return None;
                }
                if *shape == 3 && !clip_plane([0.0, 1.0 / half[1], -1.0 / half[2]], 0.0) {
                    return None;
                }
                if *shape == 4
                    && (!clip_plane([-1.0 / half[0], 1.0 / half[1], 0.0], 0.0)
                        || !clip_plane([0.0, 1.0 / half[1], 1.0 / half[2]], 0.0))
                {
                    return None;
                }
                if y_lo.is_finite() && y_hi.is_finite() {
                    Some((y_lo.min(y_hi), y_hi.max(y_lo)))
                } else {
                    None
                }
            }
            Self::Curved { frame, half, shape } => {
                let o = mul_rot_t(
                    &frame.rotation,
                    [
                        x - frame.position[0],
                        -frame.position[1],
                        z - frame.position[2],
                    ],
                );
                let d = [frame.rotation[3], frame.rotation[4], frame.rotation[5]];
                let first = if *shape == 2 { 1 } else { 0 };
                let mut a = 0.0;
                let mut b = 0.0;
                let mut c = -1.0;
                for i in first..3 {
                    let p = o[i] / half[i];
                    let v = d[i] / half[i];
                    a += v * v;
                    b += 2.0 * p * v;
                    c += p * p;
                }
                let (mut y_lo, mut y_hi) = if a > 1e-12 {
                    let disc = b * b - 4.0 * a * c;
                    if disc < 0.0 {
                        return None;
                    }
                    let root = disc.sqrt();
                    ((-b - root) / (2.0 * a), (-b + root) / (2.0 * a))
                } else if c <= 0.0 {
                    (f64::NEG_INFINITY, f64::INFINITY)
                } else {
                    return None;
                };
                if *shape == 2 {
                    if d[0].abs() < 1e-12 {
                        if o[0].abs() > half[0] {
                            return None;
                        }
                    } else {
                        let mut t0 = (-half[0] - o[0]) / d[0];
                        let mut t1 = (half[0] - o[0]) / d[0];
                        if t0 > t1 {
                            std::mem::swap(&mut t0, &mut t1);
                        }
                        y_lo = y_lo.max(t0);
                        y_hi = y_hi.min(t1);
                    }
                }
                if y_lo <= y_hi && y_lo.is_finite() && y_hi.is_finite() {
                    Some((y_lo, y_hi))
                } else {
                    None
                }
            }
            Self::Triangle { pts } => {
                // Vertical ray through (x, z) hitting triangle pts.
                let ax = pts[0][0];
                let az = pts[0][2];
                let v0x = pts[1][0] - ax;
                let v0z = pts[1][2] - az;
                let v1x = pts[2][0] - ax;
                let v1z = pts[2][2] - az;
                let det = v0x * v1z - v0z * v1x;
                if det.abs() < 1e-9 {
                    return None;
                }
                let px = x - ax;
                let pz = z - az;
                let u = (px * v1z - pz * v1x) / det;
                let v = (v0x * pz - v0z * px) / det;
                if u >= -1e-6 && v >= -1e-6 && u + v <= 1.0 + 1e-6 {
                    let y = pts[0][1] + u * (pts[1][1] - pts[0][1]) + v * (pts[2][1] - pts[0][1]);
                    Some((y - 0.15, y))
                } else {
                    None
                }
            }
        }
    }

    /// True if `p` is strictly interior to this solid by `inset > 0` on all sides.
    fn contains_interior_point(&self, p: [f64; 3], inset: f64) -> bool {
        match self {
            Self::AxisAlignedYBox {
                center,
                rot_xz,
                half,
            } => {
                let dx = p[0] - center[0];
                let dy = p[1] - center[1];
                let dz = p[2] - center[2];
                if dy.abs() >= (half[1] - inset).max(0.0) {
                    return false;
                }
                let lx = rot_xz[0] * dx + rot_xz[2] * dz;
                let lz = rot_xz[1] * dx + rot_xz[3] * dz;
                lx.abs() < (half[0] - inset).max(0.0) && lz.abs() < (half[2] - inset).max(0.0)
            }
            Self::Polyhedron {
                frame, half, shape, ..
            } => {
                let lp = mul_rot_t(
                    &frame.rotation,
                    [
                        p[0] - frame.position[0],
                        p[1] - frame.position[1],
                        p[2] - frame.position[2],
                    ],
                );
                if (0..3).any(|i| lp[i].abs() >= (half[i] - inset).max(0.0)) {
                    return false;
                }
                if *shape == 3 {
                    let n = [0.0, 1.0 / half[1], -1.0 / half[2]];
                    let norm = n[1].hypot(n[2]);
                    if (lp[1] * n[1] + lp[2] * n[2]) / norm >= -inset {
                        return false;
                    }
                } else if *shape == 4 {
                    let n1 = [-1.0 / half[0], 1.0 / half[1], 0.0];
                    let norm1 = n1[0].hypot(n1[1]);
                    if (lp[0] * n1[0] + lp[1] * n1[1]) / norm1 >= -inset {
                        return false;
                    }
                    let n2 = [0.0, 1.0 / half[1], 1.0 / half[2]];
                    let norm2 = n2[1].hypot(n2[2]);
                    if (lp[1] * n2[1] + lp[2] * n2[2]) / norm2 >= -inset {
                        return false;
                    }
                }
                true
            }
            Self::Curved { frame, half, shape } => {
                let lp = mul_rot_t(
                    &frame.rotation,
                    [
                        p[0] - frame.position[0],
                        p[1] - frame.position[1],
                        p[2] - frame.position[2],
                    ],
                );
                if *shape == 2 && lp[0].abs() >= (half[0] - inset).max(0.0) {
                    return false;
                }
                let first = if *shape == 2 { 1 } else { 0 };
                let mut sum = 0.0;
                for i in first..3 {
                    let hi = (half[i] - inset).max(1e-6);
                    if half[i] <= inset {
                        return false;
                    }
                    sum += (lp[i] / hi).powi(2);
                }
                sum < 1.0
            }
            Self::Triangle { .. } => false,
        }
    }

    /// Exact intersection between vertical cylinder `Disk((cx, cz), radius) x [y_lo, y_hi]` and `self`.
    fn intersects_cylinder(&self, cx: f64, cz: f64, radius: f64, y_lo: f64, y_hi: f64) -> bool {
        if y_lo > y_hi {
            return false;
        }
        match self {
            Self::AxisAlignedYBox {
                center,
                rot_xz,
                half,
            } => {
                if y_hi < center[1] - half[1] || y_lo > center[1] + half[1] {
                    return false;
                }
                let dx = cx - center[0];
                let dz = cz - center[2];
                let lx = rot_xz[0] * dx + rot_xz[2] * dz;
                let lz = rot_xz[1] * dx + rot_xz[3] * dz;
                let ox = (lx.abs() - half[0]).max(0.0);
                let oz = (lz.abs() - half[2]).max(0.0);
                ox * ox + oz * oz <= radius * radius
            }
            Self::Polyhedron {
                vertices, edges, ..
            } => {
                let mut pts = [[0.0; 2]; 32];
                let mut count = 0usize;
                for v in vertices {
                    if v[1] >= y_lo && v[1] <= y_hi && count < pts.len() {
                        pts[count] = [v[0], v[2]];
                        count += 1;
                    }
                }
                for &(ia, ib) in *edges {
                    let a = vertices[ia];
                    let b = vertices[ib];
                    let dy = b[1] - a[1];
                    if dy.abs() < 1e-12 {
                        continue;
                    }
                    for plane_y in [y_lo, y_hi] {
                        if (a[1] < plane_y && b[1] > plane_y) || (b[1] < plane_y && a[1] > plane_y) {
                            let t = ((plane_y - a[1]) / dy).clamp(0.0, 1.0);
                            if count < pts.len() {
                                pts[count] = [a[0] + t * (b[0] - a[0]), a[2] + t * (b[2] - a[2])];
                                count += 1;
                            }
                        }
                    }
                }
                if count == 0 {
                    return false;
                }
                polygon_disk_intersects(&mut pts[..count], [cx, cz], radius)
            }
            Self::Curved { frame, half, shape } => {
                // Sample vertical segment `[y_lo, y_hi]` at 5 points + exact y-closest projection.
                let samples = 6usize;
                for s in 0..=samples {
                    let y = y_lo + (y_hi - y_lo) * (s as f64 / samples as f64);
                    let lp = mul_rot_t(
                        &frame.rotation,
                        [
                            cx - frame.position[0],
                            y - frame.position[1],
                            cz - frame.position[2],
                        ],
                    );
                    let closest_local = if *shape == 0 {
                        // Sphere / ellipsoid surface approximation via scaled radial projection.
                        let nx = lp[0] / half[0];
                        let ny = lp[1] / half[1];
                        let nz = lp[2] / half[2];
                        let len = (nx * nx + ny * ny + nz * nz).sqrt();
                        if len <= 1.0 {
                            lp
                        } else {
                            [lp[0] / len, lp[1] / len, lp[2] / len]
                        }
                    } else {
                        let clamped_x = lp[0].clamp(-half[0], half[0]);
                        let ny = lp[1] / half[1];
                        let nz = lp[2] / half[2];
                        let len = ny.hypot(nz);
                        if len <= 1.0 {
                            [clamped_x, lp[1], lp[2]]
                        } else {
                            [clamped_x, lp[1] / len, lp[2] / len]
                        }
                    };
                    let rw = mul_rot(&frame.rotation, closest_local);
                    let wx = frame.position[0] + rw[0];
                    let wy = frame.position[1] + rw[1];
                    let wz = frame.position[2] + rw[2];
                    if wy >= y_lo - 0.15
                        && wy <= y_hi + 0.15
                        && (wx - cx).powi(2) + (wz - cz).powi(2) <= radius * radius
                    {
                        return true;
                    }
                }
                false
            }
            Self::Triangle { pts } => {
                let mut clipped = [[0.0; 2]; 12];
                let mut count = 0usize;
                for v in pts {
                    if v[1] >= y_lo && v[1] <= y_hi {
                        clipped[count] = [v[0], v[2]];
                        count += 1;
                    }
                }
                for (ia, ib) in [(0, 1), (1, 2), (2, 0)] {
                    let a = pts[ia];
                    let b = pts[ib];
                    let dy = b[1] - a[1];
                    if dy.abs() < 1e-12 {
                        continue;
                    }
                    for plane_y in [y_lo, y_hi] {
                        if (a[1] < plane_y && b[1] > plane_y) || (b[1] < plane_y && a[1] > plane_y) {
                            let t = ((plane_y - a[1]) / dy).clamp(0.0, 1.0);
                            clipped[count] = [a[0] + t * (b[0] - a[0]), a[2] + t * (b[2] - a[2])];
                            count += 1;
                        }
                    }
                }
                if count == 0 {
                    return false;
                }
                polygon_disk_intersects(&mut clipped[..count], [cx, cz], radius)
            }
        }
    }
}

fn cross_2d(o: [f64; 2], a: [f64; 2], b: [f64; 2]) -> f64 {
    (a[0] - o[0]) * (b[1] - o[1]) - (a[1] - o[1]) * (b[0] - o[0])
}

fn dist_sq_point_segment_2d(p: [f64; 2], a: [f64; 2], b: [f64; 2]) -> f64 {
    let abx = b[0] - a[0];
    let abz = b[1] - a[1];
    let len_sq = abx * abx + abz * abz;
    if len_sq <= 1e-12 {
        return (p[0] - a[0]).powi(2) + (p[1] - a[1]).powi(2);
    }
    let t = (((p[0] - a[0]) * abx + (p[1] - a[1]) * abz) / len_sq).clamp(0.0, 1.0);
    let qx = a[0] + t * abx;
    let qz = a[1] + t * abz;
    (p[0] - qx).powi(2) + (p[1] - qz).powi(2)
}

/// Exact 2D convex-hull vs disk `(center, radius)` overlap test with zero heap allocation.
fn polygon_disk_intersects(pts: &mut [[f64; 2]], center: [f64; 2], radius: f64) -> bool {
    let r2 = radius * radius;
    for p in pts.iter() {
        if (p[0] - center[0]).powi(2) + (p[1] - center[1]).powi(2) <= r2 {
            return true;
        }
    }
    if pts.len() == 1 {
        return false;
    }
    pts.sort_unstable_by(|a, b| a[0].total_cmp(&b[0]).then_with(|| a[1].total_cmp(&b[1])));
    let mut hull = [[0.0; 2]; 34];
    let mut k = 0usize;
    for &p in pts.iter() {
        while k >= 2 && cross_2d(hull[k - 2], hull[k - 1], p) <= 1e-12 {
            k -= 1;
        }
        hull[k] = p;
        k += 1;
    }
    let lower_len = k;
    for &p in pts.iter().rev().skip(1) {
        while k > lower_len && cross_2d(hull[k - 2], hull[k - 1], p) <= 1e-12 {
            k -= 1;
        }
        hull[k] = p;
        k += 1;
    }
    let n = if k > 1 { k - 1 } else { k };
    if n == 1 {
        return (hull[0][0] - center[0]).powi(2) + (hull[0][1] - center[1]).powi(2) <= r2;
    }
    if n == 2 {
        return dist_sq_point_segment_2d(center, hull[0], hull[1]) <= r2;
    }
    let mut inside = true;
    for i in 0..n {
        let a = hull[i];
        let b = hull[(i + 1) % n];
        if dist_sq_point_segment_2d(center, a, b) <= r2 {
            return true;
        }
        if cross_2d(a, b, center) < -1e-9 {
            inside = false;
        }
    }
    inside
}

fn in_workspace_root(
    world: &World,
    id: &str,
    workspace_id: &str,
    memo: &mut HashMap<String, bool>,
) -> bool {
    if id == workspace_id {
        return false;
    }
    let mut cursor = id.to_owned();
    let mut chain = Vec::new();
    let mut steps = 0usize;
    let answer = loop {
        if let Some(&known) = memo.get(&cursor) {
            break known;
        }
        steps += 1;
        if steps > 4096 || !world.nodes.is_live(&cursor) {
            break false;
        }
        let Some(cls) = world.nodes.class_name(&cursor) else {
            break false;
        };
        if cls == "Workspace" {
            break cursor == workspace_id;
        }
        if cls == "WorldModel" {
            break false;
        }
        chain.push(cursor.clone());
        let Some(parent) = world.nodes.live_parent(&cursor) else {
            break false;
        };
        cursor = parent;
    };
    for item in chain {
        memo.insert(item, answer);
    }
    answer
}

fn resolve_cost(costs: &HashMap<String, f64>, label: &str, material: Option<&str>) -> f64 {
    let mut mult = 1.0;
    let label_cost = if !label.is_empty() {
        costs.get(label).copied()
    } else {
        None
    };
    if let Some(lc) = label_cost {
        if lc.is_infinite() {
            return f64::INFINITY;
        }
        mult *= lc;
    }
    if let Some(mat) = material {
        if let Some(&mc) = costs.get(mat) {
            if mc.is_infinite() {
                return f64::INFINITY;
            }
            mult *= mc;
        } else if mat == "Water" {
            mult *= 4.0;
        }
    }
    mult
}

struct NavWorld {
    solids: Vec<SolidObstacle>,
    zones: Vec<ModifierZone>,
    bucket_origin: [f64; 2],
    bucket_dims: [usize; 2],
    solid_buckets: Vec<Vec<u16>>,
    zone_buckets: Vec<Vec<u16>>,
}

impl NavWorld {
    fn build(
        ctx: &WorldRef,
        params: &AgentParameters,
        query_bounds: Bounds,
    ) -> Option<Self> {
        let world = ctx.borrow();
        let workspace_id = world
            .services
            .get("Workspace")
            .filter(|id| world.nodes.is_live(id))
            .cloned()
            .or_else(|| world.nodes.first_live_id_of_class("Workspace"))?;

        let mut ws_memo: HashMap<String, bool> = HashMap::new();
        let mut is_basepart_cache: HashMap<String, bool> = HashMap::new();

        // 1. Discover live PathfindingModifiers in Workspace without materializing stubs.
        let mut part_modifiers: HashMap<String, ModifierInfo> = HashMap::new();
        let mut model_modifiers: HashMap<String, ModifierInfo> = HashMap::new();
        let mod_ids: Vec<String> = world
            .nodes
            .matching_class_ids(|c| c == "PathfindingModifier")
            .map(str::to_owned)
            .collect();
        for mod_id in mod_ids {
            if !in_workspace_root(&world, &mod_id, &workspace_id, &mut ws_memo) {
                continue;
            }
            let pass_through = read_prop_non_materializing(
                &world,
                &mod_id,
                "PathfindingModifier",
                "PassThrough",
            )
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
            let mut label =
                read_prop_non_materializing(&world, &mod_id, "PathfindingModifier", "Label")
                    .and_then(|v| v.as_str().map(str::to_owned))
                    .unwrap_or_default();
            if label.len() > MAX_LABEL_BYTES {
                label.truncate(MAX_LABEL_BYTES);
            }
            let info = ModifierInfo {
                pass_through,
                label,
            };
            if let Some(parent_id) = world.nodes.live_parent(&mod_id) {
                if let Some(p_cls) = world.nodes.class_name(&parent_id) {
                    let is_bp = *is_basepart_cache
                        .entry(p_cls.to_owned())
                        .or_insert_with(|| {
                            p_cls != "Terrain"
                                && (p_cls == "BasePart"
                                    || world::class_chain(p_cls).iter().any(|c| c == "BasePart"))
                        });
                    if is_bp {
                        part_modifiers.insert(parent_id, info);
                    } else if p_cls != "Workspace" {
                        model_modifiers.insert(parent_id, info);
                    }
                }
            }
        }

        let expanded_bounds = Bounds {
            low: [
                query_bounds.low[0] - params.radius - 2.0,
                query_bounds.low[1] - 16.0,
                query_bounds.low[2] - params.radius - 2.0,
            ],
            high: [
                query_bounds.high[0] + params.radius + 2.0,
                query_bounds.high[1] + params.height + 16.0,
                query_bounds.high[2] + params.radius + 2.0,
            ],
        };

        let mut solids = Vec::new();
        let mut zones = Vec::new();

        for id in world.nodes.ids() {
            if solids.len() >= MAX_OBSTACLES_IN_QUERY {
                break;
            }
            if !world.nodes.is_live(id) {
                continue;
            }
            let Some(cls) = world.nodes.class_name(id) else {
                continue;
            };
            if cls == "Terrain" {
                if !in_workspace_root(&world, id, &workspace_id, &mut ws_memo) {
                    continue;
                }
                Self::collect_terrain(
                    &world,
                    id,
                    &params.costs,
                    &expanded_bounds,
                    &mut solids,
                );
                continue;
            }
            let is_bp = if let Some(&cached) = is_basepart_cache.get(cls) {
                cached
            } else {
                let v = cls == "BasePart"
                    || world::class_chain(cls).iter().any(|c| c == "BasePart");
                is_basepart_cache.insert(cls.to_owned(), v);
                v
            };
            if !is_bp || !in_workspace_root(&world, id, &workspace_id, &mut ws_memo) {
                continue;
            }

            let modifier = part_modifiers.get(id).cloned().or_else(|| {
                if model_modifiers.is_empty() {
                    return None;
                }
                let mut cur = world.nodes.live_parent(id);
                let mut depth = 0;
                while let Some(pid) = cur {
                    if let Some(m) = model_modifiers.get(&pid) {
                        return Some(m.clone());
                    }
                    depth += 1;
                    if depth > 32 || pid == workspace_id {
                        break;
                    }
                    cur = world.nodes.live_parent(&pid);
                }
                None
            });

            let can_collide = read_prop_non_materializing(&world, id, cls, "CanCollide")
                .and_then(|v| v.as_bool())
                .unwrap_or(true);
            let pass_through = modifier.as_ref().is_some_and(|m| m.pass_through);
            if !can_collide && modifier.is_none() {
                continue;
            }

            let Some(size_json) = read_prop_non_materializing(&world, id, cls, "Size") else {
                continue;
            };
            let Some(size) = parse_size(&size_json) else {
                continue;
            };
            let Some(cf_json) = read_prop_non_materializing(&world, id, cls, "CFrame") else {
                continue;
            };
            let Some(frame) = parse_cframe(&cf_json) else {
                continue;
            };

            let half = [size[0] * 0.5, size[1] * 0.5, size[2] * 0.5];
            // Fast bounding-sphere / conservative extent pre-cull before building vertices.
            let max_extent = half[0] + half[1] + half[2];
            if frame.position[0] + max_extent < expanded_bounds.low[0]
                || frame.position[0] - max_extent > expanded_bounds.high[0]
                || frame.position[1] + max_extent < expanded_bounds.low[1]
                || frame.position[1] - max_extent > expanded_bounds.high[1]
                || frame.position[2] + max_extent < expanded_bounds.low[2]
                || frame.position[2] - max_extent > expanded_bounds.high[2]
            {
                continue;
            }

            let shape = if cls == "Part" {
                read_prop_non_materializing(&world, id, cls, "Shape")
                    .and_then(|v| {
                        v.get("$enum")
                            .and_then(|e| e.get("value"))
                            .and_then(Json::as_i64)
                    })
                    .unwrap_or(1)
            } else {
                match cls {
                    "WedgePart" => 3,
                    "CornerWedgePart" => 4,
                    _ => 1,
                }
            };

            let (bounds, geom) = build_shape_geometry(frame, half, shape);
            if !bounds.overlaps(&expanded_bounds) {
                continue;
            }

            let mat_name = read_prop_non_materializing(&world, id, cls, "Material")
                .and_then(|v| material_name_from_json(&v));
            let label = modifier
                .as_ref()
                .map(|m| m.label.clone())
                .unwrap_or_default();
            let cost_mult = resolve_cost(&params.costs, &label, mat_name.as_deref());

            if pass_through || !can_collide {
                if (!label.is_empty() || cost_mult != 1.0) && zones.len() < MAX_OBSTACLES_IN_QUERY {
                    zones.push(ModifierZone {
                        bounds,
                        geom,
                        cost_mult,
                        label,
                    });
                }
            } else {
                solids.push(SolidObstacle {
                    bounds,
                    geom,
                    cost_mult,
                    label,
                    is_truss: cls == "TrussPart",
                });
            }
        }
        drop(world);

        let origin_x = expanded_bounds.low[0];
        let origin_z = expanded_bounds.low[2];
        let nx = (((expanded_bounds.high[0] - origin_x) / BUCKET_SIZE).ceil() as usize).clamp(1, 256);
        let nz = (((expanded_bounds.high[2] - origin_z) / BUCKET_SIZE).ceil() as usize).clamp(1, 256);
        let mut solid_buckets = vec![Vec::new(); nx * nz];
        let mut zone_buckets = vec![Vec::new(); nx * nz];

        let pad = params.radius + 0.5;
        for (idx, obs) in solids.iter().enumerate() {
            let Ok(idx16) = u16::try_from(idx) else { break };
            let bx0 = (((obs.bounds.low[0] - pad - origin_x) / BUCKET_SIZE).floor().max(0.0) as usize)
                .min(nx - 1);
            let bx1 = (((obs.bounds.high[0] + pad - origin_x) / BUCKET_SIZE).floor().max(0.0) as usize)
                .min(nx - 1);
            let bz0 = (((obs.bounds.low[2] - pad - origin_z) / BUCKET_SIZE).floor().max(0.0) as usize)
                .min(nz - 1);
            let bz1 = (((obs.bounds.high[2] + pad - origin_z) / BUCKET_SIZE).floor().max(0.0) as usize)
                .min(nz - 1);
            for bx in bx0..=bx1 {
                for bz in bz0..=bz1 {
                    solid_buckets[bx * nz + bz].push(idx16);
                }
            }
        }
        for (idx, zone) in zones.iter().enumerate() {
            let Ok(idx16) = u16::try_from(idx) else { break };
            let bx0 = (((zone.bounds.low[0] - pad - origin_x) / BUCKET_SIZE).floor().max(0.0) as usize)
                .min(nx - 1);
            let bx1 = (((zone.bounds.high[0] + pad - origin_x) / BUCKET_SIZE).floor().max(0.0) as usize)
                .min(nx - 1);
            let bz0 = (((zone.bounds.low[2] - pad - origin_z) / BUCKET_SIZE).floor().max(0.0) as usize)
                .min(nz - 1);
            let bz1 = (((zone.bounds.high[2] + pad - origin_z) / BUCKET_SIZE).floor().max(0.0) as usize)
                .min(nz - 1);
            for bx in bx0..=bx1 {
                for bz in bz0..=bz1 {
                    zone_buckets[bx * nz + bz].push(idx16);
                }
            }
        }

        Some(Self {
            solids,
            zones,
            bucket_origin: [origin_x, origin_z],
            bucket_dims: [nx, nz],
            solid_buckets,
            zone_buckets,
        })
    }

    fn collect_terrain(
        world: &World,
        id: &str,
        costs: &HashMap<String, f64>,
        expanded_bounds: &Bounds,
        solids: &mut Vec<SolidObstacle>,
    ) {
        let Some(data) = read_prop_non_materializing(world, id, "Terrain", "CollisionGeometry")
        else {
            return;
        };
        match data.get("kind").and_then(Json::as_str) {
            Some("voxel_grid") => {
                let read_v3 = |key: &str| -> Option<[f64; 3]> {
                    let a = data.get(key)?.as_array()?;
                    if a.len() != 3 {
                        return None;
                    }
                    Some([a[0].as_f64()?, a[1].as_f64()?, a[2].as_f64()?])
                };
                let Some(origin) = read_v3("origin") else {
                    return;
                };
                let Some(cell_size) = read_v3("cell_size") else {
                    return;
                };
                if cell_size.iter().any(|&c| !c.is_finite() || c <= 0.0) {
                    return;
                }
                let Some(dims) = data.get("dimensions").and_then(Json::as_array) else {
                    return;
                };
                if dims.len() != 3 {
                    return;
                }
                let (Some(sx), Some(sy), Some(sz)) = (
                    dims[0].as_u64(),
                    dims[1].as_u64(),
                    dims[2].as_u64(),
                ) else {
                    return;
                };
                let (sx, sy, sz) = (sx as usize, sy as usize, sz as usize);
                let Some(total) = sx.checked_mul(sy).and_then(|n| n.checked_mul(sz)) else {
                    return;
                };
                if total == 0 || total > 1_000_000 {
                    return;
                }
                let Some(occ) = data
                    .get("occupancy")
                    .and_then(Json::as_array)
                    .filter(|a| a.len() == total)
                else {
                    return;
                };
                let materials = data.get("materials").and_then(Json::as_array);
                let common_mat = data.get("material");
                let half = [cell_size[0] * 0.5, cell_size[1] * 0.5, cell_size[2] * 0.5];

                // Restrict index ranges to expanded_bounds so large voxel grids stay O(local).
                let ix0 = (((expanded_bounds.low[0] - origin[0]) / cell_size[0]).floor().max(0.0)
                    as usize)
                    .min(sx);
                let ix1 = (((expanded_bounds.high[0] - origin[0]) / cell_size[0]).ceil().max(0.0)
                    as usize)
                    .min(sx);
                let iy0 = (((expanded_bounds.low[1] - origin[1]) / cell_size[1]).floor().max(0.0)
                    as usize)
                    .min(sy);
                let iy1 = (((expanded_bounds.high[1] - origin[1]) / cell_size[1]).ceil().max(0.0)
                    as usize)
                    .min(sy);
                let iz0 = (((expanded_bounds.low[2] - origin[2]) / cell_size[2]).floor().max(0.0)
                    as usize)
                    .min(sz);
                let iz1 = (((expanded_bounds.high[2] - origin[2]) / cell_size[2]).ceil().max(0.0)
                    as usize)
                    .min(sz);

                for ix in ix0..ix1 {
                    for iy in iy0..iy1 {
                        for iz in iz0..iz1 {
                            if solids.len() >= MAX_OBSTACLES_IN_QUERY {
                                return;
                            }
                            let flat = ix * sy * sz + iy * sz + iz;
                            if occ[flat].as_bool() != Some(true) {
                                continue;
                            }
                            let mat_name = materials
                                .and_then(|m| m.get(flat))
                                .or(common_mat)
                                .and_then(material_name_from_json);
                            let cost_mult = resolve_cost(costs, "", mat_name.as_deref());
                            let center = [
                                origin[0] + cell_size[0] * (ix as f64 + 0.5),
                                origin[1] + cell_size[1] * (iy as f64 + 0.5),
                                origin[2] + cell_size[2] * (iz as f64 + 0.5),
                            ];
                            let bounds = Bounds {
                                low: [center[0] - half[0], center[1] - half[1], center[2] - half[2]],
                                high: [center[0] + half[0], center[1] + half[1], center[2] + half[2]],
                            };
                            solids.push(SolidObstacle {
                                bounds,
                                geom: ShapeGeometry::AxisAlignedYBox {
                                    center,
                                    rot_xz: [1.0, 0.0, 0.0, 1.0],
                                    half,
                                },
                                cost_mult,
                                label: String::new(),
                                is_truss: false,
                            });
                        }
                    }
                }
            }
            Some("triangle_mesh") => {
                let Some(verts_json) = data
                    .get("vertices")
                    .and_then(Json::as_array)
                    .filter(|v| !v.is_empty() && v.len() <= 65_536)
                else {
                    return;
                };
                let Some(faces_json) = data
                    .get("indices")
                    .or_else(|| data.get("triangles"))
                    .or_else(|| data.get("faces"))
                    .and_then(Json::as_array)
                else {
                    return;
                };
                let mut verts = Vec::with_capacity(verts_json.len());
                for v in verts_json {
                    let Some(a) = v.as_array().filter(|a| a.len() == 3) else {
                        return;
                    };
                    let (Some(x), Some(y), Some(z)) =
                        (a[0].as_f64(), a[1].as_f64(), a[2].as_f64())
                    else {
                        return;
                    };
                    verts.push([x, y, z]);
                }
                let mat_name = data.get("material").and_then(material_name_from_json);
                let cost_mult = resolve_cost(costs, "", mat_name.as_deref());
                for face in faces_json.iter().take(MAX_TERRAIN_TRIANGLES) {
                    if solids.len() >= MAX_OBSTACLES_IN_QUERY {
                        break;
                    }
                    let Some(f) = face.as_array().filter(|f| f.len() == 3) else {
                        continue;
                    };
                    let (Some(i0), Some(i1), Some(i2)) =
                        (f[0].as_u64(), f[1].as_u64(), f[2].as_u64())
                    else {
                        continue;
                    };
                    let (i0, i1, i2) = (i0 as usize, i1 as usize, i2 as usize);
                    if i0 >= verts.len() || i1 >= verts.len() || i2 >= verts.len() {
                        continue;
                    }
                    let pts = [verts[i0], verts[i1], verts[i2]];
                    let mut low = pts[0];
                    let mut high = pts[0];
                    for p in &pts[1..] {
                        for k in 0..3 {
                            low[k] = low[k].min(p[k]);
                            high[k] = high[k].max(p[k]);
                        }
                    }
                    low[1] -= 0.15;
                    let bounds = Bounds { low, high };
                    if bounds.overlaps(expanded_bounds) {
                        solids.push(SolidObstacle {
                            bounds,
                            geom: ShapeGeometry::Triangle { pts },
                            cost_mult,
                            label: String::new(),
                            is_truss: false,
                        });
                    }
                }
            }
            _ => {}
        }
    }

    fn bucket_index(&self, x: f64, z: f64) -> Option<usize> {
        let fx = (x - self.bucket_origin[0]) / BUCKET_SIZE;
        let fz = (z - self.bucket_origin[1]) / BUCKET_SIZE;
        if fx < 0.0 || fz < 0.0 {
            return None;
        }
        let bx = fx as usize;
        let bz = fz as usize;
        if bx >= self.bucket_dims[0] || bz >= self.bucket_dims[1] {
            return None;
        }
        Some(bx * self.bucket_dims[1] + bz)
    }

    fn point_inside_solid(&self, p: [f64; 3], params: &AgentParameters) -> bool {
        let Some(bidx) = self.bucket_index(p[0], p[2]) else {
            return false;
        };
        for &obs_idx in &self.solid_buckets[bidx] {
            let obs = &self.solids[obs_idx as usize];
            if p[0] < obs.bounds.low[0]
                || p[0] > obs.bounds.high[0]
                || p[1] < obs.bounds.low[1]
                || p[1] > obs.bounds.high[1]
                || p[2] < obs.bounds.low[2]
                || p[2] > obs.bounds.high[2]
            {
                continue;
            }
            if !obs.geom.contains_interior_point(p, 0.05) {
                continue;
            }
            // Tolerate p slightly below a walkable floor top (e.g. floor.Position = 0, Size.Y = 1, p.Y = 0).
            if let Some((_, y_top)) = obs.geom.vertical_span_at(p[0], p[2]) {
                if y_top - p[1] <= 0.55
                    && self.evaluate_standing(p[0], y_top, p[2], params).is_some()
                {
                    continue;
                }
            }
            return true;
        }
        false
    }

    /// Check whether an agent can stand at `(x, floor_y, z)`, returning `(cost_mult, label)`.
    fn evaluate_standing(
        &self,
        x: f64,
        floor_y: f64,
        z: f64,
        params: &AgentParameters,
    ) -> Option<(f64, String)> {
        let Some(bidx) = self.bucket_index(x, z) else {
            return None;
        };
        let step_band = STEP_CLIMB.min(params.height * 0.6);
        let head_y = floor_y + params.height;

        // 1. Check solid clearance above floor_y.
        let mut best_floor_cost = None::<(f64, usize)>;
        for &obs_idx in &self.solid_buckets[bidx] {
            let obs = &self.solids[obs_idx as usize];
            // Check if this obstacle supports `(x, floor_y, z)` right under the center.
            if x >= obs.bounds.low[0] - 1e-4
                && x <= obs.bounds.high[0] + 1e-4
                && z >= obs.bounds.low[2] - 1e-4
                && z <= obs.bounds.high[2] + 1e-4
            {
                if let Some((y_bot, y_top)) = obs.geom.vertical_span_at(x, z) {
                    // Reject if center `(x, z)` is embedded inside this solid above `floor_y + 0.08`.
                    if y_top > floor_y + 0.08 && y_bot < head_y - 0.02 {
                        return None;
                    }
                    if (y_top - floor_y).abs() <= 0.12 {
                        if obs.cost_mult.is_infinite() {
                            return None;
                        }
                        if best_floor_cost
                            .as_ref()
                            .is_none_or(|(c, _)| obs.cost_mult > *c)
                        {
                            best_floor_cost = Some((obs.cost_mult, obs_idx as usize));
                        }
                    }
                }
            }

            // Full AgentRadius check above `floor_y + step_band` (catches all walls > 2.5 studs & ceilings).
            let upper_lo = floor_y + step_band + 0.02;
            if upper_lo < head_y
                && obs.bounds.high[1] >= upper_lo
                && obs.bounds.low[1] <= head_y
                && obs
                    .geom
                    .intersects_cylinder(x, z, params.radius - 0.02, upper_lo, head_y - 0.02)
            {
                return None;
            }

            // Floating overhang check: any obstacle not resting near/below `floor_y` blocks low body too.
            if obs.bounds.low[1] > floor_y + 0.25
                && obs.bounds.low[1] <= upper_lo
                && obs.geom.intersects_cylinder(
                    x,
                    z,
                    params.radius - 0.02,
                    floor_y + 0.08,
                    head_y - 0.02,
                )
            {
                return None;
            }
        }

        let (mut cost_mult, floor_obs_idx) = best_floor_cost?;
        let mut label = self.solids[floor_obs_idx].label.clone();

        // 2. Check overlapping PathfindingModifier zones (`PassThrough = true` or `CanCollide = false`).
        for &zone_idx in &self.zone_buckets[bidx] {
            let zone = &self.zones[zone_idx as usize];
            if zone.bounds.high[1] < floor_y - 0.1 || zone.bounds.low[1] > head_y {
                continue;
            }
            if zone.geom.intersects_cylinder(
                x,
                z,
                (params.radius * 0.5).max(0.25),
                floor_y - 0.05,
                head_y,
            ) {
                if zone.cost_mult.is_infinite() {
                    return None;
                }
                cost_mult *= zone.cost_mult;
                if !zone.label.is_empty() {
                    label.clone_from(&zone.label);
                }
            }
        }

        Some((cost_mult, label))
    }

    /// Check pure airborne cylinder clearance `[y_lo, y_hi]` at `(x, z, radius)` (used for jumps & drops).
    fn cylinder_air_clear(
        &self,
        x: f64,
        z: f64,
        radius: f64,
        y_lo: f64,
        y_hi: f64,
    ) -> bool {
        let Some(bidx) = self.bucket_index(x, z) else {
            return false;
        };
        let r = (radius - 0.02).max(0.05);
        for &obs_idx in &self.solid_buckets[bidx] {
            let obs = &self.solids[obs_idx as usize];
            if obs.bounds.high[1] < y_lo || obs.bounds.low[1] > y_hi {
                continue;
            }
            if obs.geom.intersects_cylinder(x, z, r, y_lo, y_hi) {
                return false;
            }
        }
        for &zone_idx in &self.zone_buckets[bidx] {
            let zone = &self.zones[zone_idx as usize];
            if !zone.cost_mult.is_infinite()
                || zone.bounds.high[1] < y_lo
                || zone.bounds.low[1] > y_hi
            {
                continue;
            }
            if zone.geom.intersects_cylinder(x, z, r * 0.5, y_lo, y_hi) {
                return false;
            }
        }
        true
    }

    fn touches_truss(&self, x: f64, z: f64, radius: f64, y_lo: f64, y_hi: f64) -> Option<Bounds> {
        let bidx = self.bucket_index(x, z)?;
        for &obs_idx in &self.solid_buckets[bidx] {
            let obs = &self.solids[obs_idx as usize];
            if obs.is_truss
                && obs.bounds.high[1] >= y_lo
                && obs.bounds.low[1] <= y_hi
                && obs.geom.intersects_cylinder(x, z, radius + 0.75, y_lo, y_hi)
            {
                return Some(obs.bounds);
            }
        }
        None
    }

    /// Gather up to `MAX_LAYERS_PER_CELL` distinct walkable floor layers at `(x, z)`, sorted ascending by Y.
    fn layers_at(&self, x: f64, z: f64, params: &AgentParameters) -> ColumnLayers {
        let Some(bidx) = self.bucket_index(x, z) else {
            return ColumnLayers::default();
        };
        let mut candidate_ys = [0.0; 24];
        let mut cand_len = 0usize;
        for &obs_idx in &self.solid_buckets[bidx] {
            let obs = &self.solids[obs_idx as usize];
            if x < obs.bounds.low[0] - 1e-4
                || x > obs.bounds.high[0] + 1e-4
                || z < obs.bounds.low[2] - 1e-4
                || z > obs.bounds.high[2] + 1e-4
            {
                continue;
            }
            if let Some((_, y_top)) = obs.geom.vertical_span_at(x, z) {
                if cand_len < candidate_ys.len() {
                    candidate_ys[cand_len] = y_top;
                    cand_len += 1;
                }
            }
        }
        if cand_len == 0 {
            return ColumnLayers::default();
        }
        candidate_ys[..cand_len].sort_unstable_by(|a, b| a.total_cmp(b));
        let mut out = ColumnLayers::default();
        // Deduplicate close surfaces (preferring the highest surface within 0.4 studs).
        let mut i = 0;
        while i < cand_len {
            let mut y = candidate_ys[i];
            while i + 1 < cand_len && candidate_ys[i + 1] - y <= 0.4 {
                i += 1;
                y = candidate_ys[i];
            }
            if let Some((cost, label)) = self.evaluate_standing(x, y, z, params) {
                if (out.len as usize) < MAX_LAYERS_PER_CELL {
                    out.items[out.len as usize] = FloorLayer {
                        y: y as f32,
                        cost: cost as f32,
                        label,
                    };
                    out.len += 1;
                }
            }
            i += 1;
        }
        out
    }

    /// Resolve a query endpoint (`start` or `finish`) onto a walkable surface beneath/near `p`.
    fn snap_endpoint(
        &self,
        p: [f64; 3],
        params: &AgentParameters,
    ) -> Result<([f64; 3], f64, String), EndpointFailure> {
        if self.point_inside_solid(p, params) {
            return Err(EndpointFailure::NotEmpty);
        }

        let max_drop_snap = params.height.max(5.0) + 6.0;
        let find_floor_at = |qx: f64, qz: f64| -> Option<(f64, Option<(f64, String)>)> {
            let bidx = self.bucket_index(qx, qz)?;
            let mut best_y = None::<f64>;
            for &obs_idx in &self.solid_buckets[bidx] {
                let obs = &self.solids[obs_idx as usize];
                if qx < obs.bounds.low[0] - 1e-4
                    || qx > obs.bounds.high[0] + 1e-4
                    || qz < obs.bounds.low[2] - 1e-4
                    || qz > obs.bounds.high[2] + 1e-4
                {
                    continue;
                }
                if let Some((_, y_top)) = obs.geom.vertical_span_at(qx, qz) {
                    if y_top <= p[1] + 1.0
                        && p[1] - y_top <= max_drop_snap
                        && best_y.is_none_or(|prev| y_top > prev)
                    {
                        best_y = Some(y_top);
                    }
                }
            }
            let floor_y = best_y?;
            let standing = self.evaluate_standing(qx, floor_y, qz, params);
            Some((floor_y, standing))
        };

        let mut had_blocked_floor = false;
        if let Some((fy, standing)) = find_floor_at(p[0], p[2]) {
            if let Some((cost, label)) = standing {
                return Ok(([p[0], fy, p[2]], cost, label));
            }
            had_blocked_floor = true;
        }

        // Try slight horizontal nudge up to `params.radius` if endpoint is right next to a wall/ledge edge.
        let r_try = params.radius.min(2.0);
        for scale in [0.4, 0.85] {
            let d = r_try * scale;
            for (dx, dz) in [
                (d, 0.0),
                (-d, 0.0),
                (0.0, d),
                (0.0, -d),
                (d * 0.7, d * 0.7),
                (d * 0.7, -d * 0.7),
                (-d * 0.7, d * 0.7),
                (-d * 0.7, -d * 0.7),
            ] {
                let qx = p[0] + dx;
                let qz = p[2] + dz;
                if let Some((fy, Some((cost, label)))) = find_floor_at(qx, qz) {
                    // Only nudge if the floor itself wasn't deliberately marked impassable at exact `p`.
                    if had_blocked_floor {
                        // Distinguish wall-overlap nudge from standing inside an impassable zone.
                        let bidx = self.bucket_index(p[0], p[2]).unwrap();
                        let in_inf_zone = self.zone_buckets[bidx].iter().any(|&zi| {
                            let z = &self.zones[zi as usize];
                            z.cost_mult.is_infinite()
                                && z.geom.intersects_cylinder(
                                    p[0],
                                    p[2],
                                    0.1,
                                    fy - 0.1,
                                    fy + params.height,
                                )
                        });
                        if in_inf_zone {
                            return Err(EndpointFailure::NoFloor);
                        }
                    }
                    return Ok(([qx, fy, qz], cost, label));
                }
            }
        }

        if had_blocked_floor {
            // Check if blocked specifically by a solid wall vs an impassable modifier cost.
            if let Some(bidx) = self.bucket_index(p[0], p[2]) {
                let step_band = STEP_CLIMB.min(params.height * 0.6);
                let hits_wall = self.solid_buckets[bidx].iter().any(|&oi| {
                    let obs = &self.solids[oi as usize];
                    obs.geom.intersects_cylinder(
                        p[0],
                        p[2],
                        params.radius - 0.02,
                        p[1] - 0.5 + step_band,
                        p[1] + params.height,
                    )
                });
                if hits_wall {
                    return Err(EndpointFailure::NotEmpty);
                }
            }
        }
        Err(EndpointFailure::NoFloor)
    }
}

enum EndpointFailure {
    NotEmpty,
    NoFloor,
}

#[derive(Clone, Default)]
struct FloorLayer {
    y: f32,
    cost: f32,
    label: String,
}

#[derive(Clone, Default)]
struct ColumnLayers {
    items: [FloorLayer; MAX_LAYERS_PER_CELL],
    len: u8,
}

// ---------------------------------------------------------------------------
// Bounded 3D Grid A* Search + Jump + Smoothing + Subdivision
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
struct NodeKey {
    gx: i16,
    gz: i16,
    layer: u8,
}

#[derive(Clone, Copy)]
struct HeapEntry {
    f_bits: u32,
    node_idx: u32,
}

impl PartialEq for HeapEntry {
    fn eq(&self, other: &Self) -> bool {
        self.f_bits == other.f_bits && self.node_idx == other.node_idx
    }
}
impl Eq for HeapEntry {}

impl PartialOrd for HeapEntry {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}
impl Ord for HeapEntry {
    fn cmp(&self, other: &Self) -> Ordering {
        f32::from_bits(other.f_bits)
            .total_cmp(&f32::from_bits(self.f_bits))
            .then_with(|| other.node_idx.cmp(&self.node_idx))
    }
}

#[derive(Clone, Copy)]
struct SearchNode {
    key: NodeKey,
    parent: u32,
    g: f32,
    edge_action: u8, // ACTION_WALK or ACTION_JUMP (action taken FROM parent TO this node)
    closed: bool,
}

struct RawNode {
    pos: [f64; 3],
    action: i32, // action taken WHEN LEAVING this node (takeoff!)
    cost: f64,
    label: String,
}

fn check_walk_step(
    nav: &NavWorld,
    params: &AgentParameters,
    p1: [f64; 3],
    p2: [f64; 3],
) -> bool {
    let dy = p2[1] - p1[1];
    if dy > STEP_CLIMB + 1e-4 || dy < -MAX_SAFE_DROP {
        return false;
    }
    let dist_xz = (p2[0] - p1[0]).hypot(p2[2] - p1[2]);
    let samples = ((dist_xz / (params.radius * 0.6).clamp(0.45, 1.0)).ceil() as usize).max(2);
    let step_band = STEP_CLIMB.min(params.height * 0.6);

    if dy >= -STEP_CLIMB - 1e-4 {
        // Walk on flat, ramp, or stairs (`|dy| <= 2.5`).
        for i in 1..samples {
            let t = i as f64 / samples as f64;
            let sx = p1[0] + t * (p2[0] - p1[0]);
            let sz = p1[2] + t * (p2[2] - p1[2]);
            let interp_y = p1[1] + t * dy;
            // Ensure upper body cylinder is clear all along the step (prevents thin-wall tunneling & corner clipping).
            if !nav.cylinder_air_clear(
                sx,
                sz,
                params.radius,
                interp_y.max(p1[1].min(p2[1])) + step_band + 0.02,
                interp_y.max(p1[1].max(p2[1])) + params.height - 0.02,
            ) {
                return false;
            }
            // Ensure continuous floor support beneath the step (no walking over open chasms!).
            let layers = nav.layers_at(sx, sz, params);
            let supported = (0..layers.len as usize).any(|li| {
                let ly = layers.items[li].y as f64;
                (ly - interp_y).abs() <= STEP_CLIMB + 0.35
            });
            if !supported {
                return false;
            }
        }
        true
    } else {
        // Safe ledge drop-down (`-48 <= dy < -2.5`): translate horizontally at `p1.y` then drop at `p2`.
        for i in 1..=samples {
            let t = i as f64 / samples as f64;
            let sx = p1[0] + t * (p2[0] - p1[0]);
            let sz = p1[2] + t * (p2[2] - p1[2]);
            if !nav.cylinder_air_clear(
                sx,
                sz,
                params.radius,
                p1[1] + step_band + 0.02,
                p1[1] + params.height - 0.02,
            ) {
                return false;
            }
        }
        nav.cylinder_air_clear(
            p2[0],
            p2[2],
            params.radius,
            p2[1] + step_band + 0.02,
            p1[1] + params.height - 0.02,
        )
    }
}

fn check_jump_arc(
    nav: &NavWorld,
    params: &AgentParameters,
    p1: [f64; 3],
    p2: [f64; 3],
) -> bool {
    let dy = p2[1] - p1[1];
    if dy > MAX_JUMP_HEIGHT + 1e-3 || dy < -MAX_SAFE_DROP {
        return false;
    }
    let dist_xz = (p2[0] - p1[0]).hypot(p2[2] - p1[2]);
    let max_jump_dist = (9.0 + 2.0 * params.radius).min(14.0);
    if dist_xz < 1e-4 || dist_xz > max_jump_dist {
        return false;
    }

    let step_band = STEP_CLIMB.min(params.height * 0.6);
    let max_foot_y = p1[1] + MAX_JUMP_HEIGHT;
    let min_foot_y = p1[1].max(p2[1]);
    if min_foot_y > max_foot_y + 1e-3 {
        return false;
    }

    // Try candidate clearance heights from lowest needed up to `p1[1] + MAX_JUMP_HEIGHT` (`7.2` studs).
    let samples = ((dist_xz / (params.radius * 0.5).clamp(0.45, 0.9)).ceil() as usize).max(3);
    for step_idx in 0..=6 {
        let y_clear = min_foot_y + (max_foot_y - min_foot_y) * (step_idx as f64 / 6.0);
        // 1. Ascent at takeoff `(p1.x, p1.z)`.
        if !nav.cylinder_air_clear(
            p1[0],
            p1[2],
            params.radius,
            p1[1] + step_band + 0.02,
            y_clear + params.height - 0.02,
        ) {
            // Higher `y_clear` will only require MORE vertical headroom at takeoff, so stop early if ceiling hit!
            let hits_overhead = !nav.cylinder_air_clear(
                p1[0],
                p1[2],
                params.radius,
                y_clear + 0.1,
                y_clear + params.height - 0.02,
            );
            if hits_overhead {
                return false;
            }
            continue;
        }
        // 2. Descent at landing `(p2.x, p2.z)`.
        if !nav.cylinder_air_clear(
            p2[0],
            p2[2],
            params.radius,
            p2[1] + step_band + 0.02,
            y_clear + params.height - 0.02,
        ) {
            continue;
        }
        // 3. Horizontal flight across `(p1.x, p1.z) -> (p2.x, p2.z)` at `y_clear`.
        let mut flight_ok = true;
        for i in 1..samples {
            let t = i as f64 / samples as f64;
            let sx = p1[0] + t * (p2[0] - p1[0]);
            let sz = p1[2] + t * (p2[2] - p1[2]);
            if !nav.cylinder_air_clear(
                sx,
                sz,
                params.radius,
                y_clear + 0.03,
                y_clear + params.height - 0.02,
            ) {
                flight_ok = false;
                break;
            }
        }
        if flight_ok {
            return true;
        }
    }
    false
}

fn check_climb_step(
    nav: &NavWorld,
    params: &AgentParameters,
    p1: [f64; 3],
    p2: [f64; 3],
) -> bool {
    let dy = p2[1] - p1[1];
    let dist_xz = (p2[0] - p1[0]).hypot(p2[2] - p1[2]);
    if dy <= STEP_CLIMB || dy > 36.0 || dist_xz > params.radius * 2.0 + 3.0 {
        return false;
    }
    let Some(truss_bounds) = nav.touches_truss(p1[0], p1[2], params.radius, p1[1], p1[1] + params.height) else {
        return false;
    };
    truss_bounds.low[1] <= p1[1] + 2.0 && truss_bounds.high[1] >= p2[1] - 1.5
}

fn run_compute(
    ctx: &WorldRef,
    params: &AgentParameters,
    start: [f64; 3],
    finish: [f64; 3],
    max_distance: f64,
    smooth: bool,
) -> (PathStatusKind, Vec<ComputedWaypoint>) {
    let total_dist = ((finish[0] - start[0]).powi(2)
        + (finish[1] - start[1]).powi(2)
        + (finish[2] - start[2]).powi(2))
    .sqrt();
    if total_dist > max_distance {
        return (PathStatusKind::ClosestOutOfRange, Vec::new());
    }

    let dist_xz = (finish[0] - start[0]).hypot(finish[2] - start[2]);
    let margin = (dist_xz * 0.6 + 32.0).clamp(32.0, 256.0);
    let query_bounds = Bounds {
        low: [
            start[0].min(finish[0]) - margin,
            start[1].min(finish[1]) - MAX_SAFE_DROP - 16.0,
            start[2].min(finish[2]) - margin,
        ],
        high: [
            start[0].max(finish[0]) + margin,
            start[1].max(finish[1]) + MAX_JUMP_HEIGHT + 32.0,
            start[2].max(finish[2]) + margin,
        ],
    };

    let Some(nav) = NavWorld::build(ctx, params, query_bounds) else {
        return (PathStatusKind::NoPath, Vec::new());
    };

    let (start_snapped, start_cost, start_label) = match nav.snap_endpoint(start, params) {
        Ok(v) => v,
        Err(EndpointFailure::NotEmpty) => return (PathStatusKind::FailStartNotEmpty, Vec::new()),
        Err(EndpointFailure::NoFloor) => return (PathStatusKind::NoPath, Vec::new()),
    };
    let (finish_snapped, finish_cost, finish_label) = match nav.snap_endpoint(finish, params) {
        Ok(v) => v,
        Err(EndpointFailure::NotEmpty) => return (PathStatusKind::FailFinishNotEmpty, Vec::new()),
        Err(EndpointFailure::NoFloor) => return (PathStatusKind::NoPath, Vec::new()),
    };

    // Fast trivial / direct check when start and finish practically coincide.
    if (finish_snapped[0] - start_snapped[0]).hypot(finish_snapped[2] - start_snapped[2]) < 0.05
        && (finish_snapped[1] - start_snapped[1]).abs() < 0.2
    {
        return (
            PathStatusKind::Success,
            vec![ComputedWaypoint {
                position: finish_snapped,
                action: ACTION_WALK,
                label: finish_label.into_bytes(),
            }],
        );
    }

    let cell = params.radius.min(2.0).clamp(1.0, 4.0);
    let origin_x = start_snapped[0];
    let origin_z = start_snapped[2];
    let world_of = |gx: i16, gz: i16| -> (f64, f64) {
        (origin_x + gx as f64 * cell, origin_z + gz as f64 * cell)
    };

    let mut column_cache: HashMap<(i16, i16), ColumnLayers> = HashMap::with_capacity(1024);
    let get_layers =
        |gx: i16, gz: i16, cache: &mut HashMap<(i16, i16), ColumnLayers>| -> ColumnLayers {
            if let Some(existing) = cache.get(&(gx, gz)) {
                return existing.clone();
            }
            let (wx, wz) = world_of(gx, gz);
            let mut cols = nav.layers_at(wx, wz, params);
            // Guarantee exact start cell `(0, 0)` includes `start_snapped`.
            if gx == 0
                && gz == 0
                && !(0..cols.len as usize)
                    .any(|i| (cols.items[i].y as f64 - start_snapped[1]).abs() <= 0.4)
                && (cols.len as usize) < MAX_LAYERS_PER_CELL
            {
                cols.items[cols.len as usize] = FloorLayer {
                    y: start_snapped[1] as f32,
                    cost: start_cost as f32,
                    label: start_label.clone(),
                };
                cols.len += 1;
            }
            cache.insert((gx, gz), cols.clone());
            cols
        };

    let start_cols = get_layers(0, 0, &mut column_cache);
    let Some(start_layer) = (0..start_cols.len as usize)
        .min_by(|&a, &b| {
            (start_cols.items[a].y as f64 - start_snapped[1])
                .abs()
                .total_cmp(&(start_cols.items[b].y as f64 - start_snapped[1]).abs())
        })
        .filter(|&li| (start_cols.items[li].y as f64 - start_snapped[1]).abs() <= 1.0)
    else {
        return (PathStatusKind::NoPath, Vec::new());
    };

    let goal_gx_f = ((finish_snapped[0] - origin_x) / cell).round();
    let goal_gz_f = ((finish_snapped[2] - origin_z) / cell).round();
    if goal_gx_f.abs() > 2048.0 || goal_gz_f.abs() > 2048.0 {
        return (PathStatusKind::ClosestOutOfRange, Vec::new());
    }
    let goal_gx = goal_gx_f as i16;
    let goal_gz = goal_gz_f as i16;

    // Collect valid goal grid candidates around `finish_snapped` that can walk cleanly to `finish_snapped`.
    let mut goal_keys: HashSet<NodeKey> = HashSet::new();
    for dgx in [0i16, -1, 1] {
        for dgz in [0i16, -1, 1] {
            let cgx = goal_gx.saturating_add(dgx);
            let cgz = goal_gz.saturating_add(dgz);
            let cols = get_layers(cgx, cgz, &mut column_cache);
            let (wx, wz) = world_of(cgx, cgz);
            for li in 0..cols.len as usize {
                let wy = cols.items[li].y as f64;
                let dist = (wx - finish_snapped[0]).hypot(wz - finish_snapped[2]);
                if dist <= 0.05 && (wy - finish_snapped[1]).abs() <= 0.5 {
                    goal_keys.insert(NodeKey {
                        gx: cgx,
                        gz: cgz,
                        layer: li as u8,
                    });
                } else if dist <= cell * 1.6 && check_walk_step(&nav, params, [wx, wy, wz], finish_snapped) {
                    goal_keys.insert(NodeKey {
                        gx: cgx,
                        gz: cgz,
                        layer: li as u8,
                    });
                }
            }
            if !goal_keys.is_empty() && dgx == 0 && dgz == 0 {
                break;
            }
        }
        if !goal_keys.is_empty() && dgx == 0 {
            break;
        }
    }
    // If `finish_snapped` sits on a tiny platform where no grid lattice center landed, synthesize goal at `(goal_gx, goal_gz)`.
    let exact_goal_override = goal_keys.is_empty();
    let synthetic_goal_key = NodeKey {
        gx: goal_gx,
        gz: goal_gz,
        layer: MAX_LAYERS_PER_CELL as u8,
    };
    if exact_goal_override {
        goal_keys.insert(synthetic_goal_key);
    }

    let heuristic = |wx: f64, wy: f64, wz: f64| -> f32 {
        let dx = finish_snapped[0] - wx;
        let dy = (finish_snapped[1] - wy) * 0.5;
        let dz = finish_snapped[2] - wz;
        (dx * dx + dy * dy + dz * dz).sqrt() as f32
    };

    let start_key = NodeKey {
        gx: 0,
        gz: 0,
        layer: start_layer as u8,
    };
    let mut nodes: Vec<SearchNode> = Vec::with_capacity(512);
    let mut index_by_key: HashMap<NodeKey, u32> = HashMap::with_capacity(512);
    let mut open: BinaryHeap<HeapEntry> = BinaryHeap::with_capacity(256);

    nodes.push(SearchNode {
        key: start_key,
        parent: u32::MAX,
        g: 0.0,
        edge_action: ACTION_WALK as u8,
        closed: false,
    });
    index_by_key.insert(start_key, 0);
    open.push(HeapEntry {
        f_bits: heuristic(start_snapped[0], start_snapped[1], start_snapped[2]).to_bits(),
        node_idx: 0,
    });

    let max_jump_cells = if params.can_jump {
        let max_jump_dist = (9.0 + 2.0 * params.radius).min(14.0);
        ((max_jump_dist / cell).floor() as i16).clamp(1, 12)
    } else {
        0
    };
    let max_drop_cells = (((params.radius + cell + 1.5) / cell).ceil() as i16).clamp(2, 6);
    let max_reach_cells = max_jump_cells.max(max_drop_cells);

    let mut expanded = 0usize;
    let mut reached_idx: Option<u32> = None;

    const DIRS: [(i16, i16); 8] = [
        (1, 0),
        (-1, 0),
        (0, 1),
        (0, -1),
        (1, 1),
        (1, -1),
        (-1, 1),
        (-1, -1),
    ];

    while let Some(top) = open.pop() {
        let cur_idx = top.node_idx as usize;
        if nodes[cur_idx].closed {
            continue;
        }
        nodes[cur_idx].closed = true;
        let cur_key = nodes[cur_idx].key;
        if goal_keys.contains(&cur_key) {
            reached_idx = Some(top.node_idx);
            break;
        }
        expanded += 1;
        if expanded >= MAX_EXPANDED_NODES {
            break;
        }

        let (x1, z1) = if cur_key == synthetic_goal_key {
            (finish_snapped[0], finish_snapped[2])
        } else {
            world_of(cur_key.gx, cur_key.gz)
        };
        let cur_cols = get_layers(cur_key.gx, cur_key.gz, &mut column_cache);
        let y1 = cur_cols.items[cur_key.layer as usize].y as f64;
        let p1 = [x1, y1, z1];
        let cur_g = nodes[cur_idx].g;

        let try_push_neighbor = |nkey: NodeKey,
                                     p2: [f64; 3],
                                     dest_cost: f32,
                                     action: u8,
                                     extra_penalty: f32,
                                     nodes: &mut Vec<SearchNode>,
                                     index_by_key: &mut HashMap<NodeKey, u32>,
                                     open: &mut BinaryHeap<HeapEntry>| {
            let step_dist =
                ((p2[0] - p1[0]).powi(2) + ((p2[1] - p1[1]) * 0.5).powi(2) + (p2[2] - p1[2]).powi(2))
                    .sqrt() as f32;
            let tentative_g = cur_g + step_dist * dest_cost + extra_penalty;
            if let Some(&existing_idx) = index_by_key.get(&nkey) {
                let existing = &mut nodes[existing_idx as usize];
                if !existing.closed && tentative_g + 1e-4 < existing.g {
                    existing.g = tentative_g;
                    existing.parent = top.node_idx;
                    existing.edge_action = action;
                    let f = tentative_g + heuristic(p2[0], p2[1], p2[2]);
                    open.push(HeapEntry {
                        f_bits: f.to_bits(),
                        node_idx: existing_idx,
                    });
                }
            } else if nodes.len() < MAX_EXPANDED_NODES * 2 {
                let new_idx = nodes.len() as u32;
                nodes.push(SearchNode {
                    key: nkey,
                    parent: top.node_idx,
                    g: tentative_g,
                    edge_action: action,
                    closed: false,
                });
                index_by_key.insert(nkey, new_idx);
                let f = tentative_g + heuristic(p2[0], p2[1], p2[2]);
                open.push(HeapEntry {
                    f_bits: f.to_bits(),
                    node_idx: new_idx,
                });
            }
        };

        // Check direct reachability to synthetic exact goal when nearby.
        if exact_goal_override {
            let goal_dist = (finish_snapped[0] - x1).hypot(finish_snapped[2] - z1);
            if goal_dist <= cell * 2.2 && check_walk_step(&nav, params, p1, finish_snapped) {
                try_push_neighbor(
                    synthetic_goal_key,
                    finish_snapped,
                    finish_cost as f32,
                    ACTION_WALK as u8,
                    0.0,
                    &mut nodes,
                    &mut index_by_key,
                    &mut open,
                );
            } else if params.can_jump
                && goal_dist <= (9.0 + 2.0 * params.radius).min(14.0)
                && check_jump_arc(&nav, params, p1, finish_snapped)
            {
                try_push_neighbor(
                    synthetic_goal_key,
                    finish_snapped,
                    finish_cost as f32,
                    ACTION_JUMP as u8,
                    3.5,
                    &mut nodes,
                    &mut index_by_key,
                    &mut open,
                );
            }
        }

        // 1. 8-connected walk / step / drop / 1-cell jump / climb transitions.
        for &(dgx, dgz) in &DIRS {
            let ngx = cur_key.gx.saturating_add(dgx);
            let ngz = cur_key.gz.saturating_add(dgz);
            let (nx, nz) = world_of(ngx, ngz);
            if nx < query_bounds.low[0]
                || nx > query_bounds.high[0]
                || nz < query_bounds.low[2]
                || nz > query_bounds.high[2]
            {
                continue;
            }
            let ncols = get_layers(ngx, ngz, &mut column_cache);
            let mut walked_any_layer = false;
            for nli in 0..ncols.len as usize {
                let ny = ncols.items[nli].y as f64;
                let ncost = ncols.items[nli].cost;
                let p2 = [nx, ny, nz];
                let nkey = NodeKey {
                    gx: ngx,
                    gz: ngz,
                    layer: nli as u8,
                };
                if check_walk_step(&nav, params, p1, p2) {
                    walked_any_layer = true;
                    try_push_neighbor(
                        nkey,
                        p2,
                        ncost,
                        ACTION_WALK as u8,
                        0.0,
                        &mut nodes,
                        &mut index_by_key,
                        &mut open,
                    );
                } else if params.can_climb && check_climb_step(&nav, params, p1, p2) {
                    try_push_neighbor(
                        nkey,
                        p2,
                        ncost,
                        ACTION_WALK as u8,
                        1.0,
                        &mut nodes,
                        &mut index_by_key,
                        &mut open,
                    );
                } else if params.can_jump && check_jump_arc(&nav, params, p1, p2) {
                    try_push_neighbor(
                        nkey,
                        p2,
                        ncost,
                        ACTION_JUMP as u8,
                        3.5,
                        &mut nodes,
                        &mut index_by_key,
                        &mut open,
                    );
                }
            }

            // 2. Multi-cell ledge drops & jump arcs when immediate 1-cell walk is blocked by cliff/wall/gap.
            if !walked_any_layer && max_reach_cells >= 2 {
                for mult in 2..=max_reach_cells {
                    let jgx = cur_key.gx.saturating_add(dgx.saturating_mul(mult));
                    let jgz = cur_key.gz.saturating_add(dgz.saturating_mul(mult));
                    let (jx, jz) = world_of(jgx, jgz);
                    if jx < query_bounds.low[0]
                        || jx > query_bounds.high[0]
                        || jz < query_bounds.low[2]
                        || jz > query_bounds.high[2]
                    {
                        break;
                    }
                    let jcols = get_layers(jgx, jgz, &mut column_cache);
                    let mut landed_ground = false;
                    for jli in 0..jcols.len as usize {
                        let jy = jcols.items[jli].y as f64;
                        let p2 = [jx, jy, jz];
                        let nkey = NodeKey {
                            gx: jgx,
                            gz: jgz,
                            layer: jli as u8,
                        };
                        if mult <= max_drop_cells
                            && jy < y1 - STEP_CLIMB
                            && check_walk_step(&nav, params, p1, p2)
                        {
                            try_push_neighbor(
                                nkey,
                                p2,
                                jcols.items[jli].cost,
                                ACTION_WALK as u8,
                                0.0,
                                &mut nodes,
                                &mut index_by_key,
                                &mut open,
                            );
                            landed_ground = true;
                        } else if params.can_jump
                            && mult <= max_jump_cells
                            && check_jump_arc(&nav, params, p1, p2)
                        {
                            try_push_neighbor(
                                nkey,
                                p2,
                                jcols.items[jli].cost,
                                ACTION_JUMP as u8,
                                3.5,
                                &mut nodes,
                                &mut index_by_key,
                                &mut open,
                            );
                            if jy <= y1 + 0.5 {
                                landed_ground = true;
                            }
                        }
                    }
                    // Once we clear the obstacle/cliff and land at or below takeoff level, further cells are redundant.
                    if landed_ground {
                        break;
                    }
                }
            }
        }
    }

    let Some(goal_idx) = reached_idx else {
        return (PathStatusKind::NoPath, Vec::new());
    };

    // Reconstruct path from `goal_idx` back to `0`.
    let mut chain_indices = Vec::new();
    let mut cursor = goal_idx;
    while cursor != u32::MAX {
        chain_indices.push(cursor as usize);
        cursor = nodes[cursor as usize].parent;
    }
    chain_indices.reverse();

    let mut raw: Vec<RawNode> = Vec::with_capacity(chain_indices.len() + 1);
    for (idx_in_chain, &node_idx) in chain_indices.iter().enumerate() {
        let sn = nodes[node_idx];
        let (pos, cost, label) = if idx_in_chain == 0 {
            (start_snapped, start_cost, start_label.clone())
        } else if sn.key == synthetic_goal_key {
            (finish_snapped, finish_cost, finish_label.clone())
        } else {
            let (wx, wz) = world_of(sn.key.gx, sn.key.gz);
            let cols = get_layers(sn.key.gx, sn.key.gz, &mut column_cache);
            let layer = &cols.items[sn.key.layer as usize];
            ([wx, layer.y as f64, wz], layer.cost as f64, layer.label.clone())
        };
        // Takeoff semantics: the action taken on edge `i -> i + 1` is emitted at node `i`!
        let outgoing_action = if idx_in_chain + 1 < chain_indices.len() {
            nodes[chain_indices[idx_in_chain + 1]].edge_action as i32
        } else {
            ACTION_WALK
        };
        raw.push(RawNode {
            pos,
            action: outgoing_action,
            cost,
            label,
        });
    }

    // Append exact `finish_snapped` if the final grid cell wasn't already at `finish_snapped`.
    if let Some(last) = raw.last() {
        if (last.pos[0] - finish_snapped[0]).hypot(last.pos[2] - finish_snapped[2]) > 0.02
            || (last.pos[1] - finish_snapped[1]).abs() > 0.05
        {
            raw.push(RawNode {
                pos: finish_snapped,
                action: ACTION_WALK,
                cost: finish_cost,
                label: finish_label,
            });
        }
    }

    // Line-of-sight smoothing on same-elevation walk runs.
    let smoothed = if smooth && raw.len() > 2 {
        smooth_walk_runs(&nav, params, &raw)
    } else {
        raw
    };

    // Subdivide segments according to `WaypointSpacing`.
    let waypoints = subdivide_waypoints(&smoothed, params.waypoint_spacing);
    (PathStatusKind::Success, waypoints)
}

fn walk_los_clear(
    nav: &NavWorld,
    params: &AgentParameters,
    p1: [f64; 3],
    p2: [f64; 3],
    max_allowed_cost: f64,
    expected_label: &str,
) -> bool {
    let dist = (p2[0] - p1[0]).hypot(p2[2] - p1[2]);
    if dist <= 1e-5 {
        return true;
    }
    let step = (params.radius * 0.45).clamp(0.4, 0.9);
    let n = ((dist / step).ceil() as usize).max(2);
    for i in 1..n {
        let t = i as f64 / n as f64;
        let sx = p1[0] + t * (p2[0] - p1[0]);
        let sy = p1[1] + t * (p2[1] - p1[1]);
        let sz = p1[2] + t * (p2[2] - p1[2]);
        let layers = nav.layers_at(sx, sz, params);
        let matching = (0..layers.len as usize).find(|&li| {
            let l = &layers.items[li];
            (l.y as f64 - sy).abs() <= 0.25
                && (l.cost as f64) <= max_allowed_cost + 1e-4
                && l.label == expected_label
        });
        if matching.is_none() {
            return false;
        }
    }
    true
}

fn smooth_walk_runs(
    nav: &NavWorld,
    params: &AgentParameters,
    raw: &[RawNode],
) -> Vec<RawNode> {
    let mut out: Vec<RawNode> = Vec::with_capacity(raw.len());
    let mut i = 0usize;
    while i < raw.len() {
        if raw[i].action != ACTION_WALK || i + 1 >= raw.len() {
            out.push(RawNode {
                pos: raw[i].pos,
                action: raw[i].action,
                cost: raw[i].cost,
                label: raw[i].label.clone(),
            });
            i += 1;
            continue;
        }
        // Extend maximal same-elevation, same-label walk run `[i ..= run_end]`.
        let base_y = raw[i].pos[1];
        let base_label = &raw[i].label;
        let mut run_end = i;
        while run_end + 1 < raw.len()
            && raw[run_end].action == ACTION_WALK
            && (raw[run_end + 1].pos[1] - base_y).abs() <= 0.2
            && &raw[run_end + 1].label == base_label
        {
            run_end += 1;
            if raw[run_end].action != ACTION_WALK {
                break;
            }
        }

        if run_end <= i + 1 {
            out.push(RawNode {
                pos: raw[i].pos,
                action: raw[i].action,
                cost: raw[i].cost,
                label: raw[i].label.clone(),
            });
            i += 1;
            continue;
        }

        let mut anchor = i;
        while anchor < run_end {
            out.push(RawNode {
                pos: raw[anchor].pos,
                action: ACTION_WALK,
                cost: raw[anchor].cost,
                label: raw[anchor].label.clone(),
            });
            let mut chosen = anchor + 1;
            for candidate in ((anchor + 2)..=run_end).rev() {
                let max_cost = raw[anchor..=candidate]
                    .iter()
                    .map(|n| n.cost)
                    .fold(1.0, f64::max);
                if walk_los_clear(
                    nav,
                    params,
                    raw[anchor].pos,
                    raw[candidate].pos,
                    max_cost,
                    base_label,
                ) {
                    chosen = candidate;
                    break;
                }
            }
            anchor = chosen;
        }
        i = run_end;
    }
    out
}

fn subdivide_waypoints(nodes: &[RawNode], spacing: f64) -> Vec<ComputedWaypoint> {
    if nodes.is_empty() {
        return Vec::new();
    }
    if !spacing.is_finite() || nodes.len() == 1 {
        return nodes
            .iter()
            .take(MAX_WAYPOINTS)
            .map(|n| ComputedWaypoint {
                position: n.pos,
                action: n.action,
                label: n.label.as_bytes().to_vec(),
            })
            .collect();
    }

    let total_len: f64 = nodes
        .windows(2)
        .filter(|w| w[0].action == ACTION_WALK)
        .map(|w| {
            ((w[1].pos[0] - w[0].pos[0]).powi(2)
                + (w[1].pos[1] - w[0].pos[1]).powi(2)
                + (w[1].pos[2] - w[0].pos[2]).powi(2))
            .sqrt()
        })
        .sum();
    let budget = MAX_WAYPOINTS.saturating_sub(nodes.len() + 2).max(1);
    let eff_spacing = spacing.max(total_len / budget as f64);

    let mut out = Vec::new();
    for i in 0..nodes.len() {
        if out.len() >= MAX_WAYPOINTS {
            break;
        }
        out.push(ComputedWaypoint {
            position: nodes[i].pos,
            action: nodes[i].action,
            label: nodes[i].label.as_bytes().to_vec(),
        });
        if i + 1 >= nodes.len() || nodes[i].action != ACTION_WALK {
            continue;
        }
        let a = nodes[i].pos;
        let b = nodes[i + 1].pos;
        let seg_len = ((b[0] - a[0]).powi(2) + (b[1] - a[1]).powi(2) + (b[2] - a[2]).powi(2)).sqrt();
        if seg_len <= eff_spacing + 1e-4 {
            continue;
        }
        let mut d = eff_spacing;
        while d < seg_len - 1e-4 && out.len() + 1 < MAX_WAYPOINTS {
            let t = d / seg_len;
            out.push(ComputedWaypoint {
                position: [
                    a[0] + t * (b[0] - a[0]),
                    a[1] + t * (b[1] - a[1]),
                    a[2] + t * (b[2] - a[2]),
                ],
                action: ACTION_WALK,
                label: nodes[i].label.as_bytes().to_vec(),
            });
            d += eff_spacing;
        }
    }
    out
}

// ---------------------------------------------------------------------------
// Luau Method & Property Bindings
// ---------------------------------------------------------------------------

fn parse_positive_max_distance(value: Option<Value>) -> mlua::Result<f64> {
    match value {
        None | Some(Value::Nil) => Ok(MAX_SEARCH_DISTANCE),
        Some(Value::Number(n)) if !n.is_nan() && n > 0.0 => Ok(n.min(MAX_SEARCH_DISTANCE)),
        Some(Value::Integer(n)) if n > 0 => Ok((n as f64).min(MAX_SEARCH_DISTANCE)),
        _ => Err(err("maxDistance must be a positive number")),
    }
}

fn service_create_path(
    lua: &Lua,
    ctx: &WorldRef,
    _id: &str,
    mut args: MultiValue,
) -> mlua::Result<MultiValue> {
    let params = parse_agent_parameters(args.pop_front())?;
    let (_, inst) = create_path_instance(lua, ctx, params)?;
    Ok(MultiValue::from_vec(vec![inst]))
}

fn service_find_path_common(
    lua: &Lua,
    ctx: &WorldRef,
    mut args: MultiValue,
    with_max_distance: bool,
    smooth: bool,
) -> mlua::Result<MultiValue> {
    let start = read_vec3(&args.pop_front().unwrap_or(Value::Nil), "start")?;
    let finish = read_vec3(&args.pop_front().unwrap_or(Value::Nil), "finish")?;
    let max_distance = if with_max_distance {
        parse_positive_max_distance(args.pop_front())?
    } else {
        MAX_SEARCH_DISTANCE
    };
    let mut params = AgentParameters::default();
    if !smooth {
        params.waypoint_spacing = f64::INFINITY;
    }
    let (path_id, inst) = create_path_instance(lua, ctx, params.clone())?;
    let (status, waypoints) = run_compute(ctx, &params, start, finish, max_distance, smooth);
    update_path_status(lua, ctx, &path_id, status, waypoints)?;
    Ok(MultiValue::from_vec(vec![inst]))
}

fn service_find_path_async(
    lua: &Lua,
    ctx: &WorldRef,
    _id: &str,
    args: MultiValue,
) -> mlua::Result<MultiValue> {
    service_find_path_common(lua, ctx, args, false, true)
}

fn service_compute_raw_path_async(
    lua: &Lua,
    ctx: &WorldRef,
    _id: &str,
    args: MultiValue,
) -> mlua::Result<MultiValue> {
    service_find_path_common(lua, ctx, args, true, false)
}

fn service_compute_smooth_path_async(
    lua: &Lua,
    ctx: &WorldRef,
    _id: &str,
    args: MultiValue,
) -> mlua::Result<MultiValue> {
    service_find_path_common(lua, ctx, args, true, true)
}

fn path_compute_async(
    lua: &Lua,
    ctx: &WorldRef,
    id: &str,
    mut args: MultiValue,
) -> mlua::Result<MultiValue> {
    let start = read_vec3(&args.pop_front().unwrap_or(Value::Nil), "start")?;
    let finish = read_vec3(&args.pop_front().unwrap_or(Value::Nil), "finish")?;
    let reg = registry(lua)?;
    let wkey = world_key(ctx);
    let params = reg
        .borrow()
        .paths
        .get(&(wkey, id.to_owned()))
        .map(|r| r.params.clone())
        .ok_or_else(|| err("Path state is unavailable"))?;
    let (status, waypoints) =
        run_compute(ctx, &params, start, finish, MAX_SEARCH_DISTANCE, true);
    update_path_status(lua, ctx, id, status, waypoints)?;
    Ok(MultiValue::new())
}

fn path_get_waypoints(
    lua: &Lua,
    ctx: &WorldRef,
    id: &str,
    _args: MultiValue,
) -> mlua::Result<MultiValue> {
    let reg = registry(lua)?;
    let wkey = world_key(ctx);
    let state = reg.borrow();
    let Some(record) = state.paths.get(&(wkey, id.to_owned())) else {
        return Err(err("Path state is unavailable"));
    };
    if record.status != PathStatusKind::Success {
        let empty = lua.create_table()?;
        return Ok(MultiValue::from_vec(vec![Value::Table(empty)]));
    }
    let out = lua.create_table_with_capacity(record.waypoints.len(), 0)?;
    for (idx, wp) in record.waypoints.iter().enumerate() {
        let ud = lua.create_userdata(PathWaypoint {
            position: Vector::new(
                wp.position[0] as f32,
                wp.position[1] as f32,
                wp.position[2] as f32,
            ),
            action: wp.action,
            label: wp.label.clone(),
        })?;
        out.raw_set(idx + 1, ud)?;
    }
    Ok(MultiValue::from_vec(vec![Value::Table(out)]))
}

fn path_check_occlusion_async(
    lua: &Lua,
    ctx: &WorldRef,
    id: &str,
    mut args: MultiValue,
) -> mlua::Result<MultiValue> {
    let start_index = match args.pop_front() {
        None | Some(Value::Nil) => 1usize,
        Some(Value::Integer(n)) if n >= 1 => n as usize,
        Some(Value::Number(n)) if n.is_finite() && n >= 1.0 && n.fract() == 0.0 => n as usize,
        Some(Value::Number(n)) if n.is_finite() && n >= 1.0 => n.floor() as usize,
        _ => return Err(err("startIndex must be a number >= 1")),
    };

    let reg = registry(lua)?;
    let wkey = world_key(ctx);
    let (params, status, waypoints) = {
        let state = reg.borrow();
        let Some(record) = state.paths.get(&(wkey, id.to_owned())) else {
            return Err(err("Path state is unavailable"));
        };
        (
            record.params.clone(),
            record.status,
            record.waypoints.clone(),
        )
    };

    if status != PathStatusKind::Success
        || waypoints.is_empty()
        || start_index > waypoints.len()
    {
        return Ok(MultiValue::from_vec(vec![Value::Integer(-1)]));
    }

    // Build tightly bounded NavWorld around the checked slice `[start_index - 1 ..]`.
    let slice = &waypoints[(start_index - 1)..];
    let mut low = slice[0].position;
    let mut high = slice[0].position;
    for wp in &slice[1..] {
        for k in 0..3 {
            low[k] = low[k].min(wp.position[k]);
            high[k] = high[k].max(wp.position[k]);
        }
    }
    let bounds = Bounds {
        low: [
            low[0] - params.radius - 4.0,
            low[1] - MAX_SAFE_DROP - 4.0,
            low[2] - params.radius - 4.0,
        ],
        high: [
            high[0] + params.radius + 4.0,
            high[1] + MAX_JUMP_HEIGHT + params.height + 4.0,
            high[2] + params.radius + 4.0,
        ],
    };

    let Some(nav) = NavWorld::build(ctx, &params, bounds) else {
        return Ok(MultiValue::from_vec(vec![Value::Integer(-1)]));
    };

    let mut currently_blocked: BTreeSet<usize> = BTreeSet::new();
    for i in start_index..=waypoints.len() {
        let cur = &waypoints[i - 1];
        if nav
            .evaluate_standing(cur.position[0], cur.position[1], cur.position[2], &params)
            .is_none()
        {
            currently_blocked.insert(i);
            continue;
        }
        if i < waypoints.len() {
            let next = &waypoints[i];
            let segment_ok = if cur.action == ACTION_JUMP {
                check_jump_arc(&nav, &params, cur.position, next.position)
            } else {
                check_walk_step(&nav, &params, cur.position, next.position)
            };
            if !segment_ok {
                currently_blocked.insert(i + 1);
            }
        }
    }

    let first_blocked = currently_blocked.iter().next().copied();
    let (newly_blocked, newly_unblocked) = {
        let mut state = reg.borrow_mut();
        let Some(record) = state.paths.get_mut(&(wkey, id.to_owned())) else {
            return Err(err("Path state is unavailable"));
        };
        let mut newly_unblocked = Vec::new();
        let prev_in_range: Vec<usize> = record
            .occluded
            .range(start_index..=waypoints.len())
            .copied()
            .collect();
        for idx in prev_in_range {
            if !currently_blocked.contains(&idx) {
                record.occluded.remove(&idx);
                newly_unblocked.push(idx);
            }
        }
        let newly_blocked = first_blocked.filter(|&idx| record.occluded.insert(idx));
        (newly_blocked, newly_unblocked)
    };

    for idx in newly_unblocked {
        signals::fire(
            lua,
            ctx,
            id,
            "Unblocked",
            MultiValue::from_vec(vec![Value::Integer(idx as i64)]),
        )?;
    }
    if let Some(idx) = newly_blocked {
        signals::fire(
            lua,
            ctx,
            id,
            "Blocked",
            MultiValue::from_vec(vec![Value::Integer(idx as i64)]),
        )?;
    }

    let ret = first_blocked.map(|idx| idx as i64).unwrap_or(-1);
    Ok(MultiValue::from_vec(vec![Value::Integer(ret)]))
}

fn path_status_getter(
    lua: &Lua,
    ctx: &WorldRef,
    id: &str,
    _key: &str,
) -> mlua::Result<Option<Value>> {
    if !world::is_a(ctx, id, "Path") {
        return Ok(None);
    }
    let status = registry(lua)?
        .borrow()
        .paths
        .get(&(world_key(ctx), id.to_owned()))
        .map(|r| r.status)
        .unwrap_or(PathStatusKind::NoPath);
    Ok(Some(Value::UserData(enums::enum_item(
        lua,
        "PathStatus",
        status.as_str(),
    )?)))
}

fn path_signal_getter(
    lua: &Lua,
    ctx: &WorldRef,
    id: &str,
    key: &str,
) -> mlua::Result<Option<Value>> {
    if !world::is_a(ctx, id, "Path") {
        return Ok(None);
    }
    signals::signal(lua, ctx, id, key).map(Some)
}

pub fn install(lua: &Lua, ctx: &WorldRef) -> mlua::Result<()> {
    let _ = registry(lua)?;

    for (name, method) in [
        ("CreatePath", service_create_path as world::Method),
        ("FindPathAsync", service_find_path_async),
        ("ComputeRawPathAsync", service_compute_raw_path_async),
        ("ComputeSmoothPathAsync", service_compute_smooth_path_async),
    ] {
        world::register_method(ctx, "PathfindingService", name, method);
    }

    for (name, method) in [
        ("ComputeAsync", path_compute_async as world::Method),
        ("GetWaypoints", path_get_waypoints),
        ("CheckOcclusionAsync", path_check_occlusion_async),
    ] {
        world::register_method(ctx, "Path", name, method);
    }

    world::register_keyed_getter(ctx, "Status", path_status_getter);
    world::register_keyed_setter(ctx, "Status", |_, ctx, id, _, _| {
        if world::is_a(ctx, id, "Path") {
            return Err(err("Status is read-only"));
        }
        Ok(false)
    });

    for sig in ["Blocked", "Unblocked"] {
        world::register_keyed_getter(ctx, sig, path_signal_getter);
        world::register_keyed_setter(ctx, sig, |_, ctx, id, key, _| {
            if world::is_a(ctx, id, "Path") {
                return Err(err(format!("{key} is read-only")));
            }
            Ok(false)
        });
    }

    Ok(())
}
