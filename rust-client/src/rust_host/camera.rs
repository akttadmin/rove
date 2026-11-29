//! Perspective camera geometry and host-owned viewport state.
use super::{
    cframe::CFrameValue,
    values,
    world::{self, WorldRef},
};
use crate::input_bridge::{InputBridge, OwnerAction};
use mlua::{Lua, MultiValue, Value, Vector};
use serde_json::{json, Map, Value as Json};
use std::collections::{HashMap, HashSet};

fn error(message: impl Into<String>) -> mlua::Error {
    mlua::Error::RuntimeError(message.into())
}

#[derive(Clone, Copy, Debug, PartialEq)]
struct Surface {
    size: [f64; 2],
    device: [f64; 4],
    core: [f64; 4],
}
impl Default for Surface {
    fn default() -> Self {
        Self {
            size: [1.; 2],
            device: [0.; 4],
            core: [0.; 4],
        }
    }
}
impl Surface {
    fn viewport(self) -> [f64; 2] {
        [
            self.size[0] - self.device[0] - self.device[2],
            self.size[1] - self.device[1] - self.device[3],
        ]
    }
    fn attached(self) -> bool {
        self.size[0] > self.core[0] + self.core[2] && self.size[1] > self.core[1] + self.core[3]
    }
    fn axis(self, mode: i32) -> f64 {
        match mode {
            1 => self.size[0].hypot(self.size[1]),
            2 => self.size[0].max(self.size[1]),
            _ => self.size[1],
        }
    }
    fn parse(value: &Json) -> Option<Self> {
        fn array<const N: usize>(value: &Json) -> Option<[f64; N]> {
            let a = value.as_array().filter(|a| a.len() == N)?;
            let mut result = [0.; N];
            for (out, value) in result.iter_mut().zip(a) {
                *out = value.as_f64()?;
            }
            Some(result)
        }
        Some(Self {
            size: array(&value["size"])?,
            device: array(&value["device_insets"])?,
            core: array(&value["core_insets"])?,
        })
    }
}

// No per-part overhead. Only cameras which have been active retain a surface.
#[derive(Clone, Default)]
pub(crate) struct CameraState {
    surfaces: HashMap<String, Surface>,
    interp_seq: HashMap<String, u64>,
}
impl CameraState {
    pub(crate) fn sync_from_root(&mut self, root: &Self, local_namespace: &str) {
        let prefix = format!("{local_namespace}:");
        let local = self
            .surfaces
            .iter()
            .filter(|(id, _)| id.starts_with(&prefix) && !root.surfaces.contains_key(*id))
            .map(|(id, surface)| (id.clone(), *surface))
            .collect::<Vec<_>>();
        self.surfaces.clone_from(&root.surfaces);
        self.surfaces.extend(local);
    }
}

/// Both old viewport receipts and modern UI display updates feed the same
/// validated surface. Validate before applying any world-delta actions.
pub(crate) fn display_update(root: &Map<String, Json>) -> Result<Option<Json>, String> {
    let profile = if let Some(display) = root.get("display") {
        display.clone()
    } else if let Some(viewport) = root.get("viewport") {
        let object = viewport.as_object().ok_or("viewport must be an object")?;
        if object
            .keys()
            .any(|k| !["size", "device_safe_insets", "gui_inset"].contains(&k.as_str()))
        {
            return Err("unknown viewport field".into());
        }
        let device = object
            .get("device_safe_insets")
            .cloned()
            .unwrap_or(json!([0, 0, 0, 0]));
        let gui = object.get("gui_inset").cloned().unwrap_or(json!([0, 0]));
        let d = device
            .as_array()
            .filter(|a| a.len() == 4)
            .ok_or("invalid device safe insets")?;
        let g = gui
            .as_array()
            .filter(|a| a.len() == 2)
            .ok_or("invalid GUI inset")?;
        let number = |v: &Json| {
            v.as_f64()
                .filter(|n| n.is_finite() && *n >= 0.)
                .ok_or("invalid viewport inset")
        };
        json!({"size":object.get("size").ok_or("viewport requires size")?, "device_insets":device,
            "core_insets":[number(&d[0])?+number(&g[0])?,number(&d[1])?+number(&g[1])?,number(&d[2])?,number(&d[3])?]})
    } else {
        return Ok(None);
    };
    match InputBridge::plan_display(&profile).map_err(|e| e.to_string())? {
        OwnerAction::Display(display) => Ok(Some(display)),
        _ => unreachable!(),
    }
}

fn camera(ctx: &WorldRef, id: &str) -> mlua::Result<()> {
    if !world::is_a(ctx, id, "Camera") || !ctx.borrow().nodes.is_live(id) {
        return Err(error("camera operation requires a live Camera"));
    }
    Ok(())
}
/// A headless session has no window manager, so no display update ever
/// arrives. Fall back to the same 1920x1080 surface the GUI layer uses, or
/// every ray/frustum calculation runs against a 1x1 viewport.
fn surface(ctx: &WorldRef, id: &str) -> Surface {
    if let Some(surface) = ctx.borrow().camera_state.surfaces.get(id).copied() {
        return surface;
    }
    let headless_no_display = {
        let w = ctx.borrow();
        w.snapshot.get("display").is_none() && w.snapshot.get("viewport").is_none()
    };
    if headless_no_display && current(ctx).as_deref() == Some(id) {
        Surface {
            size: [1920., 1080.],
            device: [0.; 4],
            core: [0.; 4],
        }
    } else {
        Surface::default()
    }
}
fn scalar(ctx: &WorldRef, id: &str, key: &str) -> mlua::Result<f64> {
    world::get_property(ctx, id, key)?
        .as_f64()
        .filter(|n| n.is_finite())
        .ok_or_else(|| error(format!("camera {key} requires a finite number")))
}
fn vertical(ctx: &WorldRef, id: &str) -> mlua::Result<f64> {
    let fov = scalar(ctx, id, "FieldOfView")?;
    if !(1. ..=120.).contains(&fov) {
        return Err(error("camera FieldOfView must be in 1..120"));
    }
    Ok(fov)
}
fn mode_value(value: &Json) -> mlua::Result<i32> {
    if let Some(item) = value.get("$enum") {
        if item.get("type").and_then(Json::as_str) != Some("FieldOfViewMode") {
            return Err(error("FieldOfViewMode expects its own EnumItem"));
        }
    }
    let mode = value
        .as_i64()
        .or_else(|| value.pointer("/$enum/value").and_then(Json::as_i64));
    match mode {
        Some(v @ 0..=2) => Ok(v as i32),
        _ => Err(error("invalid FieldOfViewMode")),
    }
}
fn mode(ctx: &WorldRef, id: &str) -> mlua::Result<i32> {
    match world::get_property(ctx, id, "FieldOfViewMode") {
        Ok(value) => mode_value(&value),
        Err(e) => {
            if ctx.borrow().nodes.server_owned(id) == Some(false) {
                Ok(0)
            } else {
                Err(e)
            }
        }
    }
}
fn mode_json(mode: i32) -> Json {
    let name = ["Vertical", "Diagonal", "MaxAxis"][mode as usize];
    json!({"$enum":{"type":"FieldOfViewMode","name":name,"value":mode}})
}
fn fov_fields(fov: f64, surface: Surface) -> Map<String, Json> {
    let tangent = (fov.to_radians() / 2.).tan();
    [
        ("FieldOfView", fov),
        (
            "DiagonalFieldOfView",
            (tangent * surface.axis(1) / surface.size[1])
                .atan()
                .to_degrees()
                * 2.,
        ),
        (
            "MaxAxisFieldOfView",
            (tangent * surface.axis(2) / surface.size[1])
                .atan()
                .to_degrees()
                * 2.,
        ),
    ]
    .into_iter()
    .map(|(key, value)| (key.into(), json!(value)))
    .collect()
}

pub(crate) fn refresh(lua: &Lua, ctx: &WorldRef) -> mlua::Result<()> {
    initialize_client_camera(lua, ctx)?;
    let changes = update_surface(ctx, &[])?;
    world::pose_events(lua, ctx, changes)
}

pub(crate) fn refresh_after_delta(
    lua: &Lua,
    ctx: &WorldRef,
    delta: &Json,
    before: CameraObservation,
) -> mlua::Result<()> {
    initialize_client_camera(lua, ctx)?;
    let actions = delta
        .get("actions")
        .and_then(Json::as_array)
        .into_iter()
        .flatten()
        .filter(|a| a.get("sequence").and_then(Json::as_u64).unwrap_or(0) > before.sequence)
        .collect::<Vec<_>>();
    let supplied = actions
        .iter()
        .filter_map(|a| {
            let fields = a.get("fields").or_else(|| a.pointer("/node/properties"));
            let key = a
                .get("property")
                .or_else(|| a.get("key"))
                .and_then(Json::as_str);
            if fields.is_some_and(|f| f.get("FieldOfView").is_some()) || key == Some("FieldOfView")
            {
                a.get("id")
                    .or_else(|| a.pointer("/node/id"))
                    .and_then(Json::as_str)
            } else {
                None
            }
        })
        .collect::<Vec<_>>();
    let changes = update_surface(ctx, &supplied)?;
    publish_observed(lua, ctx, before, changes, |id, key| {
        actions.iter().any(|a| {
            a.get("id").and_then(Json::as_str) == Some(id)
                && (a.get("fields").is_some_and(|f| f.get(key).is_some())
                    || a.get("property")
                        .or_else(|| a.get("key"))
                        .and_then(Json::as_str)
                        == Some(key))
        })
    })
}

// CurrentCamera is client-owned; the server does not have to replicate one.
// Bootstrap it when Workspace first arrives, preserving any explicit camera
// reference (including references whose target has not arrived yet).
fn initialize_client_camera(lua: &Lua, ctx: &WorldRef) -> mlua::Result<()> {
    let workspace = ctx.borrow().services.get("Workspace").cloned();
    let Some(workspace) = workspace else { return Ok(()); };
    if world::get_property(ctx, &workspace, "CurrentCamera").is_ok() {
        return Ok(());
    }
    if !world::is_a(ctx, &workspace, "Workspace") {
        return Ok(());
    }
    let camera = world::create_instance(lua, ctx, "Camera", Some(&workspace))?;
    let camera_id = world::instance_id(&camera).ok_or_else(|| error("camera id missing"))?;
    // CameraType is a client-only enum that never appears in replication; the
    // engine starts in Custom and scripts switch it. Pin the default so reads
    // and writes both work without a snapshot value.
    world::set_engine_property(
        ctx,
        &camera_id,
        "CameraType",
        json!({"$enum":{"type":"CameraType","name":"Custom","value":5}}),
        None,
    )?;
    let reference = values::to_json(lua, &camera)?;
    world::set_property(lua, ctx, &workspace, "CurrentCamera", reference)
}

fn update_surface(ctx: &WorldRef, supplied_fov: &[&str]) -> mlua::Result<Vec<(String, String)>> {
    let (current, display) = {
        let w = ctx.borrow();
        let Some(workspace) = w.services.get("Workspace").cloned() else {
            return Ok(vec![]);
        };
        let display = w.snapshot.get("display").and_then(Surface::parse);
        drop(w);
        let current = world::get_property(ctx, &workspace, "CurrentCamera")
            .ok()
            .and_then(|v| v.get("$ref").and_then(Json::as_str).map(str::to_owned));
        (current, display)
    };
    // Prune only retained cameras, not every node in a large received world.
    {
        let mut w = ctx.borrow_mut();
        let dead = w
            .camera_state
            .surfaces
            .keys()
            .chain(w.camera_state.interp_seq.keys())
            .filter(|id| !w.nodes.is_live(id))
            .cloned()
            .collect::<Vec<_>>();
        for id in dead {
            w.camera_state.surfaces.remove(&id);
            w.camera_state.interp_seq.remove(&id);
        }
    }
    let (Some(id), Some(next)) = (current, display.filter(|d| d.attached())) else {
        return Ok(vec![]);
    };
    if camera(ctx, &id).is_err() {
        return Ok(vec![]);
    }
    let before = surface(ctx, &id);
    if before == next {
        // An active 1x1 surface still counts as initialized. Otherwise the
        // next resize of a received camera looks like its first activation.
        ctx.borrow_mut()
            .camera_state
            .surfaces
            .entry(id)
            .or_insert(next);
        return Ok(vec![]);
    }
    let imported = {
        let w = ctx.borrow();
        !w.camera_state.surfaces.contains_key(&id) && w.nodes.server_owned(&id) == Some(true)
    };
    let old_fov = vertical(ctx, &id).ok();
    let adjusted = match (mode(ctx, &id), old_fov) {
        (Ok(m @ 1..=2), Some(fov)) if !imported && !supplied_fov.contains(&id.as_str()) => {
            let tangent = (fov.to_radians() / 2.).tan() * before.axis(m) / before.size[1];
            Some((tangent * next.size[1] / next.axis(m)).atan().to_degrees() * 2.)
        }
        _ => None,
    };
    let fields = adjusted
        .or(old_fov)
        .map(|f| fov_fields(f.clamp(1., 120.), next));
    let old_fields = old_fov.map(|f| fov_fields(f, before));
    let mut changes = Vec::new();
    if let Some(fields) = fields {
        for (key, value) in fields {
            if old_fields.as_ref().and_then(|f| f.get(&key)) != Some(&value) {
                world::bump_local_revision(ctx, &id)?;
                ctx.borrow_mut()
                    .nodes
                    .get_mut(&id)
                    .unwrap()
                    .local_overrides
                    .insert(key.clone(), value);
                changes.push((id.clone(), key));
            }
        }
    }
    ctx.borrow_mut()
        .camera_state
        .surfaces
        .insert(id.clone(), next);
    if before.viewport() != next.viewport() {
        changes.push((id, "ViewportSize".into()));
    }
    Ok(changes)
}

pub(crate) struct CameraObservation {
    sequence: u64,
    cameras: Vec<(String, Surface, Option<f64>)>,
}
/// Surface viewport size for a camera, used by PlayerMouse.ViewSizeX/Y.
pub(crate) fn viewport_size(ctx: &WorldRef, id: &str) -> [f64; 2] {
    surface(ctx, id).viewport()
}
/// Stable accessor for the client-owned CurrentCamera.
pub(crate) fn current_camera(ctx: &WorldRef) -> Option<String> {
    current(ctx)
}
fn current(ctx: &WorldRef) -> Option<String> {
    let workspace = ctx.borrow().services.get("Workspace")?.clone();
    world::get_property(ctx, &workspace, "CurrentCamera")
        .ok()?
        .get("$ref")?
        .as_str()
        .map(str::to_owned)
}
fn observe(ctx: &WorldRef, extra: impl IntoIterator<Item = String>) -> CameraObservation {
    let mut ids = ctx
        .borrow()
        .camera_state
        .surfaces
        .keys()
        .cloned()
        .collect::<HashSet<_>>();
    ids.extend(current(ctx));
    ids.extend(extra);
    CameraObservation {
        sequence: ctx.borrow().sequence,
        cameras: ids
            .into_iter()
            .filter(|id| camera(ctx, id).is_ok())
            .map(|id| {
                let surface = surface(ctx, &id);
                let fov = vertical(ctx, &id).ok();
                (id, surface, fov)
            })
            .collect(),
    }
}
pub(crate) fn observe_delta(ctx: &WorldRef, delta: &Json) -> CameraObservation {
    let extra = delta
        .get("actions")
        .and_then(Json::as_array)
        .into_iter()
        .flatten()
        .flat_map(|a| {
            let lens_changed = a
                .get("fields")
                .is_some_and(|f| f.get("FieldOfView").is_some())
                || a.get("property")
                    .or_else(|| a.get("key"))
                    .and_then(Json::as_str)
                    == Some("FieldOfView");
            [
                lens_changed.then(|| a.get("id")).flatten(),
                a.pointer("/fields/CurrentCamera/$ref"),
                a.pointer("/value/$ref"),
            ]
        })
        .flatten()
        .filter_map(Json::as_str)
        .map(str::to_owned);
    observe(ctx, extra)
}
pub(crate) fn observe_actor(ctx: &WorldRef, root: &WorldRef) -> CameraObservation {
    let extra = root
        .borrow()
        .camera_state
        .surfaces
        .keys()
        .cloned()
        .collect::<Vec<_>>();
    observe(ctx, extra.into_iter().chain(current(root)))
}
pub(crate) fn refresh_after_actor_sync(
    lua: &Lua,
    ctx: &WorldRef,
    before: CameraObservation,
    journal: &[Json],
) -> mlua::Result<()> {
    let changes = update_surface(ctx, &[])?;
    publish_observed(lua, ctx, before, changes, |id, key| {
        journal.iter().any(|row| {
            row.get("id").and_then(Json::as_str) == Some(id)
                && row.get("property").and_then(Json::as_str) == Some(key)
        })
    })
}

fn publish_observed(
    lua: &Lua,
    ctx: &WorldRef,
    before: CameraObservation,
    mut changes: Vec<(String, String)>,
    already_reported: impl Fn(&str, &str) -> bool,
) -> mlua::Result<()> {
    for (id, old, old_fov) in before.cameras {
        if camera(ctx, &id).is_err() {
            continue;
        }
        let next = surface(ctx, &id);
        if old.viewport() != next.viewport() {
            changes.push((id.clone(), "ViewportSize".into()));
        }
        if let (Some(old_fov), Ok(new_fov)) = (old_fov, vertical(ctx, &id)) {
            let old_fields = fov_fields(old_fov, old);
            for (key, value) in fov_fields(new_fov, next) {
                if old_fields.get(&key) != Some(&value) {
                    changes.push((id.clone(), key));
                }
            }
        }
    }
    changes.sort_unstable();
    changes.dedup();
    changes.retain(|(id, key)| !already_reported(id, key));
    // Derived changes are local engine state, not outbound game writes. Commit
    // the complete surface and lens before publishing any of these callbacks.
    world::pose_events(lua, ctx, changes)
}

fn frame(lua: &Lua, ctx: &WorldRef, id: &str) -> mlua::Result<CFrameValue> {
    let value = values::from_json(lua, &world::get_property(ctx, id, "CFrame")?)?;
    let Value::UserData(value) = value else {
        return Err(error("camera requires a CFrame"));
    };
    let cf = value.borrow::<CFrameValue>()?.clone();
    validate_frame(&cf)?;
    Ok(cf)
}
fn validate_frame(cf: &CFrameValue) -> mlua::Result<()> {
    if !cf.rotation_known
        || cf
            .position
            .iter()
            .chain(&cf.rotation)
            .any(|v| !v.is_finite() || v.abs() > f32::MAX as f64)
    {
        return Err(error("camera requires a complete finite CFrame"));
    }
    for i in 0..3 {
        for j in 0..3 {
            let dot = (0..3)
                .map(|k| cf.rotation[k * 3 + i] * cf.rotation[k * 3 + j])
                .sum::<f64>();
            if (dot - if i == j { 1. } else { 0. }).abs() > 2e-4 {
                return Err(error("camera rotation must be orthonormal"));
            }
        }
    }
    let r = cf.rotation;
    let determinant = r[0] * (r[4] * r[8] - r[5] * r[7]) - r[1] * (r[3] * r[8] - r[5] * r[6])
        + r[2] * (r[3] * r[7] - r[4] * r[6]);
    if determinant < 0. {
        return Err(error("camera rotation must be right handed"));
    }
    Ok(())
}
fn rotate(r: [f64; 9], v: [f64; 3]) -> [f64; 3] {
    std::array::from_fn(|i| (0..3).map(|j| r[i * 3 + j] * v[j]).sum())
}
fn lens(ctx: &WorldRef, id: &str, vp: Surface) -> mlua::Result<[f64; 2]> {
    // The pinned host supports perspective projection; do not interpret an
    // explicitly supplied orthographic camera as a perspective camera.
    if let Ok(kind) = world::get_property(ctx, id, "ProjectionType") {
        if kind.pointer("/$enum/name").and_then(Json::as_str) != Some("Perspective")
            && kind.as_i64() != Some(0)
        {
            return Err(error("orthographic camera projection is not implemented"));
        }
    }
    let f = vp.size[1] / (2. * (vertical(ctx, id)?.to_radians() / 2.).tan());
    let stretch = scalar(ctx, id, "ViewStretch")?;
    if stretch <= 0. {
        return Err(error("camera ViewStretch must be positive"));
    }
    if stretch == 1. {
        return Ok([f, f]);
    }
    match mode(ctx, id)? {
        0 => Ok([f * stretch, f]),
        2 if vp.size[0] > vp.size[1] => Ok([f, f * stretch]),
        2 => Ok([f * stretch, f]),
        _ => Err(error(
            "non-unit ViewStretch with Diagonal FieldOfViewMode is not implemented",
        )),
    }
}
fn project(
    lua: &Lua,
    ctx: &WorldRef,
    id: &str,
    args: MultiValue,
    screen: bool,
) -> mlua::Result<MultiValue> {
    camera(ctx, id)?;
    if args.len() != 1 {
        return Err(error("camera projection expects one Vector3"));
    }
    let Value::Vector(p) = args[0] else {
        return Err(error("camera projection expects a Vector3"));
    };
    let p = [p.x() as f64, p.y() as f64, p.z() as f64];
    if p.iter().any(|n| !n.is_finite()) {
        return Err(error("world point must be finite"));
    }
    let cf = frame(lua, ctx, id)?;
    let v = std::array::from_fn::<_, 3, _>(|i| p[i] - cf.position[i]);
    let local = std::array::from_fn::<_, 3, _>(|i| {
        (0..3).map(|j| cf.rotation[j * 3 + i] * v[j]).sum::<f64>()
    });
    let vp = surface(ctx, id);
    let focal = lens(ctx, id, vp)?;
    let depth = -local[2];
    let x = vp.size[0] / 2. + focal[0] * local[0] / depth;
    let y = vp.size[1] / 2. - focal[1] * local[1] / depth;
    // tan(pi/4) can land one ulp below 1. Don't reject an exact frustum
    // boundary because of f64 roundoff; this is much smaller than a pixel.
    let roundoff = 16. * f64::EPSILON * vp.size[0].max(vp.size[1]).max(1.);
    let on_screen = depth > 0.
        && x >= vp.device[0] - roundoff
        && y >= vp.device[1] - roundoff
        && x <= vp.size[0] - vp.device[2] + roundoff
        && y <= vp.size[1] - vp.device[3] + roundoff;
    let inset = if screen { vp.core } else { vp.device };
    Ok(MultiValue::from_vec(vec![
        Value::Vector(Vector::new(
            (x - inset[0]) as f32,
            (y - inset[1]) as f32,
            depth as f32,
        )),
        Value::Boolean(on_screen),
    ]))
}
/// Build a world-space ray from a viewport/screen point. Shared with local
/// mouse picking used by VirtualUser and Player:GetMouse().
pub(crate) fn screen_ray(
    lua: &Lua,
    ctx: &WorldRef,
    id: &str,
    point: [f64; 2],
    screen: bool,
) -> mlua::Result<([f64; 3], [f64; 3])> {
    camera(ctx, id)?;
    let vp = surface(ctx, id);
    let focal = lens(ctx, id, vp)?;
    let cf = frame(lua, ctx, id)?;
    let inset = if screen { vp.core } else { vp.device };
    let x = point[0] + inset[0];
    let y = point[1] + inset[1];
    let mut direction = rotate(
        cf.rotation,
        [
            (x - vp.size[0] / 2.) / focal[0],
            (vp.size[1] / 2. - y) / focal[1],
            -1.,
        ],
    );
    let length = direction[0].hypot(direction[1]).hypot(direction[2]);
    if !length.is_finite() || length == 0. {
        return Err(error("camera ray has no finite direction"));
    }
    direction.iter_mut().for_each(|n| *n /= length);
    let forward = -(direction[0] * cf.rotation[2]
        + direction[1] * cf.rotation[5]
        + direction[2] * cf.rotation[8]);
    let near = scalar(ctx, id, "NearPlaneZ")?;
    if near > 0. || forward <= 0. {
        return Err(error("invalid camera near plane"));
    }
    let origin = std::array::from_fn::<_, 3, _>(|i| cf.position[i] - (near / forward) * direction[i]);
    if origin
        .iter()
        .chain(&direction)
        .any(|n| !n.is_finite() || n.abs() > f32::MAX as f64)
    {
        return Err(error("camera ray exceeds finite Vector3 range"));
    }
    Ok((origin, direction))
}

fn point_to_ray(
    lua: &Lua,
    ctx: &WorldRef,
    id: &str,
    args: MultiValue,
    screen: bool,
) -> mlua::Result<MultiValue> {
    if !(2..=3).contains(&args.len()) {
        return Err(error("camera ray expects x, y and optional depth"));
    }
    let number = |v: &Value| -> mlua::Result<f64> {
        let n = match v {
            Value::Integer(n) => *n as f64,
            Value::Number(n) => *n,
            _ => return Err(error("ray coordinates must be numbers")),
        };
        if !n.is_finite() {
            return Err(error("ray coordinates must be finite"));
        }
        Ok(n)
    };
    let x = number(&args[0])?;
    let y = number(&args[1])?;
    let (mut origin, direction) = screen_ray(lua, ctx, id, [x, y], screen)?;
    if args.len() == 3 && !matches!(args[2], Value::Nil) {
        let depth = number(&args[2])?;
        for i in 0..3 {
            origin[i] += depth * direction[i];
        }
    }
    Ok(MultiValue::from_vec(vec![values::from_json(
        lua,
        &json!({"$ray":[origin,direction]}),
    )?]))
}

fn set_lens(lua: &Lua, ctx: &WorldRef, id: &str, key: &str, value: Value) -> mlua::Result<bool> {
    if !world::is_a(ctx, id, "Camera") {
        return Ok(false);
    }
    camera(ctx, id)?;
    let vp = surface(ctx, id);
    let mut fields = if key == "FieldOfViewMode" {
        let m = mode_value(&values::to_json(lua, &value)?)?;
        let mut fields = fov_fields(vertical(ctx, id)?, vp);
        fields.insert(key.into(), mode_json(m));
        fields
    } else {
        let n = match value {
            Value::Integer(n) => n as f64,
            Value::Number(n) => n,
            _ => return Err(error("field of view expects a number")),
        };
        if !n.is_finite() {
            return Err(error("field of view must be finite"));
        }
        let fov = if key == "FieldOfView" {
            n.clamp(1., 120.)
        } else {
            let axis = if key == "DiagonalFieldOfView" { 1 } else { 2 };
            ((n.clamp(1., 179.).to_radians() / 2.).tan() * vp.size[1] / vp.axis(axis))
                .atan()
                .to_degrees()
                * 2.
        };
        fov_fields(fov.clamp(1., 120.), vp)
    };
    let changes = world::apply_pose_batch(
        ctx,
        &[world::PoseWrite {
            id: id.into(),
            fields: std::mem::take(&mut fields),
        }],
        false,
    )?;
    world::pose_events(lua, ctx, changes)?;
    Ok(true)
}

/// CameraSubject defaults to the local character's Humanoid once it exists;
/// the engine always reports something for a client camera.
fn camera_subject(lua: &Lua, ctx: &WorldRef, id: &str) -> mlua::Result<Option<Value>> {
    if !world::is_a(ctx, id, "Camera") {
        return Ok(None);
    }
    if let Ok(value) = world::get_property(ctx, id, "CameraSubject") {
        if !value.is_null() {
            return values::from_json(lua, &value).map(Some);
        }
    }
    let Some(player) = ctx
        .borrow()
        .snapshot
        .get("local_player")
        .and_then(Json::as_str)
        .map(str::to_owned)
    else {
        return Ok(Some(Value::Nil));
    };
    let character = world::get_property(ctx, &player, "Character")
        .ok()
        .and_then(|v| v.get("$ref").and_then(Json::as_str).map(str::to_owned));
    // The Character ref lags on streaming servers; match the model by name.
    let character = character.or_else(|| {
        let world = ctx.borrow();
        let name = world.nodes.header_name(&player)?.into_owned();
        let workspace = world.services.get("Workspace")?.clone();
        drop(world);
        world::children(ctx, &workspace).into_iter().find(|child| {
            let w = ctx.borrow();
            w.nodes.is_live(child)
                && w.nodes.class_name(child) == Some("Model")
                && w.nodes.name_matches(child, &name)
        })
    });
    let Some(character) = character else {
        return Ok(Some(Value::Nil));
    };
    let humanoid = world::children(ctx, &character)
        .into_iter()
        .find(|child| world::is_a(ctx, child, "Humanoid"));
    if let Some(humanoid) = humanoid {
        return world::instance(lua, ctx, &humanoid).map(Some);
    }
    // Before the character arrives the engine still reports a subject for a
    // local camera; use any character Humanoid so `.Position` never nils.
    let fallback = world::ordered_matching_ids(ctx, |class| class == "Humanoid")
        .into_iter()
        .next();
    match fallback {
        Some(humanoid) => world::instance(lua, ctx, &humanoid).map(Some),
        None => Ok(Some(Value::Nil)),
    }
}

const IDENTITY_ROT: [f64; 9] = [1., 0., 0., 0., 1., 0., 0., 0., 1.];
const CAMERA_TYPES: [&str; 8] = [
    "Fixed",
    "Attach",
    "Watch",
    "Track",
    "Follow",
    "Custom",
    "Scriptable",
    "Orbital",
];
const MAX_CAST_POINTS: usize = 1024;
const MAX_IGNORE_INSTANCES: usize = 4096;

fn camera_type_json(code: i32) -> Json {
    let name = CAMERA_TYPES.get(code as usize).copied().unwrap_or("Custom");
    json!({"$enum":{"type":"CameraType","name":name,"value":code}})
}

fn parse_camera_type(value: &Json) -> mlua::Result<i32> {
    if let Some(item) = value.get("$enum") {
        if item.get("type").and_then(Json::as_str) != Some("CameraType") {
            return Err(error("CameraType expects Enum.CameraType"));
        }
        if let Some(code) = item.get("value").and_then(Json::as_i64) {
            if (0..=7).contains(&code) {
                return Ok(code as i32);
            }
        }
        if let Some(name) = item.get("name").and_then(Json::as_str) {
            if let Some(idx) = CAMERA_TYPES.iter().position(|&n| n == name) {
                return Ok(idx as i32);
            }
        }
        return Err(error("invalid CameraType"));
    }
    if let Some(code) = value.as_i64() {
        if (0..=7).contains(&code) {
            return Ok(code as i32);
        }
    }
    if let Some(name) = value.as_str() {
        if let Some(idx) = CAMERA_TYPES.iter().position(|&n| n == name) {
            return Ok(idx as i32);
        }
    }
    Err(error("CameraType expects Enum.CameraType"))
}

fn focus_frame(lua: &Lua, ctx: &WorldRef, id: &str) -> mlua::Result<CFrameValue> {
    match world::get_property(ctx, id, "Focus") {
        Ok(raw) if !raw.is_null() => {
            let val = values::from_json(lua, &raw)?;
            let Value::UserData(ud) = val else {
                return Err(error("Camera.Focus requires a CFrame"));
            };
            let cf = ud.borrow::<CFrameValue>()?.clone();
            validate_frame(&cf)?;
            Ok(cf)
        }
        _ => Ok(CFrameValue::new([0., 0., -20.], IDENTITY_ROT)),
    }
}

fn head_scale_val(ctx: &WorldRef, id: &str) -> f64 {
    world::get_property(ctx, id, "HeadScale")
        .ok()
        .and_then(|v| v.as_f64())
        .filter(|n| n.is_finite() && *n > 0.)
        .unwrap_or(1.0)
}

fn bool_prop_or(ctx: &WorldRef, id: &str, key: &str, default: bool) -> bool {
    world::get_property(ctx, id, key)
        .ok()
        .and_then(|v| v.as_bool())
        .unwrap_or(default)
}

fn set_camera_cframe(lua: &Lua, ctx: &WorldRef, id: &str, cf: CFrameValue) -> mlua::Result<()> {
    validate_frame(&cf)?;
    let ud = Value::UserData(lua.create_userdata(cf)?);
    let encoded = values::to_json(lua, &ud)?;
    let changes = world::apply_pose_batch(
        ctx,
        &[world::PoseWrite {
            id: id.into(),
            fields: [
                ("CFrame".into(), encoded.clone()),
                ("CoordinateFrame".into(), encoded),
            ]
            .into_iter()
            .collect(),
        }],
        false,
    )?;
    world::pose_events(lua, ctx, changes)
}

fn finite_number_arg(value: Option<&Value>, label: &str) -> mlua::Result<f64> {
    let n = match value {
        Some(Value::Integer(n)) => *n as f64,
        Some(Value::Number(n)) => *n,
        _ => return Err(error(format!("{label} expects a number"))),
    };
    if !n.is_finite() {
        return Err(error(format!("{label} must be finite")));
    }
    Ok(n)
}

fn cframe_arg(value: Option<&Value>, label: &str) -> mlua::Result<CFrameValue> {
    let Some(Value::UserData(ud)) = value else {
        return Err(error(format!("{label} expects a CFrame")));
    };
    let cf = ud
        .borrow::<CFrameValue>()
        .map_err(|_| error(format!("{label} expects a CFrame")))?
        .clone();
    validate_frame(&cf)?;
    Ok(cf)
}

#[inline]
fn mat_mul(a: [f64; 9], b: [f64; 9]) -> [f64; 9] {
    [
        a[0] * b[0] + a[1] * b[3] + a[2] * b[6],
        a[0] * b[1] + a[1] * b[4] + a[2] * b[7],
        a[0] * b[2] + a[1] * b[5] + a[2] * b[8],
        a[3] * b[0] + a[4] * b[3] + a[5] * b[6],
        a[3] * b[1] + a[4] * b[4] + a[5] * b[7],
        a[3] * b[2] + a[4] * b[5] + a[5] * b[8],
        a[6] * b[0] + a[7] * b[3] + a[8] * b[6],
        a[6] * b[1] + a[7] * b[4] + a[8] * b[7],
        a[6] * b[2] + a[7] * b[5] + a[8] * b[8],
    ]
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
fn normalize3_or(v: [f64; 3], fallback: [f64; 3]) -> [f64; 3] {
    let len = v[0].hypot(v[1]).hypot(v[2]);
    if len.is_finite() && len > 1e-12 {
        [v[0] / len, v[1] / len, v[2] / len]
    } else {
        fallback
    }
}

#[inline]
fn reorthonormalize(r: [f64; 9]) -> [f64; 9] {
    let y_approx = [r[1], r[4], r[7]];
    let z = normalize3_or([r[2], r[5], r[8]], [0., 0., 1.]);
    let x = normalize3_or(cross3(y_approx, z), [1., 0., 0.]);
    let y = normalize3_or(cross3(z, x), [0., 1., 0.]);
    [x[0], y[0], z[0], x[1], y[1], z[1], x[2], y[2], z[2]]
}

#[inline]
fn rodrigues(axis: [f64; 3], theta: f64) -> [f64; 9] {
    let [kx, ky, kz] = axis;
    let (s, c) = theta.sin_cos();
    let omc = 1. - c;
    [
        c + kx * kx * omc,
        kx * ky * omc - kz * s,
        kx * kz * omc + ky * s,
        ky * kx * omc + kz * s,
        c + ky * ky * omc,
        ky * kz * omc - kx * s,
        kz * kx * omc - ky * s,
        kz * ky * omc + kx * s,
        c + kz * kz * omc,
    ]
}

fn get_render_cframe(
    lua: &Lua,
    ctx: &WorldRef,
    id: &str,
    args: MultiValue,
) -> mlua::Result<MultiValue> {
    camera(ctx, id)?;
    if !args.is_empty() {
        return Err(error("GetRenderCFrame takes no arguments"));
    }
    let cf = frame(lua, ctx, id)?;
    let _scale = head_scale_val(ctx, id);
    Ok(MultiValue::from_vec(vec![Value::UserData(
        lua.create_userdata(cf)?,
    )]))
}

fn pan_units(lua: &Lua, ctx: &WorldRef, id: &str, args: MultiValue) -> mlua::Result<MultiValue> {
    camera(ctx, id)?;
    if args.len() != 1 {
        return Err(error("PanUnits expects one numeric argument"));
    }
    let units = finite_number_arg(args.front(), "PanUnits")?;
    let cf = frame(lua, ctx, id)?;
    let focus = focus_frame(lua, ctx, id)?;
    let angle = units * (std::f64::consts::PI / 4.0);
    let (s, c) = angle.sin_cos();
    let ry = [c, 0., s, 0., 1., 0., -s, 0., c];
    let offset = [
        cf.position[0] - focus.position[0],
        cf.position[1] - focus.position[1],
        cf.position[2] - focus.position[2],
    ];
    let rot_offset = rotate(ry, offset);
    let new_pos = [
        focus.position[0] + rot_offset[0],
        focus.position[1] + rot_offset[1],
        focus.position[2] + rot_offset[2],
    ];
    let new_rot = reorthonormalize(mat_mul(ry, cf.rotation));
    set_camera_cframe(lua, ctx, id, CFrameValue::new(new_pos, new_rot))?;
    Ok(MultiValue::new())
}

fn tilt_units(lua: &Lua, ctx: &WorldRef, id: &str, args: MultiValue) -> mlua::Result<MultiValue> {
    camera(ctx, id)?;
    if args.len() != 1 {
        return Err(error("TiltUnits expects one numeric argument"));
    }
    let units = finite_number_arg(args.front(), "TiltUnits")?;
    let cf = frame(lua, ctx, id)?;
    let focus = focus_frame(lua, ctx, id)?;
    let step = units * (std::f64::consts::PI / 18.0);
    let max_elev = 80.0_f64.to_radians();
    let offset = [
        cf.position[0] - focus.position[0],
        cf.position[1] - focus.position[1],
        cf.position[2] - focus.position[2],
    ];
    let dist = offset[0].hypot(offset[1]).hypot(offset[2]);
    let (new_pos, new_rot) = if dist > 1e-6 {
        let horiz = offset[0].hypot(offset[2]);
        let cur_elev = offset[1].atan2(horiz);
        let target_elev = (cur_elev + step).clamp(-max_elev, max_elev);
        let actual_delta = target_elev - cur_elev;
        let axis = if horiz > 1e-9 {
            [offset[2] / horiz, 0., -offset[0] / horiz]
        } else {
            normalize3_or([cf.rotation[0], 0., cf.rotation[6]], [1., 0., 0.])
        };
        let r_pitch = rodrigues(axis, -actual_delta);
        let rot_offset = rotate(r_pitch, offset);
        (
            [
                focus.position[0] + rot_offset[0],
                focus.position[1] + rot_offset[1],
                focus.position[2] + rot_offset[2],
            ],
            reorthonormalize(mat_mul(r_pitch, cf.rotation)),
        )
    } else {
        let cur_elev = cf.rotation[5].clamp(-1., 1.).asin();
        let target_elev = (cur_elev + step).clamp(-max_elev, max_elev);
        let actual_delta = target_elev - cur_elev;
        let axis = normalize3_or([cf.rotation[0], 0., cf.rotation[6]], [1., 0., 0.]);
        let r_pitch = rodrigues(axis, -actual_delta);
        (cf.position, reorthonormalize(mat_mul(r_pitch, cf.rotation)))
    };
    set_camera_cframe(lua, ctx, id, CFrameValue::new(new_pos, new_rot))?;
    Ok(MultiValue::new())
}

fn zoom_limits(ctx: &WorldRef, id: &str) -> (f64, f64) {
    let player = ctx
        .borrow()
        .snapshot
        .get("local_player")
        .and_then(Json::as_str)
        .map(str::to_owned);
    let min_zoom = player
        .as_deref()
        .and_then(|p| world::get_property(ctx, p, "CameraMinZoomDistance").ok())
        .and_then(|v| v.as_f64())
        .filter(|v| v.is_finite() && *v >= 0.5)
        .unwrap_or(0.5);
    let max_zoom = world::get_property(ctx, id, "MaxZoomDistance")
        .ok()
        .and_then(|v| v.as_f64())
        .filter(|v| v.is_finite() && *v >= min_zoom)
        .or_else(|| {
            player
                .as_deref()
                .and_then(|p| world::get_property(ctx, p, "CameraMaxZoomDistance").ok())
                .and_then(|v| v.as_f64())
                .filter(|v| v.is_finite() && *v >= min_zoom)
        })
        .unwrap_or_else(|| 400.0_f64.max(min_zoom));
    (min_zoom, max_zoom)
}

fn zoom(lua: &Lua, ctx: &WorldRef, id: &str, args: MultiValue) -> mlua::Result<MultiValue> {
    camera(ctx, id)?;
    if args.len() != 1 {
        return Err(error("Zoom expects one numeric distance"));
    }
    let requested = finite_number_arg(args.front(), "Zoom")?;
    let cf = frame(lua, ctx, id)?;
    let focus = focus_frame(lua, ctx, id)?;
    let (min_zoom, max_zoom) = zoom_limits(ctx, id);
    let dist = requested.clamp(min_zoom, max_zoom);
    let diff = [
        cf.position[0] - focus.position[0],
        cf.position[1] - focus.position[1],
        cf.position[2] - focus.position[2],
    ];
    let fallback_back = normalize3_or(
        [cf.rotation[2], cf.rotation[5], cf.rotation[8]],
        [0., 0., 1.],
    );
    let dir = normalize3_or(diff, fallback_back);
    let new_pos = [
        focus.position[0] + dir[0] * dist,
        focus.position[1] + dir[1] * dist,
        focus.position[2] + dir[2] * dist,
    ];
    set_camera_cframe(lua, ctx, id, CFrameValue::new(new_pos, cf.rotation))?;
    Ok(MultiValue::from_vec(vec![Value::Boolean(true)]))
}

fn interpolate(lua: &Lua, ctx: &WorldRef, id: &str, args: MultiValue) -> mlua::Result<MultiValue> {
    camera(ctx, id)?;
    if args.len() != 3 {
        return Err(error(
            "Interpolate expects endPos, endFocus, and duration",
        ));
    }
    let end_pos = cframe_arg(args.get(0), "Interpolate endPos")?;
    let end_focus = cframe_arg(args.get(1), "Interpolate endFocus")?;
    let duration = finite_number_arg(args.get(2), "Interpolate duration")?;

    set_camera_cframe(lua, ctx, id, end_pos)?;
    let focus_ud = Value::UserData(lua.create_userdata(end_focus)?);
    let focus_json = values::to_json(lua, &focus_ud)?;
    world::set_property(lua, ctx, id, "Focus", focus_json)?;

    let seq = {
        let mut w = ctx.borrow_mut();
        let entry = w.camera_state.interp_seq.entry(id.to_owned()).or_insert(0);
        *entry = entry.wrapping_add(1).max(1);
        *entry
    };

    let has_scheduler = lua
        .app_data_ref::<super::scheduler::SchedulerRef>()
        .is_some();
    if duration > 0. && has_scheduler {
        let delay_fn = lua
            .globals()
            .get::<mlua::Table>("task")
            .ok()
            .and_then(|t| t.get::<mlua::Function>("delay").ok());
        if let Some(delay_fn) = delay_fn {
            let weak = std::rc::Rc::downgrade(ctx);
            let cam_id = id.to_owned();
            let clamped_duration = duration.min(3600.0);
            let cb = lua.create_function(move |lua, ()| {
                let Some(ctx) = weak.upgrade() else {
                    return Ok(());
                };
                let current_seq = ctx
                    .borrow()
                    .camera_state
                    .interp_seq
                    .get(&cam_id)
                    .copied()
                    .unwrap_or(0);
                if current_seq != seq {
                    return Ok(());
                }
                ctx.borrow_mut().camera_state.interp_seq.remove(&cam_id);
                if camera(&ctx, &cam_id).is_ok() {
                    super::signals::fire(
                        lua,
                        &ctx,
                        &cam_id,
                        "InterpolationFinished",
                        MultiValue::new(),
                    )?;
                }
                Ok(())
            })?;
            delay_fn.call::<Value>((clamped_duration, cb))?;
            return Ok(MultiValue::new());
        }
    }
    ctx.borrow_mut().camera_state.interp_seq.remove(id);
    super::signals::fire(lua, ctx, id, "InterpolationFinished", MultiValue::new())?;
    Ok(MultiValue::new())
}

// ---------- Zero-materialization spatial wallcheck & popper ray queries ----------

#[derive(Clone, Copy)]
struct CamAabb {
    low: [f64; 3],
    high: [f64; 3],
}

impl CamAabb {
    #[inline]
    fn from_point(p: [f64; 3]) -> Self {
        Self { low: p, high: p }
    }

    #[inline]
    fn extend(&mut self, p: [f64; 3]) {
        for i in 0..3 {
            self.low[i] = self.low[i].min(p[i]);
            self.high[i] = self.high[i].max(p[i]);
        }
    }

    #[inline]
    fn from_segment(a: [f64; 3], b: [f64; 3]) -> Self {
        Self {
            low: [a[0].min(b[0]), a[1].min(b[1]), a[2].min(b[2])],
            high: [a[0].max(b[0]), a[1].max(b[1]), a[2].max(b[2])],
        }
    }

    #[inline]
    fn overlaps_center_extents(self, pos: [f64; 3], ext: [f64; 3]) -> bool {
        pos[0] + ext[0] >= self.low[0]
            && pos[0] - ext[0] <= self.high[0]
            && pos[1] + ext[1] >= self.low[1]
            && pos[1] - ext[1] <= self.high[1]
            && pos[2] + ext[2] >= self.low[2]
            && pos[2] - ext[2] <= self.high[2]
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum CamPartKind {
    NotCandidate,
    Part,
    Primitive(i64),
    Mesh,
}

#[inline]
fn cam_part_kind(class_name: &str) -> CamPartKind {
    match class_name {
        "Part" => CamPartKind::Part,
        "WedgePart" => CamPartKind::Primitive(3),
        "CornerWedgePart" => CamPartKind::Primitive(4),
        "Seat" | "VehicleSeat" | "SpawnLocation" | "TrussPart" => CamPartKind::Primitive(1),
        "MeshPart" | "UnionOperation" | "PartOperation" | "NegateOperation"
        | "IntersectOperation" | "TriangleMeshPart" => CamPartKind::Mesh,
        "Terrain" | "Model" | "Folder" | "Attachment" | "WeldConstraint" | "Weld"
        | "Motor6D" | "Motor" | "Snap" | "ManualWeld" | "Script" | "LocalScript"
        | "ModuleScript" | "Humanoid" | "Player" | "Camera" | "ViewportCamera" | "Frame"
        | "TextLabel" | "TextButton" | "TextBox" | "ImageLabel" | "ImageButton"
        | "ScrollingFrame" | "UIStroke" | "UICorner" | "UIListLayout" | "UIPadding"
        | "UIScale" | "UIGradient" | "UIAspectRatioConstraint" | "ScreenGui" | "BillboardGui"
        | "SurfaceGui" | "Decal" | "Texture" | "Sound" | "ParticleEmitter" | "Beam" | "Trail"
        | "PointLight" | "SpotLight" | "SurfaceLight" | "Animation" | "Animator"
        | "AnimationTrack" | "BoolValue" | "NumberValue" | "IntValue" | "StringValue"
        | "ObjectValue" | "Vector3Value" | "CFrameValue" | "Color3Value" | "BrickColorValue"
        | "RayValue" | "RemoteEvent" | "RemoteFunction" | "BindableEvent"
        | "BindableFunction" | "Accessory" | "Tool" | "Shirt" | "Pants" | "BodyColors"
        | "SpecialMesh" | "BlockMesh" | "CylinderMesh" | "SurfaceAppearance" | "Highlight"
        | "ProximityPrompt" | "ClickDetector" | "Configuration" | "DataModel" | "Workspace"
        | "WorldModel" | "ReplicatedStorage" | "Players" | "StarterGui" => {
            CamPartKind::NotCandidate
        }
        _ => {
            let chain = world::class_chain(class_name);
            if chain.iter().any(|c| c == "Terrain") {
                CamPartKind::NotCandidate
            } else if chain.iter().any(|c| c == "TriangleMeshPart") {
                CamPartKind::Mesh
            } else if chain.iter().any(|c| c == "Part") {
                CamPartKind::Part
            } else if chain.iter().any(|c| c == "BasePart") {
                CamPartKind::Primitive(1)
            } else {
                CamPartKind::NotCandidate
            }
        }
    }
}

#[inline]
fn any_parent_cow<'w>(world: &'w world::World, cur: &str) -> Option<std::borrow::Cow<'w, str>> {
    if !world.nodes.is_materialized(cur) {
        let proj = world.nodes.projected(cur)?;
        return match proj.parent_str() {
            rove_client_core::world::ReadOnlyField::Value(p) => {
                Some(std::borrow::Cow::Borrowed(p))
            }
            _ => None,
        };
    }
    if world.nodes.projected(cur).is_none() {
        return world
            .nodes
            .peek(cur)?
            .parent
            .as_deref()
            .map(std::borrow::Cow::Borrowed);
    }
    world.nodes.parent(cur).flatten().map(std::borrow::Cow::Owned)
}

fn resolve_camera_root(world: &world::World, cam_id: &str) -> Option<String> {
    let mut cur_borrowed: Option<&str> = Some(cam_id);
    let mut cur_owned: Option<String> = None;
    for _ in 0..256 {
        let cur = cur_borrowed.unwrap_or_else(|| cur_owned.as_deref().unwrap());
        if cur != cam_id && world.nodes.is_live(cur) {
            if let Some(cls) = world.nodes.class_name(cur) {
                if cls == "Workspace"
                    || cls == "WorldModel"
                    || world::class_chain(cls)
                        .iter()
                        .any(|b| b == "Workspace" || b == "WorldModel")
                {
                    return Some(cur.to_owned());
                }
            }
        }
        let Some(parent) = any_parent_cow(world, cur) else {
            break;
        };
        match parent {
            std::borrow::Cow::Borrowed(b) => {
                cur_borrowed = Some(b);
                cur_owned = None;
            }
            std::borrow::Cow::Owned(o) => {
                cur_borrowed = None;
                cur_owned = Some(o);
            }
        }
    }
    let ws = world.services.get("Workspace")?;
    world.nodes.is_live(ws).then(|| ws.clone())
}

enum IgnoreSet<'a> {
    Empty,
    Small(&'a [String]),
    Large(HashSet<&'a str>),
}

impl<'a> IgnoreSet<'a> {
    fn new(ids: &'a [String]) -> Self {
        if ids.is_empty() {
            Self::Empty
        } else if ids.len() <= 8 {
            Self::Small(ids)
        } else {
            Self::Large(ids.iter().map(String::as_str).collect())
        }
    }

    #[inline]
    fn is_empty(&self) -> bool {
        matches!(self, Self::Empty)
    }

    #[inline]
    fn contains(&self, id: &str) -> bool {
        match self {
            Self::Empty => false,
            Self::Small(s) => s.iter().any(|x| x == id),
            Self::Large(set) => set.contains(id),
        }
    }
}

fn is_ignored_fast(world: &world::World, id: &str, ignore: &IgnoreSet<'_>) -> bool {
    if ignore.is_empty() {
        return false;
    }
    let mut cur_borrowed: Option<&str> = Some(id);
    let mut cur_owned: Option<String> = None;
    for _ in 0..4096 {
        let cur = cur_borrowed.unwrap_or_else(|| cur_owned.as_deref().unwrap());
        if ignore.contains(cur) {
            return true;
        }
        let Some(parent) = any_parent_cow(world, cur) else {
            break;
        };
        match parent {
            std::borrow::Cow::Borrowed(b) => {
                cur_borrowed = Some(b);
                cur_owned = None;
            }
            std::borrow::Cow::Owned(o) => {
                cur_borrowed = None;
                cur_owned = Some(o);
            }
        }
    }
    false
}

fn in_root_fast(
    world: &world::World,
    id: &str,
    root: &str,
    known: &mut HashMap<String, bool>,
) -> bool {
    if let Some(&ans) = known.get(id) {
        return ans;
    }
    let mut inline_borrowed: [&str; 16] = [""; 16];
    let mut inline_owned: [Option<String>; 16] = std::array::from_fn(|_| None);
    let mut depth = 0usize;
    let mut cur_borrowed: Option<&str> = Some(id);
    let mut cur_owned: Option<String> = None;

    let answer = loop {
        let cur = cur_borrowed.unwrap_or_else(|| cur_owned.as_deref().unwrap());
        if depth > 0 {
            if let Some(&ans) = known.get(cur) {
                break ans;
            }
        }
        for prev in 0..depth.min(16) {
            let prev_s = if !inline_borrowed[prev].is_empty() {
                inline_borrowed[prev]
            } else {
                inline_owned[prev].as_deref().unwrap_or("")
            };
            if prev_s == cur {
                return false;
            }
        }
        if depth < 16 {
            if let Some(b) = cur_borrowed {
                inline_borrowed[depth] = b;
            } else {
                inline_owned[depth] = cur_owned.clone();
            }
        }
        depth += 1;
        if depth > 4096 || !world.nodes.is_live(cur) {
            break false;
        }
        let Some(cls) = world.nodes.class_name(cur) else {
            break false;
        };
        if matches!(cls, "Workspace" | "WorldModel") {
            break cur == root;
        }
        let Some(parent) = any_parent_cow(world, cur) else {
            break false;
        };
        match parent {
            std::borrow::Cow::Borrowed(b) => {
                cur_borrowed = Some(b);
                cur_owned = None;
            }
            std::borrow::Cow::Owned(o) => {
                cur_borrowed = None;
                cur_owned = Some(o);
            }
        }
    };

    // Only memoize non-leaf ancestor containers so a 100k flat Workspace allocates 0 Strings.
    let limit = depth.min(16);
    if limit > 1 {
        for prev in 1..limit {
            let s = if !inline_borrowed[prev].is_empty() {
                inline_borrowed[prev].to_owned()
            } else {
                inline_owned[prev].take().unwrap_or_default()
            };
            if !s.is_empty() {
                known.insert(s, answer);
            }
        }
    }
    answer
}

#[inline]
fn validate_part_rot(rot: &[f64; 9]) -> Option<bool> {
    if *rot == IDENTITY_ROT {
        return Some(true);
    }
    if !rot.iter().all(|x| x.is_finite()) {
        return None;
    }
    for a in 0..3 {
        for b in a..3 {
            let d = rot[a] * rot[b] + rot[3 + a] * rot[3 + b] + rot[6 + a] * rot[6 + b];
            let target = if a == b { 1. } else { 0. };
            if (d - target).abs() > 1e-3 {
                return None;
            }
        }
    }
    let det = rot[0] * (rot[4] * rot[8] - rot[5] * rot[7])
        - rot[1] * (rot[3] * rot[8] - rot[5] * rot[6])
        + rot[2] * (rot[3] * rot[7] - rot[4] * rot[6]);
    ((det - 1.).abs() <= 1e-3).then_some(false)
}

#[inline]
fn parse_size_json(v: &Json) -> Option<[f64; 3]> {
    let a = v.get("$vector3")?.as_array()?;
    if a.len() != 3 {
        return None;
    }
    let mut out = [0.; 3];
    for i in 0..3 {
        let n = a[i].as_f64()?;
        if !n.is_finite() || n <= 0. || n > f32::MAX as f64 {
            return None;
        }
        out[i] = n;
    }
    Some(out)
}

#[inline]
fn parse_cframe_json(v: &Json) -> Option<([f64; 3], [f64; 9], bool)> {
    let inner = v.get("$cframe").unwrap_or(v);
    let p = inner.get("position")?.as_array()?;
    if p.len() != 3 {
        return None;
    }
    let mut pos = [0.; 3];
    for i in 0..3 {
        let n = p[i].as_f64()?;
        if !n.is_finite() {
            return None;
        }
        pos[i] = n;
    }
    let Some(r_val) = inner.get("rotation") else {
        return Some((pos, IDENTITY_ROT, true));
    };
    let r = r_val.as_array()?;
    if r.len() != 9 {
        return None;
    }
    let mut rot = [0.; 9];
    for i in 0..9 {
        rot[i] = r[i].as_f64()?;
    }
    let is_id = validate_part_rot(&rot)?;
    Some((pos, rot, is_id))
}

#[inline]
fn obb_extents(rot: &[f64; 9], half: [f64; 3], is_identity: bool) -> [f64; 3] {
    if is_identity {
        return half;
    }
    [
        rot[0].abs() * half[0] + rot[1].abs() * half[1] + rot[2].abs() * half[2],
        rot[3].abs() * half[0] + rot[4].abs() * half[1] + rot[5].abs() * half[2],
        rot[6].abs() * half[0] + rot[7].abs() * half[1] + rot[8].abs() * half[2],
    ]
}

fn read_projected_part_pose(
    world: &world::World,
    proj: &crate::engine_world_projection::ProjectedNode,
    class_name: &str,
    server_owned: bool,
) -> Option<([f64; 3], [f64; 3], [f64; 9], bool)> {
    let raw = proj.raw();
    let check_size = |s: [f64; 3]| -> Option<[f64; 3]> {
        s.iter()
            .all(|&v| v.is_finite() && v > 0. && v <= f32::MAX as f64)
            .then_some(s)
    };
    let mut complete_cached: Option<bool> = None;
    let mut is_complete = || {
        *complete_cached.get_or_insert_with(|| {
            raw.record_field("received_creation_complete") == Some(Json::Bool(true))
        })
    };

    let size = if raw.has_property("Size") {
        raw.property_vec3("Size").and_then(check_size)?
    } else if proj.class_property_type("size") == Some(22) && raw.has_property("size") {
        raw.property_vec3("size").and_then(check_size)?
    } else if is_complete() || world.tolerate_unknown_sets || !server_owned {
        world::constructor_default(class_name, "Size")
            .ok()
            .and_then(|(v, _)| parse_size_json(&v))
            .unwrap_or([4., 1., 2.])
    } else {
        return None;
    };

    let (pos, rot, is_identity) = if !raw.has_property("ReplicationPV") {
        if raw.has_property("CFrame") {
            if let Some((pos, opt_rot)) = raw.property_cframe("CFrame") {
                if !pos.iter().all(|x| x.is_finite()) {
                    return None;
                }
                match opt_rot {
                    None => (pos, IDENTITY_ROT, true),
                    Some(r) => {
                        let is_id = validate_part_rot(&r)?;
                        (pos, r, is_id)
                    }
                }
            } else {
                let norm = proj.property("CFrame").ok().flatten()?;
                parse_cframe_json(&norm)?
            }
        } else if is_complete() || world.tolerate_unknown_sets || !server_owned {
            world::constructor_default(class_name, "CFrame")
                .ok()
                .and_then(|(v, _)| parse_cframe_json(&v))
                .unwrap_or(([0.; 3], IDENTITY_ROT, true))
        } else {
            return None;
        }
    } else if let Some((pos, rot)) = proj.projected_cframe() {
        let is_id = validate_part_rot(&rot)?;
        (pos, rot, is_id)
    } else if let Some(norm) = proj.property("CFrame").ok().flatten() {
        parse_cframe_json(&norm)?
    } else if is_complete() || world.tolerate_unknown_sets || !server_owned {
        ([0.; 3], IDENTITY_ROT, true)
    } else {
        return None;
    };

    Some((size, pos, rot, is_identity))
}

fn read_node_part_pose(
    world: &world::World,
    node: &world::Node,
    class_name: &str,
) -> Option<([f64; 3], [f64; 3], [f64; 9], bool)> {
    let joint_field = |key: &str| -> Option<&Json> {
        node.data
            .as_deref()?
            .properties
            .get("__RoveJointReceivedPose")?
            .get("fields")?
            .get(key)
    };
    let local_size = node
        .local_overrides
        .get("Size")
        .or_else(|| joint_field("Size"));
    let local_cf = node
        .local_overrides
        .get("CFrame")
        .or_else(|| joint_field("CFrame"));

    if let Some(proj) = &node.projected {
        if local_size.is_none() && local_cf.is_none() {
            return read_projected_part_pose(world, proj, class_name, node.server_owned);
        }
        let size = match local_size {
            Some(v) => parse_size_json(v)?,
            None => read_projected_part_pose(world, proj, class_name, node.server_owned)?.0,
        };
        let (pos, rot, is_id) = match local_cf {
            Some(v) => parse_cframe_json(v)?,
            None => {
                let (_, p, r, id) =
                    read_projected_part_pose(world, proj, class_name, node.server_owned)?;
                (p, r, id)
            }
        };
        return Some((size, pos, rot, is_id));
    }

    let size = if let Some(v) = local_size.or_else(|| node.properties.get("Size")) {
        parse_size_json(v)?
    } else if !node.server_owned || node.received_creation_complete || world.tolerate_unknown_sets {
        [4., 1., 2.]
    } else {
        return None;
    };
    let (pos, rot, is_id) = if let Some(v) = local_cf.or_else(|| node.properties.get("CFrame")) {
        parse_cframe_json(v)?
    } else if !node.server_owned || node.received_creation_complete || world.tolerate_unknown_sets {
        ([0.; 3], IDENTITY_ROT, true)
    } else {
        return None;
    };
    Some((size, pos, rot, is_id))
}

fn read_part_pose_fast(
    world: &world::World,
    id: &str,
    class_name: &str,
) -> Option<([f64; 3], [f64; 3], [f64; 9], bool)> {
    if !world.nodes.is_materialized(id) {
        let proj = world.nodes.projected(id)?;
        let server_owned = world.nodes.server_owned(id).unwrap_or(true);
        read_projected_part_pose(world, proj, class_name, server_owned)
    } else if world.nodes.projected(id).is_none() {
        let node = world.nodes.peek(id)?;
        read_node_part_pose(world, node, class_name)
    } else {
        world
            .nodes
            .with_node(id, |node| read_node_part_pose(world, node, class_name))
            .flatten()
    }
}

fn read_part_shape_fast(world: &world::World, id: &str, kind: CamPartKind) -> i64 {
    match kind {
        CamPartKind::Primitive(s) => s,
        CamPartKind::Mesh | CamPartKind::NotCandidate => 1,
        CamPartKind::Part => {
            if !world.nodes.is_materialized(id) {
                let Some(proj) = world.nodes.projected(id) else {
                    return 1;
                };
                let raw = proj.raw();
                if !raw.has_property("Shape") {
                    return 1;
                }
                if let Some(n) = raw.property_i64("Shape") {
                    return if (0..=4).contains(&n) { n } else { 1 };
                }
                return raw
                    .property("Shape")
                    .and_then(|v| {
                        v.get("$enum")
                            .and_then(|e| e.get("value"))
                            .or(Some(&v))
                            .and_then(Json::as_i64)
                    })
                    .filter(|n| (0..=4).contains(n))
                    .unwrap_or(1);
            }
            if world.nodes.projected(id).is_none() {
                let Some(node) = world.nodes.peek(id) else {
                    return 1;
                };
                let Some(v) = node
                    .local_overrides
                    .get("Shape")
                    .or_else(|| node.properties.get("Shape"))
                else {
                    return 1;
                };
                return v
                    .get("$enum")
                    .and_then(|e| e.get("value"))
                    .or(Some(v))
                    .and_then(Json::as_i64)
                    .filter(|n| (0..=4).contains(n))
                    .unwrap_or(1);
            }
            world::get_property_from_world(world, id, "Shape")
                .ok()
                .and_then(|v| {
                    v.get("$enum")
                        .and_then(|e| e.get("value"))
                        .or(Some(&v))
                        .and_then(Json::as_i64)
                })
                .filter(|n| (0..=4).contains(n))
                .unwrap_or(1)
        }
    }
}

fn read_can_collide_fast(world: &world::World, id: &str) -> bool {
    if !world.nodes.is_materialized(id) {
        let Some(proj) = world.nodes.projected(id) else {
            return true;
        };
        let raw = proj.raw();
        if let Some(b) = raw.property_bool("CanCollide") {
            return b;
        }
        return true;
    }
    if world.nodes.projected(id).is_none() {
        let Some(node) = world.nodes.peek(id) else {
            return true;
        };
        return node
            .local_overrides
            .get("CanCollide")
            .or_else(|| node.properties.get("CanCollide"))
            .and_then(Json::as_bool)
            .unwrap_or(true);
    }
    world::get_property_from_world(world, id, "CanCollide")
        .ok()
        .and_then(|v| v.as_bool())
        .unwrap_or(true)
}

fn read_transparency_fast(world: &world::World, id: &str) -> f64 {
    if !world.nodes.is_materialized(id) {
        let Some(proj) = world.nodes.projected(id) else {
            return 0.0;
        };
        let raw = proj.raw();
        if let Some(t) = raw.property_f64("Transparency") {
            if t.is_finite() {
                return t;
            }
        }
        return 0.0;
    }
    if world.nodes.projected(id).is_none() {
        let Some(node) = world.nodes.peek(id) else {
            return 0.0;
        };
        return node
            .local_overrides
            .get("Transparency")
            .or_else(|| node.properties.get("Transparency"))
            .and_then(Json::as_f64)
            .filter(|t| t.is_finite())
            .unwrap_or(0.0);
    }
    world::get_property_from_world(world, id, "Transparency")
        .ok()
        .and_then(|v| v.as_f64())
        .filter(|t| t.is_finite())
        .unwrap_or(0.0)
}

#[inline]
fn mul_transpose(r: [f64; 9], v: [f64; 3]) -> [f64; 3] {
    [
        r[0] * v[0] + r[3] * v[1] + r[6] * v[2],
        r[1] * v[0] + r[4] * v[1] + r[7] * v[2],
        r[2] * v[0] + r[5] * v[1] + r[8] * v[2],
    ]
}

#[inline]
fn ray_overlaps_aabb(
    origin: [f64; 3],
    unit_dir: [f64; 3],
    inv_dir: [f64; 3],
    pos: [f64; 3],
    ext: [f64; 3],
    limit: f64,
) -> bool {
    const PAD: f64 = 1e-7;
    let mut t_min = 0.0_f64;
    let mut t_max = limit + PAD;
    for i in 0..3 {
        let lo = pos[i] - ext[i] - PAD;
        let hi = pos[i] + ext[i] + PAD;
        if unit_dir[i] == 0.0 {
            if origin[i] < lo || origin[i] > hi {
                return false;
            }
        } else {
            let t1 = (lo - origin[i]) * inv_dir[i];
            let t2 = (hi - origin[i]) * inv_dir[i];
            t_min = t_min.max(t1.min(t2));
            t_max = t_max.min(t1.max(t2));
            if t_min > t_max {
                return false;
            }
        }
    }
    true
}

fn ray_primitive_dist(
    o: [f64; 3],
    d: [f64; 3],
    half: [f64; 3],
    shape: i64,
    limit: f64,
) -> Option<f64> {
    if shape == 1 {
        let mut near = f64::NEG_INFINITY;
        let mut far = f64::INFINITY;
        for i in 0..3 {
            if d[i] == 0. {
                if o[i] < -half[i] || o[i] > half[i] {
                    return None;
                }
                continue;
            }
            let mut a = (-half[i] - o[i]) / d[i];
            let mut b = (half[i] - o[i]) / d[i];
            if a > b {
                std::mem::swap(&mut a, &mut b);
            }
            near = near.max(a);
            far = far.min(b);
            if near > far {
                return None;
            }
        }
        let t = if near >= 0. { near } else { far };
        return (t.is_finite() && t >= 0. && t <= limit).then_some(t);
    }
    if shape == 0 || shape == 2 {
        let first = if shape == 2 { 1 } else { 0 };
        let mut a = 0.;
        let mut b = 0.;
        let mut c = -1.;
        for i in first..3 {
            let p = o[i] / half[i];
            let v = d[i] / half[i];
            a += v * v;
            b += 2. * p * v;
            c += p * p;
        }
        let mut best: Option<f64> = None;
        let mut add = |t: f64| {
            if t.is_finite() && t >= 0. && t <= limit && best.is_none_or(|old| t < old) {
                best = Some(t);
            }
        };
        let disc = b * b - 4. * a * c;
        if a > 0. && disc >= 0. {
            let root = disc.sqrt();
            for t in [(-b - root) / (2. * a), (-b + root) / (2. * a)] {
                if shape != 2 || (o[0] + t * d[0]).abs() <= half[0] {
                    add(t);
                }
            }
        }
        if shape == 2 && d[0] != 0. {
            for sign in [-1., 1.] {
                let t = (sign * half[0] - o[0]) / d[0];
                let y = (o[1] + t * d[1]) / half[1];
                let z = (o[2] + t * d[2]) / half[2];
                if y * y + z * z <= 1. {
                    add(t);
                }
            }
        }
        return best;
    }
    let mut planes = [([0.; 3], 0.); 8];
    planes[0] = ([1., 0., 0.], half[0]);
    planes[1] = ([-1., 0., 0.], half[0]);
    planes[2] = ([0., 1., 0.], half[1]);
    planes[3] = ([0., -1., 0.], half[1]);
    planes[4] = ([0., 0., 1.], half[2]);
    planes[5] = ([0., 0., -1.], half[2]);
    let plane_len = if shape == 3 {
        planes[6] = ([0., 1. / half[1], -1. / half[2]], 0.);
        7
    } else if shape == 4 {
        planes[6] = ([-1. / half[0], 1. / half[1], 0.], 0.);
        planes[7] = ([0., 1. / half[1], 1. / half[2]], 0.);
        8
    } else {
        return None;
    };
    let dot = |a: [f64; 3], b: [f64; 3]| a[0] * b[0] + a[1] * b[1] + a[2] * b[2];
    let (mut near, mut far) = (f64::NEG_INFINITY, f64::INFINITY);
    for &(n, e) in &planes[..plane_len] {
        let den = dot(n, d);
        let gap = e - dot(n, o);
        if den == 0. {
            if gap < 0. {
                return None;
            }
            continue;
        }
        let t = gap / den;
        if den < 0. {
            near = near.max(t);
        } else {
            far = far.min(t);
        }
        if near > far {
            return None;
        }
    }
    let t = if near >= 0. { near } else { far };
    (t.is_finite() && t >= 0. && t <= limit).then_some(t)
}

fn parse_ignore_list(
    ctx: &WorldRef,
    value: Option<&Value>,
    method: &str,
) -> mlua::Result<Vec<String>> {
    let Some(value) = value.filter(|v| !matches!(v, Value::Nil)) else {
        return Ok(Vec::new());
    };
    let Value::Table(list) = value else {
        return Err(error(format!("{method} ignoreList must be a table of Instances")));
    };
    let mut out = Vec::new();
    for i in 1..=(MAX_IGNORE_INSTANCES + 1) {
        let item: Value = list.raw_get(i)?;
        if matches!(item, Value::Nil) {
            break;
        }
        if i > MAX_IGNORE_INSTANCES {
            return Err(error(format!("{method} ignoreList limit exceeded")));
        }
        if !world::instance_belongs_to(&item, ctx) {
            return Err(error(format!(
                "{method} ignoreList Instance belongs to another world or is not an Instance"
            )));
        }
        let id = world::instance_id(&item)
            .ok_or_else(|| error(format!("{method} ignoreList requires Instances")))?;
        out.push(id);
    }
    Ok(out)
}

struct RaySegment {
    unit_dir: [f64; 3],
    inv_dir: [f64; 3],
    dist: f64,
    aabb: CamAabb,
}

fn get_parts_obscuring_target(
    lua: &Lua,
    ctx: &WorldRef,
    id: &str,
    args: MultiValue,
) -> mlua::Result<MultiValue> {
    camera(ctx, id)?;
    if args.is_empty() || args.len() > 2 {
        return Err(error(
            "GetPartsObscuringTarget expects castPoints and optional ignoreList",
        ));
    }
    let Some(Value::Table(points_table)) = args.get(0) else {
        return Err(error(
            "GetPartsObscuringTarget castPoints must be a table of Vector3",
        ));
    };
    let mut targets = Vec::new();
    for i in 1..=(MAX_CAST_POINTS + 1) {
        let item: Value = points_table.raw_get(i)?;
        if matches!(item, Value::Nil) {
            break;
        }
        if i > MAX_CAST_POINTS {
            return Err(error("GetPartsObscuringTarget castPoints limit exceeded"));
        }
        let Value::Vector(v) = item else {
            return Err(error("GetPartsObscuringTarget castPoints requires Vector3 values"));
        };
        let p = [v.x() as f64, v.y() as f64, v.z() as f64];
        if p.iter().any(|n| !n.is_finite()) {
            return Err(error(
                "GetPartsObscuringTarget castPoints requires finite Vector3 values",
            ));
        }
        targets.push(p);
    }
    let ignore_ids = parse_ignore_list(ctx, args.get(1), "GetPartsObscuringTarget")?;
    let cam_cf = frame(lua, ctx, id)?;
    let cam_pos = cam_cf.position;

    if targets.is_empty() {
        return Ok(MultiValue::from_vec(vec![Value::Table(
            lua.create_table()?,
        )]));
    }

    let mut union_aabb = CamAabb::from_point(cam_pos);
    let mut segments = Vec::with_capacity(targets.len());
    for target in targets {
        let delta = [
            target[0] - cam_pos[0],
            target[1] - cam_pos[1],
            target[2] - cam_pos[2],
        ];
        let dist = delta[0].hypot(delta[1]).hypot(delta[2]);
        if !dist.is_finite() || dist <= 1e-9 {
            continue;
        }
        union_aabb.extend(target);
        let unit_dir = [delta[0] / dist, delta[1] / dist, delta[2] / dist];
        let inv_dir = [
            if unit_dir[0] != 0. { 1. / unit_dir[0] } else { 0. },
            if unit_dir[1] != 0. { 1. / unit_dir[1] } else { 0. },
            if unit_dir[2] != 0. { 1. / unit_dir[2] } else { 0. },
        ];
        segments.push(RaySegment {
            unit_dir,
            inv_dir,
            dist,
            aabb: CamAabb::from_segment(cam_pos, target),
        });
    }

    if segments.is_empty() {
        return Ok(MultiValue::from_vec(vec![Value::Table(
            lua.create_table()?,
        )]));
    }

    let hit_ids: Vec<String> = {
        let w = ctx.borrow();
        let Some(root) = resolve_camera_root(&w, id) else {
            return Ok(MultiValue::from_vec(vec![Value::Table(
                lua.create_table()?,
            )]));
        };
        let ignore = IgnoreSet::new(&ignore_ids);
        if ignore.contains(&root) {
            return Ok(MultiValue::from_vec(vec![Value::Table(
                lua.create_table()?,
            )]));
        }
        let mut membership = HashMap::new();
        membership.insert(root.clone(), true);
        let mut hits = Vec::new();

        for part_id in w.nodes.ids() {
            if part_id == root || !w.nodes.is_live(part_id) {
                continue;
            }
            let Some(class_name) = w.nodes.class_name(part_id) else {
                continue;
            };
            let kind = cam_part_kind(class_name);
            if kind == CamPartKind::NotCandidate {
                continue;
            }
            let Some((size, pos, rot, is_id)) = read_part_pose_fast(&w, part_id, class_name) else {
                continue;
            };
            let half = [size[0] * 0.5, size[1] * 0.5, size[2] * 0.5];
            let ext = obb_extents(&rot, half, is_id);
            if !union_aabb.overlaps_center_extents(pos, ext) {
                continue;
            }
            let any_broadphase = segments.iter().any(|seg| {
                seg.aabb.overlaps_center_extents(pos, ext)
                    && ray_overlaps_aabb(cam_pos, seg.unit_dir, seg.inv_dir, pos, ext, seg.dist)
            });
            if !any_broadphase {
                continue;
            }
            if !in_root_fast(&w, part_id, &root, &mut membership) {
                continue;
            }
            if is_ignored_fast(&w, part_id, &ignore) {
                continue;
            }
            let shape = read_part_shape_fast(&w, part_id, kind);
            let delta = [
                cam_pos[0] - pos[0],
                cam_pos[1] - pos[1],
                cam_pos[2] - pos[2],
            ];
            let local_o = if is_id { delta } else { mul_transpose(rot, delta) };
            for seg in &segments {
                if !seg.aabb.overlaps_center_extents(pos, ext)
                    || !ray_overlaps_aabb(cam_pos, seg.unit_dir, seg.inv_dir, pos, ext, seg.dist)
                {
                    continue;
                }
                let local_d = if is_id {
                    seg.unit_dir
                } else {
                    mul_transpose(rot, seg.unit_dir)
                };
                if ray_primitive_dist(local_o, local_d, half, shape, seg.dist).is_some() {
                    hits.push(part_id.to_owned());
                    break;
                }
            }
        }
        hits
    };

    let out = lua.create_table_with_capacity(hit_ids.len(), 0)?;
    for (idx, part_id) in hit_ids.iter().enumerate() {
        out.raw_set(idx + 1, world::instance(lua, ctx, part_id)?)?;
    }
    Ok(MultiValue::from_vec(vec![Value::Table(out)]))
}

fn get_largest_cutoff_distance(
    lua: &Lua,
    ctx: &WorldRef,
    id: &str,
    args: MultiValue,
) -> mlua::Result<MultiValue> {
    camera(ctx, id)?;
    if args.len() > 1 {
        return Err(error(
            "GetLargestCutoffDistance expects at most one ignoreList argument",
        ));
    }
    let ignore_ids = parse_ignore_list(ctx, args.get(0), "GetLargestCutoffDistance")?;
    let cam_cf = frame(lua, ctx, id)?;
    let focus_cf = focus_frame(lua, ctx, id)?;
    let origin = focus_cf.position;
    let target = cam_cf.position;
    let delta = [
        target[0] - origin[0],
        target[1] - origin[1],
        target[2] - origin[2],
    ];
    let full_dist = delta[0].hypot(delta[1]).hypot(delta[2]);
    if !full_dist.is_finite() || full_dist <= 1e-9 {
        return Ok(MultiValue::from_vec(vec![Value::Number(0.0)]));
    }
    let unit_dir = [
        delta[0] / full_dist,
        delta[1] / full_dist,
        delta[2] / full_dist,
    ];
    let inv_dir = [
        if unit_dir[0] != 0. { 1. / unit_dir[0] } else { 0. },
        if unit_dir[1] != 0. { 1. / unit_dir[1] } else { 0. },
        if unit_dir[2] != 0. { 1. / unit_dir[2] } else { 0. },
    ];

    let best_hit = {
        let w = ctx.borrow();
        let Some(root) = resolve_camera_root(&w, id) else {
            return Ok(MultiValue::from_vec(vec![Value::Number(0.0)]));
        };
        let ignore = IgnoreSet::new(&ignore_ids);
        if ignore.contains(&root) {
            return Ok(MultiValue::from_vec(vec![Value::Number(0.0)]));
        }
        let mut membership = HashMap::new();
        membership.insert(root.clone(), true);
        let mut cur_limit = full_dist;
        let mut ray_aabb = CamAabb::from_segment(origin, target);
        let mut hit_dist: Option<f64> = None;

        for part_id in w.nodes.ids() {
            if part_id == root || !w.nodes.is_live(part_id) {
                continue;
            }
            let Some(class_name) = w.nodes.class_name(part_id) else {
                continue;
            };
            let kind = cam_part_kind(class_name);
            if kind == CamPartKind::NotCandidate {
                continue;
            }
            let Some((size, pos, rot, is_id)) = read_part_pose_fast(&w, part_id, class_name) else {
                continue;
            };
            let half = [size[0] * 0.5, size[1] * 0.5, size[2] * 0.5];
            let ext = obb_extents(&rot, half, is_id);
            if !ray_aabb.overlaps_center_extents(pos, ext)
                || !ray_overlaps_aabb(origin, unit_dir, inv_dir, pos, ext, cur_limit)
            {
                continue;
            }
            if !read_can_collide_fast(&w, part_id) || read_transparency_fast(&w, part_id) >= 0.95 {
                continue;
            }
            if !in_root_fast(&w, part_id, &root, &mut membership) {
                continue;
            }
            if is_ignored_fast(&w, part_id, &ignore) {
                continue;
            }
            let shape = read_part_shape_fast(&w, part_id, kind);
            let rel = [
                origin[0] - pos[0],
                origin[1] - pos[1],
                origin[2] - pos[2],
            ];
            let local_o = if is_id { rel } else { mul_transpose(rot, rel) };
            let local_d = if is_id {
                unit_dir
            } else {
                mul_transpose(rot, unit_dir)
            };
            if let Some(t) = ray_primitive_dist(local_o, local_d, half, shape, cur_limit) {
                if hit_dist.is_none_or(|prev| t < prev) {
                    cur_limit = t;
                    let end = [
                        origin[0] + unit_dir[0] * cur_limit,
                        origin[1] + unit_dir[1] * cur_limit,
                        origin[2] + unit_dir[2] * cur_limit,
                    ];
                    ray_aabb = CamAabb::from_segment(origin, end);
                    hit_dist = Some(t);
                }
            }
        }
        hit_dist
    };

    let cutoff = best_hit.map_or(0.0, |hit| (full_dist - hit).max(0.0));
    Ok(MultiValue::from_vec(vec![Value::Number(cutoff)]))
}

pub fn install(lua: &Lua, ctx: &WorldRef) -> mlua::Result<()> {
    for key in ["CFrame", "CoordinateFrame"] {
        world::register_setter(ctx, key, |lua, ctx, id, value| {
            if !world::is_a(ctx, id, "Camera") {
                return Ok(false);
            }
            camera(ctx, id)?;
            let Value::UserData(data) = &value else {
                return Err(error("camera transform requires a CFrame"));
            };
            let cf = data.borrow::<CFrameValue>()?.clone();
            set_camera_cframe(lua, ctx, id, cf)?;
            Ok(true)
        });
    }
    world::register_getter(ctx, "CoordinateFrame", |lua, ctx, id| {
        if !world::is_a(ctx, id, "Camera") {
            return Ok(None);
        }
        camera(ctx, id)?;
        values::from_json(lua, &world::get_property(ctx, id, "CFrame")?).map(Some)
    });
    for key in ["Focus", "focus"] {
        world::register_getter(ctx, key, |lua, ctx, id| {
            if !world::is_a(ctx, id, "Camera") {
                return Ok(None);
            }
            camera(ctx, id)?;
            let cf = focus_frame(lua, ctx, id)?;
            Ok(Some(Value::UserData(lua.create_userdata(cf)?)))
        });
        world::register_setter(ctx, key, |lua, ctx, id, value| {
            if !world::is_a(ctx, id, "Camera") {
                return Ok(false);
            }
            camera(ctx, id)?;
            let Value::UserData(data) = &value else {
                return Err(error("Camera.Focus requires a CFrame"));
            };
            validate_frame(&*data.borrow::<CFrameValue>()?)?;
            let encoded = values::to_json(lua, &value)?;
            world::set_property(lua, ctx, id, "Focus", encoded)?;
            Ok(true)
        });
    }
    world::register_getter(ctx, "CameraType", |lua, ctx, id| {
        if !world::is_a(ctx, id, "Camera") {
            return Ok(None);
        }
        camera(ctx, id)?;
        let code = world::get_property(ctx, id, "CameraType")
            .ok()
            .and_then(|v| parse_camera_type(&v).ok())
            .unwrap_or(5);
        values::from_json(lua, &camera_type_json(code)).map(Some)
    });
    world::register_setter(ctx, "CameraType", |lua, ctx, id, value| {
        if !world::is_a(ctx, id, "Camera") {
            return Ok(false);
        }
        camera(ctx, id)?;
        let encoded = values::to_json(lua, &value)?;
        let code = parse_camera_type(&encoded)?;
        world::set_property(lua, ctx, id, "CameraType", camera_type_json(code))?;
        Ok(true)
    });
    world::register_getter(ctx, "HeadScale", |_, ctx, id| {
        if !world::is_a(ctx, id, "Camera") {
            return Ok(None);
        }
        camera(ctx, id)?;
        Ok(Some(Value::Number(head_scale_val(ctx, id))))
    });
    world::register_setter(ctx, "HeadScale", |lua, ctx, id, value| {
        if !world::is_a(ctx, id, "Camera") {
            return Ok(false);
        }
        camera(ctx, id)?;
        let n = finite_number_arg(Some(&value), "Camera.HeadScale")?;
        if n <= 0. {
            return Err(error("Camera.HeadScale must be positive"));
        }
        world::set_property(lua, ctx, id, "HeadScale", json!(n))?;
        Ok(true)
    });
    for key in ["HeadLocked", "VRTiltAndRollEnabled"] {
        world::register_keyed_getter(ctx, key, |_, ctx, id, key| {
            if !world::is_a(ctx, id, "Camera") {
                return Ok(None);
            }
            camera(ctx, id)?;
            let default = key == "HeadLocked";
            Ok(Some(Value::Boolean(bool_prop_or(ctx, id, key, default))))
        });
        world::register_keyed_setter(ctx, key, |lua, ctx, id, key, value| {
            if !world::is_a(ctx, id, "Camera") {
                return Ok(false);
            }
            camera(ctx, id)?;
            let Value::Boolean(b) = value else {
                return Err(error(format!("Camera.{key} expects a boolean")));
            };
            world::set_property(lua, ctx, id, key, json!(b))?;
            Ok(true)
        });
    }
    world::register_method(ctx, "Camera", "WorldToViewportPoint", |l, c, i, a| {
        project(l, c, i, a, false)
    });
    world::register_method(ctx, "Camera", "WorldToScreenPoint", |l, c, i, a| {
        project(l, c, i, a, true)
    });
    world::register_method(ctx, "Camera", "ViewportPointToRay", |l, c, i, a| {
        point_to_ray(l, c, i, a, false)
    });
    world::register_method(ctx, "Camera", "ScreenPointToRay", |l, c, i, a| {
        point_to_ray(l, c, i, a, true)
    });
    world::register_method(
        ctx,
        "Camera",
        "GetPartsObscuringTarget",
        get_parts_obscuring_target,
    );
    world::register_method(
        ctx,
        "Camera",
        "GetLargestCutoffDistance",
        get_largest_cutoff_distance,
    );
    world::register_method(ctx, "Camera", "GetRenderCFrame", get_render_cframe);
    world::register_method(ctx, "Camera", "PanUnits", pan_units);
    world::register_method(ctx, "Camera", "TiltUnits", tilt_units);
    world::register_method(ctx, "Camera", "Zoom", zoom);
    world::register_method(ctx, "Camera", "Interpolate", interpolate);
    world::register_getter(ctx, "CameraSubject", camera_subject);
    world::register_getter(ctx, "ViewportSize", |lua, ctx, id| {
        if !world::is_a(ctx, id, "Camera") {
            return Ok(None);
        }
        camera(ctx, id)?;
        values::from_json(lua, &json!({"$vector2":surface(ctx,id).viewport()})).map(Some)
    });
    world::register_setter(ctx, "ViewportSize", |_, ctx, id, _| {
        if world::is_a(ctx, id, "Camera") {
            return Err(error("Camera.ViewportSize is read-only"));
        }
        Ok(false)
    });
    for key in [
        "FieldOfView",
        "DiagonalFieldOfView",
        "MaxAxisFieldOfView",
        "FieldOfViewMode",
    ] {
        world::register_keyed_setter(ctx, key, move |l, c, i, k, v| set_lens(l, c, i, k, v));
    }
    for key in [
        "DiagonalFieldOfView",
        "MaxAxisFieldOfView",
        "FieldOfViewMode",
    ] {
        world::register_keyed_getter(ctx, key, |lua, ctx, id, key| {
            if !world::is_a(ctx, id, "Camera") {
                return Ok(None);
            }
            camera(ctx, id)?;
            let value = if key == "FieldOfViewMode" {
                mode_json(mode(ctx, id)?)
            } else {
                fov_fields(vertical(ctx, id)?, surface(ctx, id))[key].clone()
            };
            values::from_json(lua, &value).map(Some)
        });
    }
    world::register_setter(ctx, "CurrentCamera", |lua, ctx, id, value| {
        if !world::is_a(ctx, id, "Workspace") {
            return Ok(false);
        }
        let encoded = values::to_json(lua, &value)?;
        if !encoded.is_null() {
            let camera_id = encoded
                .get("$ref")
                .and_then(Json::as_str)
                .ok_or_else(|| error("CurrentCamera expects a Camera or nil"))?;
            camera(ctx, camera_id)?;
        }
        world::set_property(lua, ctx, id, "CurrentCamera", encoded)?;
        Ok(true)
    });
    refresh(lua, ctx)
}

#[cfg(test)]
#[path = "camera_tests.rs"]
mod tests;
