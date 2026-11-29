//! Local movement and model transforms for the Rust-owned Instance world.
//!
//! These calls only create local edits/intents. They never send packets or
//! claim server-authoritative movement.

use super::{
    cframe::CFrameValue,
    values,
    world::{self, WorldRef},
};
use mlua::{
    Lua, MultiValue, Value,
};
use serde_json::{json, Value as Json};
use std::{cell::Cell, rc::Rc};

#[path = "character_velocity.rs"]
mod character_velocity;
#[path = "character_transform.rs"]
mod character_transform;
#[path = "owned_part_transform.rs"]
mod owned_part_transform;
pub(crate) use owned_part_transform::discard_invalid as discard_invalid_owned_part_intents;
#[path = "humanoid_walk_speed.rs"]
mod humanoid_walk_speed;
#[path = "humanoid_walk_target.rs"]
mod humanoid_walk_target;
#[path = "humanoid_move_observation.rs"]
mod humanoid_move_observation;
#[path = "move_to_target.rs"]
mod move_to_target;
pub(crate) use move_to_target::flush as flush_move_to_target;
#[path = "model_pivots.rs"]
mod pivots;
#[path = "part_transform_aliases.rs"]
mod part_aliases;
pub(crate) use part_aliases::{alias as part_transform_alias, clear_overrides as clear_received_part_overrides, from_frame as part_alias_from_frame};
pub(crate) use pivots::bulk_move::replay as replay_bulk_move;
pub(crate) use pivots::joint_poses::{
    animate as apply_animation_poses,
    flush as flush_joint_poses, replay as replay_joint_pose,
    preserve_received as preserve_joint_pose, received as received_joint_poses,
    received_property as received_joint_property, received_revision as received_joint_revision,
    remember_received_motor,
    before_received as before_received_joint_poses,
};
pub(crate) use pivots::attachments::{
    attachment_frame, attachment_origin, clear_received_attachment_overrides,
    clear_received_attachment_alias,
    preserve_attachment_pose, replay_attachment_pose,
    transform_property as attachment_transform_property, watch_signal as watch_attachment_signal,
};
pub(crate) fn joint_pose_changed(lua: &Lua, ctx: &WorldRef, id: &str, key: &str) -> mlua::Result<()> {
    pivots::joint_poses::changed(lua, ctx, id, key)?;
    if key == "Parent" {
        character_velocity::sync_movers(lua, ctx, false)?;
        sync_tool_equip_parent(lua, ctx, id)?;
    }
    Ok(())
}
pub(crate) fn refresh_attachments(lua: &Lua) -> mlua::Result<()> {
    pivots::attachments::refresh(lua)?;
    let ctx_opt = lua
        .app_data_ref::<std::rc::Weak<std::cell::RefCell<world::World>>>()
        .and_then(|weak| weak.upgrade());
    if let Some(ctx) = ctx_opt {
        character_velocity::sync_movers(lua, &ctx, false)?;
    }
    Ok(())
}
pub(crate) fn set_linear_velocity_vec(
    lua: &Lua,
    ctx: &WorldRef,
    id: &str,
    velocity: [f64; 3],
) -> mlua::Result<()> {
    character_velocity::set_vec(lua, ctx, id, velocity)
}
pub(crate) use pivots::scaling::{
    clone_scale_state, export_scale_baseline, import_scale_baseline, preserve_scale, replay_scale,
    ScaleState,
};

fn err(message: impl Into<String>) -> mlua::Error {
    mlua::Error::RuntimeError(message.into())
}
fn vector(value: &Value, label: &str) -> mlua::Result<[f64; 3]> {
    match value {
        Value::Vector(v) => {
            let out: [f64; 3] = [v.x() as f64, v.y() as f64, v.z() as f64];
            if out.iter().all(|x| x.is_finite() && x.abs() <= 1.0e6) {
                Ok(out)
            } else {
                Err(err(format!(
                    "{label} components must be finite and bounded"
                )))
            }
        }
        _ => Err(err(format!("{label} expects a Vector3"))),
    }
}
#[allow(dead_code)]
pub(super) fn json_identity_rotation() -> Json {
    Json::Array(
        [1.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 1.0]
            .into_iter()
            .map(Json::from)
            .collect(),
    )
}
/// Decode all 24 orthogonal wire `rotation_id` selectors (`1..=36`, where `2` is identity),
/// matching `client-core/src/replication.rs` (`attribute_cframe_matrix`) and `rpc.rs`.
pub(super) fn wire_selector_matrix(selector: u64) -> Option<[f64; 9]> {
    if !(1..=36).contains(&selector) {
        return None;
    }
    let code = (selector - 1) as usize;
    const AXES: [[f64; 3]; 6] = [
        [1.0, 0.0, 0.0],
        [0.0, 1.0, 0.0],
        [0.0, 0.0, 1.0],
        [-1.0, 0.0, 0.0],
        [0.0, -1.0, 0.0],
        [0.0, 0.0, -1.0],
    ];
    let first = AXES[code / 6];
    let second = AXES[code % 6];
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
        first[0], second[0], cross[0],
        first[1], second[1], cross[1],
        first[2], second[2], cross[2],
    ])
}

fn unpack_wire_quaternion(hex: &str) -> Option<[f64; 9]> {
    if hex.len() != 12 {
        return None;
    }
    let mut bytes = [0u8; 6];
    for (i, slot) in bytes.iter_mut().enumerate() {
        *slot = u8::from_str_radix(&hex[i * 2..i * 2 + 2], 16).ok()?;
    }
    let first = u16::from_le_bytes([bytes[0], bytes[1]]) as u32;
    let second = u32::from_le_bytes([bytes[2], bytes[3], bytes[4], bytes[5]]);
    let omitted = (second >> 30) as usize;
    let packed = [first & 0x7fff, (second >> 15) & 0x7fff, second & 0x7fff];
    let indices = [[1usize, 2, 3], [0, 2, 3], [0, 1, 3], [0, 1, 2]][omitted];
    let mut q = [0.0_f64; 4];
    for (idx, raw) in indices.into_iter().zip(packed) {
        let signed = if raw & 0x4000 != 0 {
            (raw as i32) - 0x8000
        } else {
            raw as i32
        };
        q[idx] = (signed as f64 / 16383.0) * std::f64::consts::FRAC_1_SQRT_2;
    }
    let rem = (1.0 - (q[0] * q[0] + q[1] * q[1] + q[2] * q[2] + q[3] * q[3])).max(0.0);
    q[omitted] = rem.sqrt();
    let norm = (q[0] * q[0] + q[1] * q[1] + q[2] * q[2] + q[3] * q[3]).sqrt();
    if !norm.is_finite() || norm <= 0.0 {
        return None;
    }
    for c in &mut q {
        *c /= norm;
    }
    let [x, y, z, w] = q;
    Some([
        1.0 - 2.0 * (y * y + z * z),
        2.0 * (x * y - z * w),
        2.0 * (x * z + y * w),
        2.0 * (x * y + z * w),
        1.0 - 2.0 * (x * x + z * z),
        2.0 * (y * z - x * w),
        2.0 * (x * z - y * w),
        2.0 * (y * z + x * w),
        1.0 - 2.0 * (x * x + y * y),
    ])
}

/// Validate a right-handed rotation matrix (tolerating up to `2e-3` `f32` drift from
/// `CFrame.lookAt` / `CFrame.Angles` chains) and Gram-Schmidt re-orthonormalize to `f64`
/// precision whenever drift exceeds `1e-12`.
pub(super) fn orthonormalize_rotation(r: [f64; 9]) -> Option<[f64; 9]> {
    if r.iter().any(|v| !v.is_finite()) {
        return None;
    }
    let mut max_err = 0.0_f64;
    for i in 0..3 {
        for j in 0..3 {
            let dot = (0..3).map(|k| r[k * 3 + i] * r[k * 3 + j]).sum::<f64>();
            let err = (dot - if i == j { 1.0 } else { 0.0 }).abs();
            if err > 2e-3 {
                return None;
            }
            max_err = max_err.max(err);
        }
    }
    let det = r[0] * (r[4] * r[8] - r[5] * r[7])
        - r[1] * (r[3] * r[8] - r[5] * r[6])
        + r[2] * (r[3] * r[7] - r[4] * r[6]);
    if !det.is_finite() || det <= 0.5 {
        return None;
    }
    if max_err <= 1e-12 && (det - 1.0).abs() <= 1e-12 {
        return Some(r);
    }
    let mut x = [r[0], r[3], r[6]];
    let nx = (x[0] * x[0] + x[1] * x[1] + x[2] * x[2]).sqrt();
    if !nx.is_finite() || nx <= 0.0 {
        return None;
    }
    for v in &mut x {
        *v /= nx;
    }
    let y0 = [r[1], r[4], r[7]];
    let mut z = [
        x[1] * y0[2] - x[2] * y0[1],
        x[2] * y0[0] - x[0] * y0[2],
        x[0] * y0[1] - x[1] * y0[0],
    ];
    let nz = (z[0] * z[0] + z[1] * z[1] + z[2] * z[2]).sqrt();
    if !nz.is_finite() || nz <= 0.0 {
        return None;
    }
    for v in &mut z {
        *v /= nz;
    }
    let y = [
        z[1] * x[2] - z[2] * x[1],
        z[2] * x[0] - z[0] * x[2],
        z[0] * x[1] - z[1] * x[0],
    ];
    Some([
        x[0], y[0], z[0],
        x[1], y[1], z[1],
        x[2], y[2], z[2],
    ])
}

fn cframe_from_json_inner(value: &Json, lenient_shorthand: bool) -> mlua::Result<CFrameValue> {
    let raw = value
        .get("$cframe")
        .unwrap_or(value);
    if !raw.is_object() {
        return Err(err("CFrame is unavailable in snapshot"));
    }
    let p = raw
        .get("position")
        .and_then(Json::as_array)
        .ok_or_else(|| err("CFrame position is unavailable in snapshot"))?;
    if p.len() != 3 {
        return Err(err("CFrame transform has invalid dimensions"));
    }
    let mut position = [0.; 3];
    for (dst, src) in position.iter_mut().zip(p) {
        *dst = src
            .as_f64()
            .ok_or_else(|| err("CFrame position is invalid"))?;
    }
    if !position.iter().all(|x| x.is_finite()) {
        return Err(err("CFrame components must be finite"));
    }
    let r = match raw.get("rotation").and_then(Json::as_array) {
        Some(r) => r,
        None => {
            let id = raw
                .get("rotation_id")
                .and_then(Json::as_u64)
                .ok_or_else(|| err("CFrame rotation is unavailable in snapshot"))?;
            if id == 2 {
                return Ok(CFrameValue::new(
                    position,
                    [1.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 1.0],
                ));
            }
            let has_wire_marker = raw.get("packed_rotation").is_some();
            if !lenient_shorthand && !has_wire_marker {
                return Err(err("CFrame rotated shorthand is unsupported"));
            }
            if id == 0 {
                let packed = raw
                    .get("packed_rotation")
                    .and_then(Json::as_str)
                    .ok_or_else(|| err("CFrame packed_rotation is unavailable"))?;
                let rotation = unpack_wire_quaternion(packed)
                    .ok_or_else(|| err("CFrame packed_rotation is invalid"))?;
                return Ok(CFrameValue::new(position, rotation));
            }
            let rotation = wire_selector_matrix(id)
                .ok_or_else(|| err("CFrame rotated shorthand is unsupported"))?;
            return Ok(CFrameValue::new(position, rotation));
        }
    };
    if r.len() != 9 {
        return Err(err("CFrame transform has invalid dimensions"));
    }
    let mut rotation = [0.; 9];
    for (dst, src) in rotation.iter_mut().zip(r) {
        *dst = src
            .as_f64()
            .ok_or_else(|| err("CFrame rotation is invalid"))?;
    }
    if !rotation.iter().all(|x| x.is_finite()) {
        return Err(err("CFrame components must be finite"));
    }
    Ok(CFrameValue::new(position, rotation))
}

pub(super) fn cframe_from_json(value: &Json) -> mlua::Result<CFrameValue> {
    if value.get("$cframe").is_none() {
        return Err(err("CFrame is unavailable in snapshot"));
    }
    cframe_from_json_inner(value, false)
}

pub(super) fn cframe_from_json_lenient(value: &Json) -> mlua::Result<CFrameValue> {
    if value.get("$cframe").is_none() {
        return Err(err("CFrame is unavailable in snapshot"));
    }
    cframe_from_json_inner(value, true)
}
fn cframe_arg(value: &Value) -> mlua::Result<CFrameValue> {
    match value {
        Value::UserData(data) => Ok(data.borrow::<CFrameValue>()?.clone()),
        _ => Err(err("expected a CFrame")),
    }
}
fn encode_frame(cf: &CFrameValue) -> Json {
    json!({"$cframe":{"position":cf.position,"rotation":cf.rotation}})
}
fn euler_angles(rotation: [f64; 9], yxz: bool) -> [f64; 3] {
    let (x, y, z) = if yxz {
        let x = (-rotation[5]).clamp(-1., 1.).asin();
        if x.cos().abs() > 1e-7 {
            (
                x,
                rotation[2].atan2(rotation[8]),
                rotation[3].atan2(rotation[4]),
            )
        } else {
            (x, (-rotation[6]).atan2(rotation[0]), 0.)
        }
    } else {
        let y = rotation[2].clamp(-1., 1.).asin();
        if y.cos().abs() > 1e-7 {
            (
                (-rotation[5]).atan2(rotation[8]),
                y,
                (-rotation[1]).atan2(rotation[0]),
            )
        } else {
            (rotation[7].atan2(rotation[4]), y, 0.)
        }
    };
    [x.to_degrees(), y.to_degrees(), z.to_degrees()]
}
fn part_fields(cf: &CFrameValue) -> [(&'static str, Json); 4] {
    [
        ("CFrame", encode_frame(cf)),
        ("Position", json!({"$vector3":cf.position})),
        (
            "Orientation",
            json!({"$vector3":euler_angles(cf.rotation,true)}),
        ),
        (
            "Rotation",
            json!({"$vector3":euler_angles(cf.rotation,false)}),
        ),
    ]
}
fn compose(a: &CFrameValue, b: &CFrameValue) -> CFrameValue {
    let mut p = [0.; 3];
    let mut r = [0.; 9];
    for i in 0..3 {
        p[i] = a.position[i]
            + (0..3)
                .map(|j| a.rotation[i * 3 + j] * b.position[j])
                .sum::<f64>();
    }
    for i in 0..3 {
        for j in 0..3 {
            r[i * 3 + j] = (0..3)
                .map(|k| a.rotation[i * 3 + k] * b.rotation[k * 3 + j])
                .sum();
        }
    }
    CFrameValue::new(p, r)
}
fn inverse(a: &CFrameValue) -> CFrameValue {
    let mut r = [0.; 9];
    for i in 0..3 {
        for j in 0..3 {
            r[i * 3 + j] = a.rotation[j * 3 + i];
        }
    }
    let mut p = [0.; 3];
    for i in 0..3 {
        p[i] = -(0..3).map(|j| r[i * 3 + j] * a.position[j]).sum::<f64>();
    }
    CFrameValue::new(p, r)
}
fn class(ctx: &WorldRef, id: &str) -> mlua::Result<String> {
    ctx.borrow()
        .nodes
        .get(id)
        .map(|n| n.class_name.clone())
        .ok_or_else(|| err("instance is not in this world"))
}
fn is_basepart(ctx: &WorldRef, id: &str) -> bool {
    world::is_a(ctx, id, "BasePart")
}
struct IntentSequence(Cell<u64>, Cell<usize>, Rc<Cell<usize>>);
pub(crate) struct IntentReplayGuard(Rc<Cell<usize>>);
impl Drop for IntentReplayGuard { fn drop(&mut self) { self.0.set(self.0.get()-1); } }
pub(crate) fn suppress_replayed_intents(lua: &Lua) -> Option<IntentReplayGuard> {
    let state=lua.app_data_ref::<IntentSequence>()?;
    state.2.set(state.2.get()+1);
    Some(IntentReplayGuard(state.2.clone()))
}
fn replaying_intents(lua: &Lua) -> bool {
    lua.app_data_ref::<IntentSequence>().is_some_and(|s|s.2.get()>0)
}
pub(crate) fn remaining_intents(lua: &Lua, ctx: &WorldRef) -> usize {
    let limit=lua.app_data_ref::<IntentSequence>().map_or(0,|s|s.1.get());
    limit.saturating_sub(ctx.borrow().effects.get("movement_intents").and_then(Json::as_array).map_or(0,Vec::len))
}
pub(crate) fn limit_actor_intents(lua: &Lua, remaining: usize) {
    if let Some(state)=lua.app_data_ref::<IntentSequence>() {state.1.set(remaining.min(256));}
}
pub(crate) fn forward_actor_intent(lua: &Lua,ctx: &WorldRef,value: Json,cursor: usize) -> mlua::Result<()> {
    queue_intent(lua,ctx,value)?;
    ctx.borrow_mut().effects["movement_intents"].as_array_mut().unwrap().last_mut().unwrap()["mutation_cursor"]=json!(cursor);
    Ok(())
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct HumanoidStateItem {
    name: &'static str,
    value: i32,
}
pub(super) const HUMANOID_STATES: [(&str, i32); 17] = [
    ("FallingDown", 0),
    ("Ragdoll", 1),
    ("GettingUp", 2),
    ("Jumping", 3),
    ("Swimming", 4),
    ("Freefall", 5),
    ("Flying", 6),
    ("Landed", 7),
    ("Running", 8),
    ("RunningNoPhysics", 10),
    ("StrafingNoPhysics", 11),
    ("Climbing", 12),
    ("Seated", 13),
    ("PlatformStanding", 14),
    ("Dead", 15),
    ("Physics", 16),
    ("None", 18),
];
pub(super) fn state_item(lua: &Lua, value: i32) -> mlua::Result<Value> {
    let name = HUMANOID_STATES
        .iter()
        .find(|(_, v)| *v == value)
        .map(|(n, _)| *n)
        .ok_or_else(|| err("invalid HumanoidStateType"))?;
    Ok(Value::UserData(
        super::enums::enum_item(lua,"HumanoidStateType",name)?,
    ))
}
fn state_arg(value: &Value) -> mlua::Result<HumanoidStateItem> {
    let Value::UserData(item) = value else {
        return Err(err("expected HumanoidStateType"));
    };
    if super::enums::enum_item_matches(item, "HumanoidStateType").unwrap_or(false) {
        let value = super::enums::enum_item_value(item)?;
        let name = HUMANOID_STATES
            .iter()
            .find(|(_, v)| *v == value)
            .map(|(n, _)| *n)
            .ok_or_else(|| err("invalid HumanoidStateType"))?;
        return Ok(HumanoidStateItem { name, value });
    }
    Err(err("expected Enum.HumanoidStateType item"))
}

fn property(ctx: &WorldRef, id: &str, name: &str) -> mlua::Result<Json> {
    world::get_property(ctx, id, name)
}
fn store_frame(lua: &Lua, ctx: &WorldRef, id: &str, cf: CFrameValue) -> mlua::Result<()> {
    let fields = part_fields(&cf)
        .into_iter()
        .map(|(key, value)| (key.into(), value))
        .collect();
    let changes = world::apply_pose_batch(
        ctx,
        &[world::PoseWrite {
            id: id.into(),
            fields,
        }],
        false,
    )?;
    world::pose_events(lua, ctx, changes)
}

fn set_part_transform(
    lua: &Lua,
    ctx: &WorldRef,
    id: &str,
    key: &str,
    value: Value,
) -> mlua::Result<bool> {
    if !is_basepart(ctx, id) || !matches!(key, "CFrame" | "Position" | "Orientation" | "Rotation") {
        return Ok(false);
    }
    let mut frame = if key == "CFrame" {
        cframe_arg(&value)?
    } else {
        cframe_from_json_lenient(&property(ctx, id, "CFrame")?)?
    };
    match key {
        "CFrame" => {}
        "Position" => frame.position = vector(&value, "Position")?,
        "Orientation" | "Rotation" => {
            let mut a = vector(&value, key)?;
            for value in &mut a {
                *value = value.to_radians();
            }
            let (sx, cx) = (a[0].sin(), a[0].cos());
            let (sy, cy) = (a[1].sin(), a[1].cos());
            let (sz, cz) = (a[2].sin(), a[2].cos());
            let rx = [1., 0., 0., 0., cx, -sx, 0., sx, cx];
            let ry = [cy, 0., sy, 0., 1., 0., -sy, 0., cy];
            let rz = [cz, -sz, 0., sz, cz, 0., 0., 0., 1.];
            let product = |l: [f64; 9], r: [f64; 9]| {
                let mut out = [0.; 9];
                for i in 0..3 {
                    for j in 0..3 {
                        for k in 0..3 {
                            out[i * 3 + j] += l[i * 3 + k] * r[k * 3 + j];
                        }
                    }
                }
                out
            };
            frame.rotation = if key == "Orientation" {
                product(product(ry, rx), rz)
            } else {
                product(product(rx, ry), rz)
            };
        }
        _ => unreachable!(),
    }
    if let Some(ortho) = orthonormalize_rotation(frame.rotation) {
        frame.rotation = ortho;
    }
    let handled = if key == "CFrame" {
        if let Some(other_char) = character_velocity::remote_character_for_root(ctx, id) {
            let has_rigid_links = crate::rust_host::joint_graph::Graph::build(
                ctx,
                crate::rust_host::joint_graph::Scope::Rigid,
            )
            .ok()
            .and_then(|g| g.connected(id, true).ok())
            .is_some_and(|m| !m.is_empty());
            if !has_rigid_links {
                pivots::move_model_parts_with_root(lua, ctx, &other_char, id, &frame)?;
                return Ok(true);
            }
        }
        pivots::bulk_move::move_rigid_frame(lua, ctx, id, &frame)?
    } else {
        match pivots::joint_poses::rebase(lua, ctx, id, &frame) {
            Ok(handled) => handled,
            Err(e)
                if character_velocity::binding(ctx, id).is_some()
                    && e.to_string().contains("joint rebase unavailable") =>
            {
                false
            }
            Err(e) => return Err(e),
        }
    };
    if !handled {
        let intent = character_transform::prepare(lua, ctx, id, &frame)?;
        store_frame(lua, ctx, id, frame)?;
        if let Some(intent) = intent { queue_intent(lua, ctx, intent)?; }
    }
    Ok(true)
}
fn set_cframe(lua: &Lua, ctx: &WorldRef, id: &str, value: Value) -> mlua::Result<bool> {
    set_part_transform(lua, ctx, id, "CFrame", value)
}
fn set_position(lua: &Lua, ctx: &WorldRef, id: &str, value: Value) -> mlua::Result<bool> {
    set_part_transform(lua, ctx, id, "Position", value)
}
fn set_orientation(lua: &Lua, ctx: &WorldRef, id: &str, value: Value) -> mlua::Result<bool> {
    set_part_transform(lua, ctx, id, "Orientation", value)
}
fn set_rotation(lua: &Lua, ctx: &WorldRef, id: &str, value: Value) -> mlua::Result<bool> {
    set_part_transform(lua, ctx, id, "Rotation", value)
}

fn validate_intent_queue(lua: &Lua, ctx: &WorldRef) -> mlua::Result<()> {
    if replaying_intents(lua) { return Ok(()); }
    let world=ctx.borrow();
    let limit=lua.app_data_ref::<IntentSequence>().map_or(0,|s|s.1.get());
    if limit==0 || world.effects.get("movement_intents").is_some_and(|v|v.as_array().is_none_or(|rows|rows.len()>=limit)) {
        return Err(err("local movement intent queue is full or invalid"));
    }
    let counter=lua.app_data_ref::<IntentSequence>().ok_or_else(||err("movement intent sequence is not installed"))?;
    counter.0.get().checked_add(1).ok_or_else(||err("movement intent sequence exhausted"))?;
    Ok(())
}
fn queue_intent(lua: &Lua, ctx: &WorldRef, mut value: Json) -> mlua::Result<()> {
    if replaying_intents(lua) { return Ok(()); }
    validate_intent_queue(lua,ctx)?;
    let observation = humanoid_move_observation::from_intent(ctx, &value)?;
    let mut world=ctx.borrow_mut();
    let counter=lua.app_data_ref::<IntentSequence>().unwrap();
    let sequence=counter.0.get()+1;
    counter.0.set(sequence);
    let mutation_cursor = world
        .effects
        .get("mutations")
        .and_then(Json::as_array)
        .map_or(0, |items| items.len());
    value["sequence"] = json!(sequence);
    value["mutation_cursor"] = json!(mutation_cursor);
    let intents = world
        .effects
        .entry("movement_intents")
        .or_insert_with(|| Json::Array(vec![]));
    let array = intents
        .as_array_mut()
        .ok_or_else(|| err("movement intent channel is invalid"))?;
    let target_control = matches!(value["kind"].as_str(), Some("MoveTo" | "Move" | "CancelMoveTo"))
        .then(|| value.clone());
    array.push(value);
    drop(world);
    if let Some(value) = target_control { move_to_target::accepted(lua, ctx, &value, sequence); }
    if let Some((id, input)) = observation { humanoid_move_observation::apply(lua, ctx, &id, input, sequence)?; }
    Ok(())
}

fn humanoid_move(
    _lua: &Lua,
    ctx: &WorldRef,
    id: &str,
    args: MultiValue,
) -> mlua::Result<MultiValue> {
    let receiver = class(ctx, id)?;
    if receiver != "Humanoid" && receiver != "Player" {
        return Err(err(
            "movement method requires a Humanoid or Player receiver",
        ));
    }
    let args: Vec<Value> = args.into_iter().collect();
    if args.is_empty() || args.len() > 2 {
        return Err(err(
            "Move expects a direction and optional camera-relative flag",
        ));
    }
    let direction = vector(&args[0], "Move")?;
    let relative = match args.get(1) {
        None | Some(Value::Boolean(false)) => false,
        Some(Value::Boolean(true)) => true,
        _ => return Err(err("Move camera-relative argument must be a boolean")),
    };
    let mut intent =
        json!({"kind":"Move","instance_id":id,"vector":direction,"relative_to_camera":relative});
    if relative {
        let workspace = ctx.borrow().services.get("Workspace").cloned();
        if let Some(workspace) = workspace {
            if let Ok(camera_ref) = world::get_property(ctx, &workspace, "CurrentCamera") {
                if let Some(camera_id) = camera_ref.get("$ref").and_then(Json::as_str) {
                    if let Ok(frame) = world::get_property(ctx, camera_id, "CFrame") {
                        if let Some(rotation) = frame.get("$cframe").and_then(|v| v.get("rotation"))
                        {
                            let received_revision = world::get_property_revision(ctx, camera_id, "CFrame").is_some();
                            let origin = ctx
                                .borrow()
                                .nodes
                                .get(camera_id)
                                .map(|n| {
                                    if n.local_overrides.contains_key("CFrame") {
                                        "local"
                                    } else if received_revision {
                                        "received"
                                    } else {
                                        "class_default"
                                    }
                                })
                                .unwrap_or("unavailable");
                            intent["camera"] = json!({"instance_id":camera_id,"rotation":rotation,"origin":origin});
                        }
                    }
                }
            }
        }
        if intent.get("camera").is_none() {
            intent["camera"] = json!({"instance_id":null,"rotation":[1.,0.,0.,0.,1.,0.,0.,0.,1.],"origin":"class_default"});
        }
    }
    queue_intent(_lua, ctx, intent)?;
    Ok(MultiValue::new())
}
fn humanoid_move_to(
    _lua: &Lua,
    ctx: &WorldRef,
    id: &str,
    args: MultiValue,
) -> mlua::Result<MultiValue> {
    let args: Vec<Value> = args.into_iter().collect();
    if args.is_empty() || args.len() > 2 {
        return Err(err("MoveTo expects a target Vector3 and an optional BasePart"));
    }
    let target = vector(&args[0], "MoveTo")?;
    let part = humanoid_walk_target::part(ctx, args.get(1).unwrap_or(&Value::Nil))?;
    validate_intent_queue(_lua, ctx)?;
    world::set_property(_lua, ctx, id, "WalkToPoint", json!({"$vector3":target}))?;
    world::set_property(_lua, ctx, id, "WalkToPart",
        part.as_ref().map_or(Json::Null, |part| json!({"$ref":part})))?;
    let mut intent = json!({"kind":"MoveTo","instance_id":id,"vector":target});
    if let Some(part) = part { intent["part_id"] = json!(part); }
    queue_intent(
        _lua,
        ctx,
        intent,
    )?;
    Ok(MultiValue::new())
}

fn humanoid_get_state(
    lua: &Lua,
    ctx: &WorldRef,
    id: &str,
    args: MultiValue,
) -> mlua::Result<MultiValue> {
    if !args.is_empty() {
        return Err(err("GetState expects no arguments"));
    }
    if class(ctx, id)? != "Humanoid" {
        return Err(err("Humanoid receiver required"));
    }
    // The engine's resting state is Running; use it when no state has been
    // received yet on complete/client humanoids or permissive game snapshots
    // so PlayerModule's frame loop does not fault on spawn.
    let value = match super::humanoid_state::observed(ctx, id)? {
        Some(value) => value,
        None => {
            let default_allowed = {
                let w = ctx.borrow();
                w.tolerate_unknown_sets
                    || w.nodes
                        .get(id)
                        .is_some_and(|n| n.received_creation_complete || !n.server_owned)
            };
            if default_allowed {
                8
            } else {
                return Err(err(
                    "Humanoid state is unavailable until received state or local physics feedback exists",
                ));
            }
        }
    };
    let mut out = MultiValue::new();
    out.push_back(state_item(lua, value)?);
    Ok(out)
}
fn humanoid_get_state_enabled(
    _lua: &Lua,
    ctx: &WorldRef,
    id: &str,
    args: MultiValue,
) -> mlua::Result<MultiValue> {
    if class(ctx, id)? != "Humanoid" {
        return Err(err("Humanoid receiver required"));
    }
    let args: Vec<Value> = args.into_iter().collect();
    if args.len() != 1 {
        return Err(err("GetStateEnabled expects a HumanoidStateType"));
    }
    let state = state_arg(&args[0])?;
    let key = format!("__HumanoidStateEnabled_{}", state.value);
    let enabled = ctx
        .borrow()
        .nodes
        .get(id)
        .and_then(|n| n.local_overrides.get(&key))
        .and_then(Json::as_bool)
        .unwrap_or(true);
    Ok(MultiValue::from_vec(vec![Value::Boolean(enabled)]))
}
fn humanoid_change_state(
    _lua: &Lua,
    ctx: &WorldRef,
    id: &str,
    args: MultiValue,
) -> mlua::Result<MultiValue> {
    if class(ctx, id)? != "Humanoid" {
        return Err(err("Humanoid receiver required"));
    }
    let args: Vec<Value> = args.into_iter().collect();
    if args.len() != 1 {
        return Err(err("ChangeState expects a HumanoidStateType"));
    }
    let state = state_arg(&args[0])?;
    let node = ctx
        .borrow()
        .nodes
        .get(id)
        .cloned()
        .ok_or_else(|| err("Humanoid is unavailable"))?;
    if node.destroyed {
        return Err(err("cannot change state on a destroyed Humanoid"));
    }
    let key = format!("__HumanoidStateEnabled_{}", state.value);
    if node.local_overrides.get(&key).and_then(Json::as_bool) == Some(false) {
        return Ok(MultiValue::new());
    }
    if world::get_property(ctx, id, "Health")
        .ok()
        .and_then(|v| v.as_f64())
        .is_some_and(|health| health <= 0.)
        && state.value != 15
    {
        return Ok(MultiValue::from_vec(vec![Value::Nil]));
    }
    queue_intent(
        _lua,
        ctx,
        json!({"kind":"ChangeState","instance_id":id,"state":state.name,"state_value":state.value}),
    )?;
    Ok(MultiValue::new())
}
fn humanoid_set_state_enabled(
    lua: &Lua,
    ctx: &WorldRef,
    id: &str,
    args: MultiValue,
) -> mlua::Result<MultiValue> {
    if class(ctx, id)? != "Humanoid" {
        return Err(err("Humanoid receiver required"));
    }
    let args: Vec<Value> = args.into_iter().collect();
    if args.len() != 2 {
        return Err(err(
            "SetStateEnabled expects a HumanoidStateType and boolean",
        ));
    }
    let state = state_arg(&args[0])?;
    let Value::Boolean(enabled) = args[1] else {
        return Err(err("SetStateEnabled expects a boolean"));
    };
    if ctx.borrow().nodes.get(id).is_none_or(|n| n.destroyed) {
        return Err(err("cannot set state enabled on a destroyed Humanoid"));
    }
    let key = format!("__HumanoidStateEnabled_{}", state.value);
    queue_intent(
        lua,
        ctx,
        json!({"kind":"SetStateEnabled","instance_id":id,"state":state.name,"state_value":state.value,"enabled":enabled}),
    )?;
    let previous=ctx.borrow().nodes.get(id).and_then(|n|n.local_overrides.get(&key)).and_then(Json::as_bool).unwrap_or(true);
    world::set_engine_property(ctx, id, &key, json!(enabled), None)?;
    if previous!=enabled {
        super::signals::fire(lua,ctx,id,"StateEnabledChanged",MultiValue::from_vec(vec![state_item(lua,state.value)?,Value::Boolean(enabled)]))?;
    }
    Ok(MultiValue::new())
}
fn set_humanoid_pose_bool(
    lua: &Lua,
    ctx: &WorldRef,
    id: &str,
    key: &str,
    value: Value,
) -> mlua::Result<bool> {
    if class(ctx, id)? != "Humanoid" || !matches!(key, "Sit" | "PlatformStand") {
        return Ok(false);
    }
    let Value::Boolean(value) = value else {
        return Err(err(format!("{key} must be a boolean")));
    };
    world::set_property(lua, ctx, id, key, json!(value))?;
    Ok(true)
}
fn get_humanoid_pose_bool(
    _lua: &Lua,
    ctx: &WorldRef,
    id: &str,
    key: &str,
) -> mlua::Result<Option<Value>> {
    if class(ctx, id)? != "Humanoid" || !matches!(key, "Sit" | "PlatformStand") {
        return Ok(None);
    }
    Ok(Some(Value::Boolean(
        world::get_property(ctx, id, key)
            .ok()
            .and_then(|v| v.as_bool())
            .unwrap_or(false),
    )))
}
fn get_humanoid_state_signal(
    lua: &Lua,
    ctx: &WorldRef,
    id: &str,
    key: &str,
) -> mlua::Result<Option<Value>> {
    if class(ctx, id)? != "Humanoid" || !matches!(key, "StateChanged" | "Jumping" | "FreeFalling" | "Running" | "FallingDown" | "GettingUp" | "Ragdoll" | "PlatformStanding" | "Strafing" | "StateEnabledChanged" | "MoveToFinished") {
        return Ok(None);
    }
    Ok(Some(super::signals::signal(lua, ctx, id, key)?))
}

fn set_gravity(lua: &Lua, ctx: &WorldRef, id: &str, value: Value) -> mlua::Result<bool> {
    if class(ctx, id)? != "Workspace" {
        return Ok(false);
    }
    let gravity = match value {
        Value::Number(n) => n,
        Value::Integer(n) => n as f64,
        _ => return Err(err("Gravity must be a number")),
    };
    if !gravity.is_finite() || !(0.0..=crate::live_physics::MAX_LOCAL_GRAVITY).contains(&gravity) {
        return Err(err("Gravity must be finite and between 0 and 1000000"));
    }
    validate_intent_queue(lua, ctx)?;
    let received_sequence = ctx.borrow().sequence;
    world::set_property(lua, ctx, id, "Gravity", json!(gravity))?;
    queue_intent(lua, ctx, json!({"kind":"Gravity","instance_id":id,
        "value":gravity,"received_sequence":received_sequence}))?;
    Ok(true)
}
fn get_gravity(lua: &Lua, ctx: &WorldRef, id: &str) -> mlua::Result<Option<Value>> {
    if class(ctx, id)? != "Workspace" {
        return Ok(None);
    }
    let json = world::get_property(ctx, id, "Gravity")?;
    Ok(Some(values::from_json(lua, &json)?))
}
fn set_anchored(lua: &Lua, ctx: &WorldRef, id: &str, value: Value) -> mlua::Result<bool> {
    if !is_basepart(ctx, id) {
        return Ok(false);
    }
    if !matches!(value, Value::Boolean(_)) {
        return Err(err("Anchored must be a boolean"));
    }
    let previous = property(ctx, id, "Anchored")?;
    if previous.as_bool().is_none() {
        return Err(err("Anchored state is unavailable in snapshot"));
    }
    world::set_property(lua, ctx, id, "Anchored", values::to_json(lua, &value)?)?;
    Ok(true)
}


fn set_humanoid_jump(lua: &Lua, ctx: &WorldRef, id: &str, value: Value) -> mlua::Result<bool> {
    if class(ctx, id)? != "Humanoid" {
        return Ok(false);
    }
    // PlayerModule assigns `GetIsJumping() or (touchController and ...)`, which
    // yields nil on desktop. The engine coerces nil to false.
    let requested = match value {
        Value::Boolean(v) => v,
        Value::Nil => false,
        _ => return Err(err("Jump must be a boolean")),
    };
    if requested { validate_intent_queue(lua,ctx)?; }
    let previous = world::get_property(ctx, id, "Jump").ok();
    if previous.as_ref().and_then(Json::as_bool) != Some(requested) {
        world::set_property(lua, ctx, id, "Jump", json!(requested))?;
    }
    if requested {
        let mut settings = Json::Object(Default::default());
        for name in [
            "UseJumpPower",
            "JumpPower",
            "JumpHeight",
            "Health",
            "PlatformStand",
            "Sit",
        ] {
            if let Ok(value) = world::get_property(ctx, id, name) {
                settings[name] = value;
            }
        }
        queue_intent(
            lua,
            ctx,
            json!({"kind":"Jump","instance_id":id,"jump_settings":settings}),
        )?;
    }
    Ok(true)
}

fn find_player_backpack_for_character(ctx: &WorldRef, character: &str) -> Option<String> {
    let player_id = {
        let w = ctx.borrow();
        w.nodes.class_ids("Player").iter().find_map(|pid| {
            if !w.nodes.is_live(pid) {
                return None;
            }
            let char_ref = w
                .nodes
                .with_node(pid, |n| {
                    world::node_property(n, "Character")
                        .and_then(|v| v.get("$ref").and_then(Json::as_str).map(str::to_owned))
                })
                .flatten();
            (char_ref.as_deref() == Some(character)).then(|| pid.clone())
        })
    }?;
    world::children(ctx, &player_id)
        .into_iter()
        .find(|child| world::is_a(ctx, child, "Backpack"))
}

fn humanoid_equip_tool(
    lua: &Lua,
    ctx: &WorldRef,
    id: &str,
    args: MultiValue,
) -> mlua::Result<MultiValue> {
    if class(ctx, id)? != "Humanoid" || !ctx.borrow().nodes.is_live(id) {
        return Err(err("EquipTool requires a live Humanoid"));
    }
    let args: Vec<Value> = args.into_iter().collect();
    if args.len() != 1 {
        return Err(err("EquipTool expects one Tool instance"));
    }
    let tool_id = world::instance_id(&args[0])
        .filter(|_| world::instance_belongs_to(&args[0], ctx))
        .ok_or_else(|| err("EquipTool expects a Tool from this world"))?;
    if !ctx.borrow().nodes.is_live(&tool_id) || !world::is_a(ctx, &tool_id, "Tool") {
        return Err(err("EquipTool expects a live Tool"));
    }
    let Some(character) = ctx.borrow().nodes.live_parent(id) else {
        return Ok(MultiValue::new());
    };
    if let Some(backpack) = find_player_backpack_for_character(ctx, &character) {
        for child in world::children(ctx, &character) {
            if child != tool_id && world::is_a(ctx, &child, "Tool") {
                world::set_property(lua, ctx, &child, "Parent", json!({"$ref": backpack}))?;
            }
        }
    }
    world::set_property(lua, ctx, &tool_id, "Parent", json!({"$ref": character}))?;
    Ok(MultiValue::new())
}

fn humanoid_unequip_tools(
    lua: &Lua,
    ctx: &WorldRef,
    id: &str,
    args: MultiValue,
) -> mlua::Result<MultiValue> {
    if !args.is_empty() {
        return Err(err("UnequipTools expects no arguments"));
    }
    if class(ctx, id)? != "Humanoid" || !ctx.borrow().nodes.is_live(id) {
        return Err(err("UnequipTools requires a live Humanoid"));
    }
    let Some(character) = ctx.borrow().nodes.live_parent(id) else {
        return Ok(MultiValue::new());
    };
    let dest = find_player_backpack_for_character(ctx, &character)
        .map_or(Json::Null, |bp| json!({"$ref": bp}));
    for child in world::children(ctx, &character) {
        if world::is_a(ctx, &child, "Tool") {
            world::set_property(lua, ctx, &child, "Parent", dest.clone())?;
        }
    }
    Ok(MultiValue::new())
}

fn get_humanoid_floor_material(
    lua: &Lua,
    ctx: &WorldRef,
    id: &str,
    _key: &str,
) -> mlua::Result<Option<Value>> {
    if class(ctx, id)? != "Humanoid" {
        return Ok(None);
    }
    let observed_state = super::humanoid_state::observed(ctx, id)?.or_else(|| {
        ctx.borrow()
            .effects
            .get("movement_intents")
            .and_then(Json::as_array)
            .and_then(|rows| {
                rows.iter().rev().find_map(|row| {
                    (row.get("kind").and_then(Json::as_str) == Some("ChangeState")
                        && row.get("instance_id").and_then(Json::as_str) == Some(id))
                    .then(|| row.get("state_value").and_then(Json::as_i64).map(|v| v as i32))
                    .flatten()
                })
            })
    });
    if matches!(observed_state, Some(3 | 5 | 6)) {
        return Ok(Some(Value::UserData(super::enums::enum_item(
            lua, "Material", "Air",
        )?)));
    }
    let explicit = {
        let w = ctx.borrow();
        w.nodes
            .with_node(id, |n| world::node_property(n, "FloorMaterial"))
            .flatten()
    };
    if let Some(prop) = explicit {
        if !prop.is_null() {
            return Ok(Some(values::from_json(lua, &prop)?));
        }
    }
    Ok(Some(Value::UserData(super::enums::enum_item(
        lua, "Material", "Plastic",
    )?)))
}

#[derive(Clone, Default)]
struct ToolEquipState(Rc<std::cell::RefCell<ToolEquipInner>>);

#[derive(Default)]
struct ToolEquipInner {
    equipped: std::collections::HashMap<(usize, String), String>,
    fallback_mice: std::collections::HashMap<usize, String>,
}

fn world_ptr_key(ctx: &WorldRef) -> usize {
    Rc::as_ptr(ctx) as usize
}

fn is_character_model(ctx: &WorldRef, id: &str) -> bool {
    ctx.borrow().nodes.is_live(id)
        && world::is_a(ctx, id, "Model")
        && world::children(ctx, id)
            .iter()
            .any(|child| ctx.borrow().nodes.is_live(child) && world::is_a(ctx, child, "Humanoid"))
}

fn local_player_id(ctx: &WorldRef) -> Option<String> {
    let direct = ctx
        .borrow()
        .snapshot
        .get("local_player")
        .and_then(Json::as_str)
        .map(str::to_owned);
    if let Some(lp) = direct.filter(|lp| ctx.borrow().nodes.is_live(lp)) {
        return Some(lp);
    }
    let players_id = ctx.borrow().services.get("Players").cloned()?;
    let lp = world::get_property(ctx, &players_id, "LocalPlayer")
        .ok()
        .and_then(|v| v.get("$ref").and_then(Json::as_str).map(str::to_owned))?;
    ctx.borrow().nodes.is_live(&lp).then_some(lp)
}

fn is_local_player_character(ctx: &WorldRef, character: &str) -> bool {
    let Some(lp) = local_player_id(ctx) else {
        return false;
    };
    world::get_property(ctx, &lp, "Character")
        .ok()
        .and_then(|v| v.get("$ref").and_then(Json::as_str).map(str::to_owned))
        .as_deref()
        == Some(character)
}

fn find_context_action_service(ctx: &WorldRef) -> Option<String> {
    let w = ctx.borrow();
    w.services
        .get("ContextActionService")
        .filter(|id| w.nodes.is_live(id))
        .cloned()
        .or_else(|| w.nodes.first_live_id_of_class("ContextActionService"))
}

fn seed_equipped_tools(lua: &Lua, ctx: &WorldRef) {
    let Some(state) = lua.app_data_ref::<ToolEquipState>().map(|s| s.clone()) else {
        return;
    };
    let wkey = world_ptr_key(ctx);
    let tool_ids: Vec<String> = {
        let w = ctx.borrow();
        w.nodes
            .matching_class_ids(|c| c == "Tool" || world::class_chain(c).iter().any(|p| p == "Tool"))
            .filter(|tid| w.nodes.is_live(tid))
            .map(str::to_owned)
            .collect()
    };
    for tid in tool_ids {
        if let Some(parent) = ctx.borrow().nodes.live_parent(&tid) {
            if is_character_model(ctx, &parent) {
                let mut inner = state.0.borrow_mut();
                if inner.equipped.len() >= 4096 {
                    inner.equipped.clear();
                }
                inner.equipped.insert((wkey, tid), parent);
            }
        }
    }
}

fn sync_tool_equip_parent(lua: &Lua, ctx: &WorldRef, id: &str) -> mlua::Result<()> {
    let Some(state) = lua.app_data_ref::<ToolEquipState>().map(|s| s.clone()) else {
        return Ok(());
    };
    let wkey = world_ptr_key(ctx);
    if world::is_a(ctx, id, "Humanoid") {
        if let Some(parent) = ctx.borrow().nodes.live_parent(id) {
            if is_character_model(ctx, &parent) {
                for child in world::children(ctx, &parent) {
                    if ctx.borrow().nodes.is_live(&child) && world::is_a(ctx, &child, "Tool") {
                        let mut inner = state.0.borrow_mut();
                        if inner.equipped.len() >= 4096 {
                            inner.equipped.clear();
                        }
                        inner.equipped.insert((wkey, child), parent.clone());
                    }
                }
            }
        }
        return Ok(());
    }
    if !world::is_a(ctx, id, "Tool") {
        return Ok(());
    }
    let new_char = ctx
        .borrow()
        .nodes
        .live_parent(id)
        .filter(|p| is_character_model(ctx, p));
    let old_char = {
        let mut inner = state.0.borrow_mut();
        let prev = inner.equipped.remove(&(wkey, id.to_owned()));
        if let Some(ref nc) = new_char {
            if inner.equipped.len() >= 4096 {
                inner.equipped.clear();
            }
            inner.equipped.insert((wkey, id.to_owned()), nc.clone());
        }
        prev
    };
    if old_char == new_char {
        return Ok(());
    }
    // Tool.Equipped / Unequipped follow the tool into and out of a
    // character; Equipped carries the local player's Mouse, nil for an NPC.
    if old_char.is_some() {
        super::signals::fire(lua, ctx, id, "Unequipped", MultiValue::new())?;
    }
    if let Some(new_c) = &new_char {
        let mouse = if is_local_player_character(ctx, new_c) {
            lua.load("local p = game:GetService('Players').LocalPlayer return p and p:GetMouse()")
                .eval::<Value>()
                .unwrap_or(Value::Nil)
        } else {
            Value::Nil
        };
        super::signals::fire(lua, ctx, id, "Equipped", MultiValue::from_vec(vec![mouse]))?;
    }
    if let Some(old_c) = old_char {
        if is_local_player_character(ctx, &old_c) {
            if let Some(cas_id) = find_context_action_service(ctx) {
                let tool_val = world::instance(lua, ctx, id)?;
                super::signals::fire(
                    lua,
                    ctx,
                    &cas_id,
                    "LocalToolUnequipped",
                    MultiValue::from_vec(vec![tool_val]),
                )?;
            }
        }
    }
    if let Some(new_c) = new_char {
        if is_local_player_character(ctx, &new_c) {
            if let Some(cas_id) = find_context_action_service(ctx) {
                let tool_val = world::instance(lua, ctx, id)?;
                super::signals::fire(
                    lua,
                    ctx,
                    &cas_id,
                    "LocalToolEquipped",
                    MultiValue::from_vec(vec![tool_val]),
                )?;
            }
        }
    }
    Ok(())
}

fn player_get_mouse_fallback(
    lua: &Lua,
    ctx: &WorldRef,
    id: &str,
    args: MultiValue,
) -> mlua::Result<MultiValue> {
    if !args.is_empty() {
        return Err(err("GetMouse takes no arguments"));
    }
    if local_player_id(ctx).as_deref() != Some(id) {
        return Err(err("GetMouse requires LocalPlayer"));
    }
    let state = lua.app_data_ref::<ToolEquipState>().map(|s| s.clone());
    let wkey = world_ptr_key(ctx);
    if let Some(ref st) = state {
        let cached = st.0.borrow().fallback_mice.get(&wkey).cloned();
        if let Some(mid) = cached {
            if ctx.borrow().nodes.is_live(&mid) {
                return Ok(MultiValue::from_vec(vec![world::instance(lua, ctx, &mid)?]));
            }
        }
    }
    let mouse = world::create_internal_node(lua, ctx, "PlayerMouse", None, Default::default())?;
    if let (Some(st), Some(mid)) = (state, world::instance_id(&mouse)) {
        let mut inner = st.0.borrow_mut();
        if inner.fallback_mice.len() >= 64 {
            inner.fallback_mice.clear();
        }
        inner.fallback_mice.insert(wkey, mid);
    }
    Ok(MultiValue::from_vec(vec![mouse]))
}

fn tool_activate(
    lua: &Lua,
    ctx: &WorldRef,
    id: &str,
    args: MultiValue,
) -> mlua::Result<MultiValue> {
    if !args.is_empty() {
        return Err(err("Activate expects no arguments"));
    }
    if !world::is_a(ctx, id, "Tool") {
        return Err(err("Activate requires a Tool"));
    }
    if !ctx.borrow().nodes.is_live(id) {
        return Ok(MultiValue::new());
    }
    let enabled = world::get_property(ctx, id, "Enabled")
        .ok()
        .and_then(|v| v.as_bool())
        .unwrap_or(true);
    if enabled {
        super::signals::fire(lua, ctx, id, "Activated", MultiValue::new())?;
    }
    Ok(MultiValue::new())
}

fn tool_deactivate(
    lua: &Lua,
    ctx: &WorldRef,
    id: &str,
    args: MultiValue,
) -> mlua::Result<MultiValue> {
    if !args.is_empty() {
        return Err(err("Deactivate expects no arguments"));
    }
    if !world::is_a(ctx, id, "Tool") {
        return Err(err("Deactivate requires a Tool"));
    }
    if ctx.borrow().nodes.is_live(id) {
        super::signals::fire(lua, ctx, id, "Deactivated", MultiValue::new())?;
    }
    Ok(MultiValue::new())
}

fn read_tool_grip(ctx: &WorldRef, id: &str) -> CFrameValue {
    if let Ok(raw) = world::get_property(ctx, id, "Grip") {
        if let Ok(cf) = cframe_from_json_lenient(&raw) {
            return cf;
        }
    }
    CFrameValue::new([0.0; 3], [1.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 1.0])
}

fn vec3_cross(a: [f64; 3], b: [f64; 3]) -> [f64; 3] {
    [
        a[1] * b[2] - a[2] * b[1],
        a[2] * b[0] - a[0] * b[2],
        a[0] * b[1] - a[1] * b[0],
    ]
}

fn vec3_unit(v: [f64; 3], label: &str) -> mlua::Result<[f64; 3]> {
    let n = (v[0] * v[0] + v[1] * v[1] + v[2] * v[2]).sqrt();
    if !n.is_finite() || n <= 1e-9 {
        return Err(err(format!("{label} must be a non-zero Vector3")));
    }
    Ok([v[0] / n, v[1] / n, v[2] / n])
}

fn sync_tool_grip_fields(lua: &Lua, ctx: &WorldRef, id: &str, cf: &CFrameValue) -> mlua::Result<()> {
    let right = [cf.rotation[0], cf.rotation[3], cf.rotation[6]];
    let up = [cf.rotation[1], cf.rotation[4], cf.rotation[7]];
    let forward = [-cf.rotation[2], -cf.rotation[5], -cf.rotation[8]];
    world::set_property(lua, ctx, id, "Grip", encode_frame(cf))?;
    world::set_property(lua, ctx, id, "GripPos", json!({"$vector3": cf.position}))?;
    world::set_property(lua, ctx, id, "GripRight", json!({"$vector3": right}))?;
    world::set_property(lua, ctx, id, "GripUp", json!({"$vector3": up}))?;
    world::set_property(lua, ctx, id, "GripForward", json!({"$vector3": forward}))?;
    Ok(())
}

fn get_tool_property(
    lua: &Lua,
    ctx: &WorldRef,
    id: &str,
    key: &str,
) -> mlua::Result<Option<Value>> {
    if !world::is_a(ctx, id, "Tool") {
        return Ok(None);
    }
    if let Ok(raw) = world::get_property(ctx, id, key) {
        if !raw.is_null() {
            if key == "Grip" {
                let cf = cframe_from_json_lenient(&raw)?;
                return Ok(Some(Value::UserData(lua.create_userdata(cf)?)));
            }
            return world::value_from_json(lua, ctx, &raw).map(Some);
        }
    }
    match key {
        "Grip" => {
            let cf = read_tool_grip(ctx, id);
            Ok(Some(Value::UserData(lua.create_userdata(cf)?)))
        }
        "GripPos" => {
            let cf = read_tool_grip(ctx, id);
            Ok(Some(values::from_json(lua, &json!({"$vector3": cf.position}))?))
        }
        "GripRight" => {
            let cf = read_tool_grip(ctx, id);
            let v = [cf.rotation[0], cf.rotation[3], cf.rotation[6]];
            Ok(Some(values::from_json(lua, &json!({"$vector3": v}))?))
        }
        "GripUp" => {
            let cf = read_tool_grip(ctx, id);
            let v = [cf.rotation[1], cf.rotation[4], cf.rotation[7]];
            Ok(Some(values::from_json(lua, &json!({"$vector3": v}))?))
        }
        "GripForward" => {
            let cf = read_tool_grip(ctx, id);
            let v = [-cf.rotation[2], -cf.rotation[5], -cf.rotation[8]];
            Ok(Some(values::from_json(lua, &json!({"$vector3": v}))?))
        }
        "Enabled" | "CanBeDropped" | "RequiresHandle" => Ok(Some(Value::Boolean(true))),
        "ManualActivationOnly" => Ok(Some(Value::Boolean(false))),
        "ToolTip" => Ok(Some(Value::String(lua.create_string("")?))),
        _ => Ok(None),
    }
}

fn set_tool_property(
    lua: &Lua,
    ctx: &WorldRef,
    id: &str,
    key: &str,
    value: Value,
) -> mlua::Result<bool> {
    if !world::is_a(ctx, id, "Tool") {
        return Ok(false);
    }
    match key {
        "Grip" => {
            let mut cf = cframe_arg(&value)?;
            if !cf.rotation_known
                || cf.position.iter().any(|x| !x.is_finite() || x.abs() > 1.0e6)
            {
                return Err(err("Grip requires a finite CFrame"));
            }
            cf.rotation = orthonormalize_rotation(cf.rotation)
                .ok_or_else(|| err("Grip rotation must be right-handed and orthonormal"))?;
            sync_tool_grip_fields(lua, ctx, id, &cf)?;
            Ok(true)
        }
        "GripPos" => {
            let pos = vector(&value, "GripPos")?;
            let mut cf = read_tool_grip(ctx, id);
            cf.position = pos;
            sync_tool_grip_fields(lua, ctx, id, &cf)?;
            Ok(true)
        }
        "GripRight" => {
            let x = vec3_unit(vector(&value, "GripRight")?, "GripRight")?;
            let cur = read_tool_grip(ctx, id);
            let cur_up = [cur.rotation[1], cur.rotation[4], cur.rotation[7]];
            let mut c = vec3_cross(x, cur_up);
            if c[0] * c[0] + c[1] * c[1] + c[2] * c[2] <= 1e-12 {
                let fallback = if x[1].abs() < 0.9 { [0.0, 1.0, 0.0] } else { [0.0, 0.0, 1.0] };
                c = vec3_cross(x, fallback);
            }
            let z = vec3_unit(c, "GripRight")?;
            let y = vec3_unit(vec3_cross(z, x), "GripRight")?;
            let cf = CFrameValue::new(
                cur.position,
                [x[0], y[0], z[0], x[1], y[1], z[1], x[2], y[2], z[2]],
            );
            sync_tool_grip_fields(lua, ctx, id, &cf)?;
            Ok(true)
        }
        "GripUp" => {
            let y = vec3_unit(vector(&value, "GripUp")?, "GripUp")?;
            let cur = read_tool_grip(ctx, id);
            let cur_z = [cur.rotation[2], cur.rotation[5], cur.rotation[8]];
            let mut c = vec3_cross(y, cur_z);
            if c[0] * c[0] + c[1] * c[1] + c[2] * c[2] <= 1e-12 {
                let fallback = if y[2].abs() < 0.9 { [0.0, 0.0, 1.0] } else { [1.0, 0.0, 0.0] };
                c = vec3_cross(y, fallback);
            }
            let x = vec3_unit(c, "GripUp")?;
            let z = vec3_unit(vec3_cross(x, y), "GripUp")?;
            let cf = CFrameValue::new(
                cur.position,
                [x[0], y[0], z[0], x[1], y[1], z[1], x[2], y[2], z[2]],
            );
            sync_tool_grip_fields(lua, ctx, id, &cf)?;
            Ok(true)
        }
        "GripForward" => {
            let f = vec3_unit(vector(&value, "GripForward")?, "GripForward")?;
            let z = [-f[0], -f[1], -f[2]];
            let cur = read_tool_grip(ctx, id);
            let cur_up = [cur.rotation[1], cur.rotation[4], cur.rotation[7]];
            let mut c = vec3_cross(cur_up, z);
            if c[0] * c[0] + c[1] * c[1] + c[2] * c[2] <= 1e-12 {
                let fallback = if z[1].abs() < 0.9 { [0.0, 1.0, 0.0] } else { [1.0, 0.0, 0.0] };
                c = vec3_cross(fallback, z);
            }
            let x = vec3_unit(c, "GripForward")?;
            let y = vec3_unit(vec3_cross(z, x), "GripForward")?;
            let cf = CFrameValue::new(
                cur.position,
                [x[0], y[0], z[0], x[1], y[1], z[1], x[2], y[2], z[2]],
            );
            sync_tool_grip_fields(lua, ctx, id, &cf)?;
            Ok(true)
        }
        "Enabled" | "CanBeDropped" | "RequiresHandle" | "ManualActivationOnly" => {
            let Value::Boolean(b) = value else {
                return Err(err(format!("{key} must be a boolean")));
            };
            world::set_property(lua, ctx, id, key, json!(b))?;
            Ok(true)
        }
        "ToolTip" => {
            let Value::String(s) = value else {
                return Err(err("ToolTip must be a string"));
            };
            let text = s.to_str()?.to_owned();
            world::set_property(lua, ctx, id, key, Json::String(text))?;
            Ok(true)
        }
        _ => Ok(false),
    }
}

fn humanoid_get_accessories(
    lua: &Lua,
    ctx: &WorldRef,
    id: &str,
    args: MultiValue,
) -> mlua::Result<MultiValue> {
    if !args.is_empty() {
        return Err(err("GetAccessories expects no arguments"));
    }
    if !world::is_a(ctx, id, "Humanoid") {
        return Err(err("GetAccessories requires a Humanoid"));
    }
    let table = lua.create_table()?;
    if let Some(character) = ctx.borrow().nodes.live_parent(id) {
        let mut idx = 1usize;
        for child in world::children(ctx, &character) {
            if ctx.borrow().nodes.is_live(&child) && world::is_a(ctx, &child, "Accoutrement") {
                table.raw_set(idx, world::instance(lua, ctx, &child)?)?;
                idx += 1;
            }
        }
    }
    Ok(MultiValue::from_vec(vec![Value::Table(table)]))
}

fn humanoid_remove_accessories(
    lua: &Lua,
    ctx: &WorldRef,
    id: &str,
    args: MultiValue,
) -> mlua::Result<MultiValue> {
    if !args.is_empty() {
        return Err(err("RemoveAccessories expects no arguments"));
    }
    if !world::is_a(ctx, id, "Humanoid") || !ctx.borrow().nodes.is_live(id) {
        return Err(err("RemoveAccessories requires a live Humanoid"));
    }
    let Some(character) = ctx.borrow().nodes.live_parent(id) else {
        return Ok(MultiValue::new());
    };
    for child in world::children(ctx, &character) {
        if ctx.borrow().nodes.is_live(&child) && world::is_a(ctx, &child, "Accoutrement") {
            world::set_property(lua, ctx, &child, "Parent", Json::Null)?;
        }
    }
    Ok(MultiValue::new())
}

fn read_cframe_or_identity(ctx: &WorldRef, id: &str, key: &str) -> CFrameValue {
    world::get_property(ctx, id, key)
        .ok()
        .and_then(|v| cframe_from_json_lenient(&v).ok())
        .unwrap_or_else(|| {
            CFrameValue::new([0.0; 3], [1.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 1.0])
        })
}

fn find_matching_character_attachment(
    ctx: &WorldRef,
    character: &str,
    accessory_id: &str,
    att_name: &str,
) -> Option<(String, String)> {
    for desc in world::descendants(ctx, character) {
        if desc == accessory_id || is_descendant_by_parent(ctx, &desc, accessory_id) {
            continue;
        }
        let is_matching_att = {
            let w = ctx.borrow();
            w.nodes.is_live(&desc)
                && w.nodes.name_matches(&desc, att_name)
                && w.nodes
                    .class_name(&desc)
                    .is_some_and(|c| c == "Attachment" || world::class_chain(c).iter().any(|p| p == "Attachment"))
        };
        if !is_matching_att {
            continue;
        }
        if let Some(parent_part) = ctx.borrow().nodes.live_parent(&desc) {
            if is_basepart(ctx, &parent_part) {
                return Some((parent_part, desc));
            }
        }
    }
    None
}

fn humanoid_add_accessory(
    lua: &Lua,
    ctx: &WorldRef,
    id: &str,
    args: MultiValue,
) -> mlua::Result<MultiValue> {
    if !world::is_a(ctx, id, "Humanoid") || !ctx.borrow().nodes.is_live(id) {
        return Err(err("AddAccessory requires a live Humanoid"));
    }
    let args_vec: Vec<Value> = args.into_iter().collect();
    if args_vec.len() != 1 {
        return Err(err("AddAccessory expects one Accoutrement instance"));
    }
    let acc_id = world::instance_id(&args_vec[0])
        .filter(|_| world::instance_belongs_to(&args_vec[0], ctx))
        .ok_or_else(|| err("AddAccessory expects an Accoutrement from this world"))?;
    if !ctx.borrow().nodes.is_live(&acc_id) || !world::is_a(ctx, &acc_id, "Accoutrement") {
        return Err(err("AddAccessory expects a live Accoutrement"));
    }
    let Some(character) = ctx.borrow().nodes.live_parent(id) else {
        return Ok(MultiValue::new());
    };
    if ctx.borrow().nodes.live_parent(&acc_id).as_deref() != Some(character.as_str()) {
        world::set_property(lua, ctx, &acc_id, "Parent", json!({"$ref": character}))?;
    }
    let handle_id = world::children(ctx, &acc_id).into_iter().find(|cid| {
        let live_named = {
            let w = ctx.borrow();
            w.nodes.is_live(cid) && w.nodes.name_matches(cid, "Handle")
        };
        live_named && is_basepart(ctx, cid)
    });
    let Some(handle_id) = handle_id else {
        return Ok(MultiValue::new());
    };
    let handle_att = world::children(ctx, &handle_id).into_iter().find(|cid| {
        ctx.borrow().nodes.is_live(cid) && world::is_a(ctx, cid, "Attachment")
    });
    let mut link: Option<(String, CFrameValue, CFrameValue)> = None;
    if let Some(ref hatt_id) = handle_att {
        let att_name = ctx
            .borrow()
            .nodes
            .header_name(hatt_id)
            .map(|n| n.into_owned())
            .unwrap_or_default();
        if let Some((char_part, char_att)) =
            find_matching_character_attachment(ctx, &character, &acc_id, &att_name)
        {
            let c0 = read_cframe_or_identity(ctx, hatt_id, "CFrame");
            let c1 = read_cframe_or_identity(ctx, &char_att, "CFrame");
            link = Some((char_part, c0, c1));
        }
    }
    if link.is_none() {
        let head_id = world::children(ctx, &character).into_iter().find(|cid| {
            let live_head = {
                let w = ctx.borrow();
                w.nodes.is_live(cid) && w.nodes.name_matches(cid, "Head")
            };
            live_head && is_basepart(ctx, cid)
        });
        if let Some(head_id) = head_id {
            let c0 = read_cframe_or_identity(ctx, &acc_id, "AttachmentPoint");
            let c1 = CFrameValue::new([0.0, 0.5, 0.0], [1.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 1.0]);
            link = Some((head_id, c0, c1));
        }
    }
    if let Some((target_part, c0, c1)) = link {
        let existing_weld = world::children(ctx, &handle_id).into_iter().find(|cid| {
            let is_named = {
                let w = ctx.borrow();
                w.nodes.is_live(cid) && w.nodes.name_matches(cid, "AccessoryWeld")
            };
            is_named && world::is_a(ctx, cid, "Weld")
        });
        let weld_id = match existing_weld {
            Some(wid) => wid,
            None => {
                let wv = world::create_instance(lua, ctx, "Weld", None)?;
                world::instance_id(&wv).ok_or_else(|| err("failed to create AccessoryWeld"))?
            }
        };
        world::set_property(lua, ctx, &weld_id, "Name", json!("AccessoryWeld"))?;
        world::set_property(lua, ctx, &weld_id, "C0", encode_frame(&c0))?;
        world::set_property(lua, ctx, &weld_id, "C1", encode_frame(&c1))?;
        world::set_property(lua, ctx, &weld_id, "Part0", json!({"$ref": handle_id}))?;
        world::set_property(lua, ctx, &weld_id, "Part1", json!({"$ref": target_part}))?;
        if ctx.borrow().nodes.live_parent(&weld_id).as_deref() != Some(handle_id.as_str()) {
            world::set_property(lua, ctx, &weld_id, "Parent", json!({"$ref": handle_id}))?;
        }
        if let Ok(target_raw) = world::get_property(ctx, &target_part, "CFrame") {
            if let Ok(target_cf) = cframe_from_json_lenient(&target_raw) {
                let aligned = compose(&compose(&target_cf, &c1), &inverse(&c0));
                let _ = store_frame(lua, ctx, &handle_id, aligned);
            }
        }
        super::joint_graph::invalidate_cache(ctx);
        world::refresh_derived_properties(lua)?;
    }
    Ok(MultiValue::new())
}

fn read_part_size(ctx: &WorldRef, id: &str) -> mlua::Result<[f64; 3]> {
    let raw = match world::get_property(ctx, id, "Size") {
        Ok(v) => v,
        Err(_) => {
            let cls = ctx
                .borrow()
                .nodes
                .class_name(id)
                .unwrap_or("Part")
                .to_owned();
            world::constructor_default(&cls, "Size")?.0
        }
    };
    let arr = raw
        .get("$vector3")
        .and_then(Json::as_array)
        .filter(|a| a.len() == 3)
        .ok_or_else(|| err("BasePart Size is unavailable"))?;
    let mut out = [0.0; 3];
    for (dst, src) in out.iter_mut().zip(arr) {
        *dst = src
            .as_f64()
            .filter(|v| v.is_finite() && *v >= 0.0)
            .ok_or_else(|| err("BasePart Size is invalid"))?;
    }
    Ok(out)
}

fn basepart_resize(
    lua: &Lua,
    ctx: &WorldRef,
    id: &str,
    args: MultiValue,
) -> mlua::Result<MultiValue> {
    if !is_basepart(ctx, id) || !ctx.borrow().nodes.is_live(id) {
        return Err(err("Resize requires a live BasePart"));
    }
    let args_vec: Vec<Value> = args.into_iter().collect();
    if args_vec.len() != 2 {
        return Err(err("Resize expects a NormalId EnumItem and deltaAmount number"));
    }
    let Value::UserData(ref normal_item) = args_vec[0] else {
        return Err(err("Resize argument 1 must be an Enum.NormalId item"));
    };
    if !super::enums::enum_item_matches(normal_item, "NormalId")? {
        return Err(err("Resize argument 1 must be an Enum.NormalId item"));
    }
    let face = super::enums::enum_item_value(normal_item)?;
    if !(0..6).contains(&face) {
        return Err(err("invalid Enum.NormalId item"));
    }
    let delta = match args_vec[1] {
        Value::Number(n) => n,
        Value::Integer(n) => n as f64,
        _ => return Err(err("Resize deltaAmount must be a number")),
    };
    if !delta.is_finite() || delta.abs() > 1.0e6 {
        return Err(err("Resize deltaAmount must be finite and bounded"));
    }
    let mut size = read_part_size(ctx, id)?;
    let axis = (face % 3) as usize;
    let sign = if face < 3 { 1.0 } else { -1.0 };
    let next_len = size[axis] + delta;
    if !next_len.is_finite() || next_len < 0.05 - 1e-5 || next_len > 1.0e6 {
        return Ok(MultiValue::from_vec(vec![Value::Boolean(false)]));
    }
    let mut cf = cframe_from_json_lenient(&property(ctx, id, "CFrame")?)?;
    let world_axis = [
        cf.rotation[axis],
        cf.rotation[3 + axis],
        cf.rotation[6 + axis],
    ];
    for i in 0..3 {
        cf.position[i] += 0.5 * delta * sign * world_axis[i];
    }
    size[axis] = next_len.max(0.05);
    set_cframe(lua, ctx, id, Value::UserData(lua.create_userdata(cf)?))?;
    world::set_property(lua, ctx, id, "Size", json!({"$vector3": size}))?;
    Ok(MultiValue::from_vec(vec![Value::Boolean(true)]))
}

/// Installs local Humanoid movement, Model movement, transform writes, and
/// Workspace.Gravity / BasePart.Anchored property behavior.
pub fn install(lua: &Lua, ctx: &WorldRef) -> mlua::Result<()> {
    if lua.app_data_ref::<IntentSequence>().is_none() {
        lua.set_app_data(IntentSequence(Cell::new(0),Cell::new(256),Rc::new(Cell::new(0))));
        move_to_target::install(lua);
    }
    if lua.app_data_ref::<ToolEquipState>().is_none() {
        lua.set_app_data(ToolEquipState::default());
    }
    seed_equipped_tools(lua, ctx);
    world::register_method(ctx, "Humanoid", "Move", humanoid_move);
    world::register_method(ctx, "Humanoid", "MoveTo", humanoid_move_to);
    world::register_method(ctx, "Humanoid", "EquipTool", humanoid_equip_tool);
    world::register_method(ctx, "Humanoid", "UnequipTools", humanoid_unequip_tools);
    world::register_method(ctx, "Humanoid", "GetAccessories", humanoid_get_accessories);
    world::register_method(ctx, "Humanoid", "AddAccessory", humanoid_add_accessory);
    world::register_method(ctx, "Humanoid", "RemoveAccessories", humanoid_remove_accessories);
    world::register_method(ctx, "Tool", "Activate", tool_activate);
    world::register_method(ctx, "Tool", "Deactivate", tool_deactivate);
    for key in [
        "Grip",
        "GripPos",
        "GripRight",
        "GripUp",
        "GripForward",
        "Enabled",
        "CanBeDropped",
        "RequiresHandle",
        "ManualActivationOnly",
        "ToolTip",
    ] {
        world::register_class_keyed_getter(ctx, "Tool", key, get_tool_property);
        world::register_keyed_setter(ctx, key, set_tool_property);
    }
    if !ctx.borrow().methods.contains_key(&("Player", "GetMouse")) {
        world::register_method(ctx, "Player", "GetMouse", player_get_mouse_fallback);
    }
    if !ctx.borrow().keyed_getters.contains_key("LocalPlayer") {
        world::register_class_keyed_getter(ctx, "Players", "LocalPlayer", |lua, ctx, _id, _key| {
            match local_player_id(ctx) {
                Some(lp) => world::instance(lua, ctx, &lp).map(Some),
                None => Ok(Some(Value::Nil)),
            }
        });
    }
    world::register_method(ctx, "BasePart", "Resize", basepart_resize);
    super::joint_graph::install(ctx);
    world::register_setter(ctx, "WalkSpeed", humanoid_walk_speed::set);
    world::register_setter(ctx, "WalkToPoint", humanoid_walk_target::point);
    world::register_setter(ctx, "WalkToPart", humanoid_walk_target::target_part);
    humanoid_move_observation::install(ctx);
    world::register_method(ctx, "Humanoid", "GetState", humanoid_get_state);
    world::register_method(
        ctx,
        "Humanoid",
        "GetStateEnabled",
        humanoid_get_state_enabled,
    );
    world::register_method(ctx, "Humanoid", "ChangeState", humanoid_change_state);
    world::register_method(
        ctx,
        "Humanoid",
        "SetStateEnabled",
        humanoid_set_state_enabled,
    );
    world::register_method(ctx, "Player", "Move", humanoid_move);
    pivots::install(ctx);
    pivots::joint_poses::install(lua, ctx)?;
    world::register_setter(ctx, "Anchored", set_anchored);
    world::register_setter(ctx, "CFrame", set_cframe);
    world::register_setter(ctx, "Position", set_position);
    world::register_setter(ctx, "Orientation", set_orientation);
    world::register_setter(ctx, "Rotation", set_rotation);
    super::humanoid_health::install(ctx);
    world::register_setter(ctx, "Jump", set_humanoid_jump);
    world::register_setter(ctx, "Sit", |lua, ctx, id, value| {
        set_humanoid_pose_bool(lua, ctx, id, "Sit", value)
    });
    world::register_setter(ctx, "PlatformStand", |lua, ctx, id, value| {
        set_humanoid_pose_bool(lua, ctx, id, "PlatformStand", value)
    });
    world::register_keyed_getter(ctx, "Sit", get_humanoid_pose_bool);
    world::register_keyed_getter(ctx, "PlatformStand", get_humanoid_pose_bool);
    world::register_class_keyed_getter(ctx, "Humanoid", "FloorMaterial", get_humanoid_floor_material);
    for key in ["StateChanged","Jumping","FreeFalling","Running","FallingDown","GettingUp","Ragdoll","PlatformStanding","Strafing","StateEnabledChanged","MoveToFinished"] {
        world::register_keyed_getter(ctx,key,get_humanoid_state_signal);
    }
    world::register_setter(ctx, "AssemblyLinearVelocity", character_velocity::set);
    character_velocity::install(lua, ctx);
    world::register_setter(ctx, "Gravity", set_gravity);
    world::register_getter(ctx, "Gravity", get_gravity);
    // Script settings reach detached prediction through ordered commands.
    let _ = lua;
    Ok(())
}

/// Applies an engine pose command using the existing C++-compatible shape.
/// Returns the normal status JSON so the session layer can report stale IDs.
pub fn apply_engine_poses(ctx: &WorldRef, batch: &Json) -> Result<Json, String> {
    let invalid = || "invalid engine pose batch".to_owned();
    if batch.as_object().is_none_or(|o| {
        o.len() != 3
            || !o.contains_key("character_id")
            || !o.contains_key("root_id")
            || !o.contains_key("frames")
    }) {
        return Err(invalid());
    }
    let character = batch["character_id"].as_str().ok_or_else(invalid)?;
    let root = batch["root_id"].as_str().ok_or_else(invalid)?;
    let frames = batch["frames"].as_array().ok_or_else(invalid)?;
    if character.is_empty() || root.is_empty() || frames.is_empty() || frames.len() > 32 {
        return Err("engine pose batch exceeds limits".into());
    }
    let local_player = ctx
        .borrow()
        .snapshot
        .get("local_player")
        .and_then(Json::as_str)
        .map(str::to_owned);
    let Some(local_player) = local_player else {
        return Ok(json!({"status":"stale_character","frames_applied":0}));
    };
    if world::get_property(ctx, &local_player, "Character")
        .ok()
        .and_then(|v| v.get("$ref").and_then(Json::as_str).map(str::to_owned))
        .as_deref()
        != Some(character)
    {
        return Ok(json!({"status":"stale_character","frames_applied":0}));
    }
    if class(ctx, character).map_err(|e| e.to_string())? != "Model" {
        return Err("engine pose Character is unavailable".into());
    }
    let root_node = ctx.borrow().nodes.get(root).cloned();
    let primary = world::get_property(ctx, character, "PrimaryPart")
        .ok()
        .and_then(|v| v.get("$ref").and_then(Json::as_str).map(str::to_owned));
    let char_root = character_velocity::character_root_of_model(ctx, character);
    if root_node.as_ref().is_none_or(|n| {
        n.destroyed
            || (!matches!(n.name.as_str(), "HumanoidRootPart" | "Torso" | "UpperTorso")
                && primary.as_deref() != Some(root)
                && char_root.as_deref() != Some(root))
            || !is_basepart(ctx, root)
            || !is_descendant_by_parent(ctx, root, character)
    }) {
        return Err("engine pose root is not HumanoidRootPart or Model.PrimaryPart".into());
    }
    let mut seen = std::collections::HashSet::new();
    let mut writes = Vec::new();
    let mut root_included = false;
    for frame in frames {
        let id = frame.get("id").and_then(Json::as_str).ok_or_else(invalid)?;
        let cf = frame.get("cframe").ok_or_else(invalid)?;
        if id.is_empty() || !seen.insert(id.to_owned()) {
            return Err("duplicate or empty engine pose part id".into());
        }
        if frame.as_object().is_none_or(|o| o.len() != 2) {
            return Err(invalid());
        }
        let decoded = cframe_from_json_lenient(cf).map_err(|e| e.to_string())?;
        let node = ctx
            .borrow()
            .nodes
            .get(id)
            .cloned()
            .ok_or_else(|| "engine pose frame target is unavailable".to_owned())?;
        if node.destroyed || !is_descendant_by_parent(ctx, id, character) || !is_basepart(ctx, id) {
            return Err("engine pose frame target is not a live Character BasePart".into());
        }
        root_included |= id == root;
        writes.push((id.to_owned(), decoded));
    }
    if !root_included {
        return Err("engine pose batch is missing its root frame".into());
    }
    // Validate the entire batch before committing any part.
    for (id, frame) in &writes {
        for (key, value) in part_fields(frame) {
            world::set_engine_property(ctx, id, key, value, None).map_err(|e| e.to_string())?;
        }
    }
    Ok(json!({"status":"applied","frames_applied":writes.len()}))
}

/// Session-facing variant that forwards physics observations to Actor VMs.
pub fn apply_engine_poses_with_lua(lua: &Lua, ctx: &WorldRef, batch: &Json) -> mlua::Result<Json> {
    pose_events::apply(lua, ctx, batch, pose_events::POSE_KEYS, None, || apply_engine_poses(ctx, batch))
}
fn is_descendant_by_parent(ctx: &WorldRef, id: &str, ancestor: &str) -> bool {
    let world = ctx.borrow();
    let mut current = world.nodes.live_parent(id);
    let mut hops = 0;
    while let Some(value) = current {
        if value == ancestor {
            return true;
        }
        current = world.nodes.live_parent(&value);
        hops += 1;
        if hops > 100_000 {
            return false;
        }
    }
    false
}

/// Accepts owned-part feedback only when its captured source revision remains current.
/// This is intentionally local-only and never updates received properties.
pub fn apply_engine_owned_parts(ctx: &WorldRef, batch: &Json, scope: u32) -> Result<Json, String> {
    if batch.as_object().is_none_or(|m| {
        m.len() != 3
            || !m.contains_key("scope")
            || !m.contains_key("source_revision")
            || !m.contains_key("frames")
    }) || scope == 0
        || scope == u32::MAX
        || batch.get("scope").and_then(Json::as_u64) != Some(scope as u64)
    {
        return Ok(json!({"status":"stale_authority","frames_applied":0}));
    }
    let revision = batch
        .get("source_revision")
        .and_then(Json::as_u64)
        .ok_or("owned-part source_revision is missing")?;
    let frames = batch
        .get("frames")
        .and_then(Json::as_array)
        .ok_or("owned-part frames are missing")?;
    if revision > 9_007_199_254_740_991
        || revision > ctx.borrow().sequence
        || frames.is_empty()
        || frames.len() > 32
    {
        return Ok(json!({"status":"stale_authority","frames_applied":0}));
    }
    let mut seen = std::collections::HashSet::new();
    let mut staged = Vec::new();
    for frame in frames {
        if frame.as_object().is_none_or(|m| {
            m.len() != 4
                || !m.contains_key("id")
                || !m.contains_key("cframe")
                || !m.contains_key("linear_velocity")
                || !m.contains_key("angular_velocity")
        }) {
            return Err("invalid owned-part engine frame".into());
        }
        let id = frame
            .get("id")
            .and_then(Json::as_str)
            .ok_or("owned-part frame id is missing")?;
        if id.is_empty() || id.len() > 256 || !seen.insert(id.to_owned()) {
            return Err("duplicate owned-part engine id".into());
        }
        let decoded = cframe_from_json(frame.get("cframe").ok_or("owned-part CFrame is missing")?)
            .map_err(|e| e.to_string())?;
        if frame["cframe"].as_object().is_none_or(|m| m.len() != 1)
            || frame["cframe"]["$cframe"].as_object().is_none_or(|m| {
                m.len() != 2 || !m.contains_key("position") || !m.contains_key("rotation")
            })
        {
            return Err("owned-part engine requires canonical CFrame".into());
        }
        let linear = frame
            .get("linear_velocity")
            .ok_or("owned-part linear velocity is missing")?;
        let angular = frame
            .get("angular_velocity")
            .ok_or("owned-part angular velocity is missing")?;
        for v in [linear, angular] {
            let a = v.as_array().ok_or("owned-part velocity must be an array")?;
            if a.len() != 3
                || a.iter()
                    .any(|n| n.as_f64().is_none_or(|x| !x.is_finite() || x.abs() >= 1e9))
            {
                return Err("invalid owned-part velocity".into());
            }
        }
        for key in [
            "CFrame",
            "ReplicationPV",
            "Parent",
            "NetworkOwnerV3",
            "Anchored",
            "PhysicsRepRootPart",
            "PhysicsRepRootRef",
        ] {
            if world::get_property_revision(ctx, id, key).is_some_and(|v| v > revision) {
                return Ok(json!({"status":"stale_authority","frames_applied":0}));
            }
        }
        let world = ctx.borrow();
        let node = world
            .nodes
            .get(id)
            .ok_or("owned-part target is unavailable")?;
        if node.destroyed || !node.server_owned || node.class_name != "Part" {
            return Ok(json!({"status":"stale_authority","frames_applied":0}));
        }
        // Authority fields can live in a shared received record. Read them
        // through the same overlay/projection path as ordinary world queries.
        if world::node_property(node, "Anchored")
            .and_then(|v| v.as_bool())
            == Some(true)
        {
            return Ok(json!({"status":"stale_authority","frames_applied":0}));
        }
        for key in ["PhysicsRepRootPart", "PhysicsRepRootRef"] {
            if let Some(value) = world::node_property(node, key) {
                if !value.is_null() && value.get("$ref").and_then(Json::as_str) != Some(id) {
                    return Ok(json!({"status":"stale_authority","frames_applied":0}));
                }
            }
        }
        if world::node_property(node, "NetworkOwnerV3")
            .and_then(|v| v.as_u64())
            != Some(scope as u64)
        {
            return Ok(json!({"status":"stale_authority","frames_applied":0}));
        }
        // The isolated body channel must never overwrite a character or a
        // body connected into a joint/constraint assembly.
        let mut cursor = Some(id.to_owned());
        let mut workspace_ancestor = false;
        let mut in_character = false;
        let mut hops = 0;
        while let Some(current) = cursor {
            let Some(ancestor) = world.nodes.get(&current) else {
                break;
            };
            if ancestor.class_name == "Workspace" {
                workspace_ancestor = true;
                break;
            }
            if world.nodes.class_ids("Player").iter().filter_map(|id| world.nodes.get(id)).any(|player| {
                world::node_property(player, "Character")
                    .is_some_and(|v| v.get("$ref").and_then(Json::as_str) == Some(current.as_str()))
            }) {
                in_character = true;
            }
            cursor = ancestor.parent.clone();
            hops += 1;
            if hops > 128 {
                break;
            }
        }
        if !workspace_ancestor || in_character {
            return Ok(json!({"status":"stale_authority","frames_applied":0}));
        }
        let connected = world.nodes.matching_class(|class| class.ends_with("Constraint") || class.starts_with("Body")
            || matches!(class, "Motor6D" | "Weld" | "ManualWeld" | "Snap" | "Glue" | "Rotate" | "RotateP" | "RotateV")).any(|other| {
            if other.destroyed {
                return false;
            }
            let part_ref = |key: &str| {
                world::node_property(other, key).and_then(|v| {
                    v.get("$ref").and_then(Json::as_str).map(str::to_owned)
                })
            };
            if matches!(
                other.class_name.as_str(),
                "WeldConstraint"
                    | "Motor6D"
                    | "Weld"
                    | "ManualWeld"
                    | "Snap"
                    | "Glue"
                    | "Rotate"
                    | "RotateP"
                    | "RotateV"
            ) && ["Part0", "Part1"]
                .iter()
                .any(|key| part_ref(key).as_deref() == Some(id))
            {
                return true;
            }
            if other.class_name.ends_with("Constraint")
                && ["Attachment0", "Attachment1"].iter().any(|key| {
                    part_ref(key)
                        .and_then(|a| world.nodes.parent(&a).flatten())
                        .as_deref()
                        == Some(id)
                })
            {
                return true;
            }
            other.class_name.starts_with("Body") && other.parent.as_deref() == Some(id)
        });
        if connected {
            return Ok(json!({"status":"stale_authority","frames_applied":0}));
        }
        staged.push((
            id.to_owned(),
            encode_frame(&decoded),
            json!({"$vector3":linear}),
            json!({"$vector3":angular}),
        ));
    }
    for (id, cf, linear, angular) in &staged {
        let decoded = cframe_from_json(cf).map_err(|e| e.to_string())?;
        for (key, value) in part_fields(&decoded) {
            world::set_engine_property(ctx, id, key, value, Some(revision))
                .map_err(|e| e.to_string())?;
        }
        world::set_engine_property(
            ctx,
            id,
            "AssemblyLinearVelocity",
            linear.clone(),
            Some(revision),
        )
        .map_err(|e| e.to_string())?;
        world::set_engine_property(
            ctx,
            id,
            "AssemblyAngularVelocity",
            angular.clone(),
            Some(revision),
        )
        .map_err(|e| e.to_string())?;
    }
    Ok(json!({"status":"applied","frames_applied":staged.len()}))
}

/// Session-facing owned-part adapter that preserves silent physics observations.
pub fn apply_engine_owned_parts_with_lua(
    lua: &Lua,
    ctx: &WorldRef,
    batch: &Json,
    scope: u32,
) -> mlua::Result<Json> {
    pose_events::apply(lua, ctx, batch, pose_events::BODY_KEYS, batch["source_revision"].as_u64(),
        || apply_engine_owned_parts(ctx, batch, scope))
}

#[path = "engine_pose_events.rs"]
mod pose_events;

#[path = "humanoid_feedback.rs"]
mod feedback;
pub use feedback::apply as apply_physics_feedback;

#[cfg(test)]
#[path = "movement_tests.rs"]
mod tests;

#[cfg(test)]
mod wave9_teleport_mover_tests {
    use super::*;
    use crate::rust_host::{cframe, enums, numeric, signals, world::World};
    use std::cell::RefCell;

    const VALID_WIRE_SELECTORS: [u64; 24] = [
        2, 3, 5, 6, 7, 9, 10, 12, 13, 14, 16, 17, 20, 21, 23, 24, 25, 27, 28, 30, 31, 32, 34, 35,
    ];

    fn rich_runtime() -> (Lua, WorldRef) {
        let snapshot = json!({
            "version": 1,
            "sequence": 10,
            "local_player": "lp",
            "services": {"Workspace": "ws", "Players": "players"},
            "nodes": [
                {"id": "game", "class_name": "DataModel", "name": "game"},
                {"id": "ws", "class_name": "Workspace", "name": "Workspace", "parent": "game", "properties": {"Gravity": 196.2}},
                {"id": "players", "class_name": "Players", "name": "Players", "parent": "game"},
                {"id": "lp", "class_name": "Player", "name": "LocalPlayer", "parent": "players", "properties": {"Character": {"$ref": "lchar"}}},
                {"id": "bp", "class_name": "Backpack", "name": "Backpack", "parent": "lp"},
                {"id": "lchar", "class_name": "Model", "name": "LocalChar", "parent": "ws", "properties": {"PrimaryPart": null}},
                {"id": "lhum", "class_name": "Humanoid", "name": "Humanoid", "parent": "lchar", "properties": {"Health": 100, "MaxHealth": 100}},
                {"id": "lhrp", "class_name": "Part", "name": "HumanoidRootPart", "parent": "lchar", "properties": {
                    "Anchored": false,
                    "Size": {"$vector3": [2, 2, 1]},
                    "PivotOffset": {"$cframe": {"position": [0, 0, 0], "rotation_id": 2}},
                    "CFrame": {"$cframe": {"position": [0, 5, 0], "rotation_id": 17, "packed_rotation": null}},
                    "AssemblyLinearVelocity": {"$vector3": [0, 0, 0]},
                    "AssemblyAngularVelocity": {"$vector3": [0, 0, 0]}
                }},
                {"id": "ltorso", "class_name": "Part", "name": "UpperTorso", "parent": "lchar", "properties": {
                    "Anchored": false,
                    "CFrame": {"$cframe": {"position": [0, 6, 0], "rotation_id": 17, "packed_rotation": null}}
                }},
                {"id": "lrootj", "class_name": "Motor6D", "name": "Root", "parent": "ltorso", "properties": {
                    "Enabled": true,
                    "Part0": {"$ref": "lhrp"},
                    "Part1": {"$ref": "ltorso"},
                    "C0": {"$cframe": {"position": [0, 1, 0], "rotation_id": 2}},
                    "C1": {"$cframe": {"position": [0, 0, 0], "rotation_id": 2}}
                }},
                {"id": "op", "class_name": "Player", "name": "OtherPlayer", "parent": "players", "properties": {"Character": {"$ref": "ochar"}}},
                {"id": "ochar", "class_name": "Model", "name": "OtherChar", "parent": "ws", "properties": {"PrimaryPart": null}},
                {"id": "ohum", "class_name": "Humanoid", "name": "Humanoid", "parent": "ochar", "properties": {"Health": 100, "MaxHealth": 100}},
                {"id": "ohrp", "class_name": "Part", "name": "HumanoidRootPart", "parent": "ochar", "properties": {
                    "Anchored": false,
                    "Size": {"$vector3": [2, 2, 1]},
                    "PivotOffset": {"$cframe": {"position": [0, 0, 0], "rotation_id": 2}},
                    "CFrame": {"$cframe": {"position": [50, 5, 50], "rotation_id": 5, "packed_rotation": null}}
                }},
                {"id": "ohead", "class_name": "Part", "name": "Head", "parent": "ochar", "properties": {
                    "Anchored": false,
                    "CFrame": {"$cframe": {"position": [50, 7, 50], "rotation_id": 5, "packed_rotation": null}}
                }},
                {"id": "ohat", "class_name": "Part", "name": "Handle", "parent": "ochar", "properties": {
                    "Anchored": false,
                    "CFrame": {"$cframe": {"position": [50, 8, 50], "rotation_id": 5, "packed_rotation": null}}
                }}
            ]
        });
        let world = Rc::new(RefCell::new(World::from_snapshot(&snapshot, None).unwrap()));
        let lua = Lua::new();
        signals::install(&lua, &world).unwrap();
        world::install(&lua, &world).unwrap();
        numeric::install(&lua).unwrap();
        enums::install(&lua).unwrap();
        cframe::install(&lua).unwrap();
        install(&lua, &world).unwrap();
        (lua, world)
    }

    #[test]
    fn all_24_wire_rotation_selectors_and_packed_quaternions_decode_orthonormally() {
        for selector in VALID_WIRE_SELECTORS {
            let cf = cframe_from_json(&json!({
                "$cframe": {"position": [1.0, 2.0, 3.0], "rotation_id": selector, "packed_rotation": null}
            }))
            .unwrap();
            assert!(crate::physics_sender::validate_rotation(cf.rotation));
        }
        // Collinear selector 1 (+X, +X) is rejected
        assert!(cframe_from_json(&json!({
            "$cframe": {"position": [0.0, 0.0, 0.0], "rotation_id": 1, "packed_rotation": null}
        }))
        .is_err());

        // rotation_id == 0 packed 6-byte quaternion
        let packed = crate::physics_sender::encode_rotation([
            0.0, 0.0, 1.0,
            0.0, 1.0, 0.0,
            -1.0, 0.0, 0.0,
        ])
        .unwrap();
        let hex: String = packed.iter().map(|b| format!("{b:02x}")).collect();
        let decoded = cframe_from_json(&json!({
            "$cframe": {"position": [4.0, 5.0, 6.0], "rotation_id": 0, "packed_rotation": hex}
        }))
        .unwrap();
        assert!(crate::physics_sender::validate_rotation(decoded.rotation));
        assert!((decoded.rotation[2] - 1.0).abs() < 2e-4);
        assert!((decoded.rotation[6] + 1.0).abs() < 2e-4);
    }

    #[test]
    fn hrp_position_rotated_shorthands_drift_and_bring_other_player_work_seamlessly() {
        let (lua, world) = rich_runtime();

        // 1. Setting Position on streamed HRP (whose Motor6D limb lacks Massless and whose CFrame uses rotation_id 17)
        // succeeds and queues PivotTo!
        lua.load(
            r#"
            local Players = game:GetService("Players")
            local lp = Players.LocalPlayer
            local hrp = lp.Character.HumanoidRootPart
            hrp.Position = Vector3.new(100, 50, -25)
            assert(hrp.Position == Vector3.new(100, 50, -25))
            "#,
        )
        .exec()
        .unwrap();
        {
            let w = world.borrow();
            let intents = w.effects["movement_intents"].as_array().unwrap();
            assert_eq!(intents.len(), 1);
            assert_eq!(intents[0]["kind"], "PivotTo");
            assert_eq!(intents[0]["cframe"]["$cframe"]["position"], json!([100.0, 50.0, -25.0]));
        }
        world.borrow_mut().effects.remove("movement_intents");

        // 2. Slightly drifted f32 CFrame (5e-4 drift) re-orthonormalizes cleanly and passes physics_sender validation
        lua.load(
            r#"
            local hrp = game:GetService("Players").LocalPlayer.Character.HumanoidRootPart
            hrp.CFrame = CFrame.new(10, 20, 30, 1.0004, 0.0003, 0, 0, 0.9997, 0, 0, 0, 1.0002)
            -- Genuinely invalid non-orthonormal / reflection still fail
            assert(not pcall(function() hrp.CFrame = CFrame.new(0, 0, 0, 2, 0, 0, 0, 1, 0, 0, 0, 1) end))
            assert(not pcall(function() hrp.CFrame = CFrame.new(0, 0, 0, -1, 0, 0, 0, 1, 0, 0, 0, 1) end))
            "#,
        )
        .exec()
        .unwrap();
        {
            let w = world.borrow();
            let intents = w.effects["movement_intents"].as_array().unwrap();
            assert_eq!(intents.len(), 1);
            let rot = intents[0]["cframe"]["$cframe"]["rotation"].as_array().unwrap();
            let mat: [f64; 9] = std::array::from_fn(|i| rot[i].as_f64().unwrap());
            assert!(crate::physics_sender::validate_rotation(mat));
        }
        world.borrow_mut().effects.remove("movement_intents");

        // 3. LocalPlayer.Character:MoveTo queues PivotTo, and bringing OtherPlayer.Character (with missing-Size Handle!)
        // via PivotTo, MoveTo, and HumanoidRootPart.CFrame moves the whole target character!
        lua.load(
            r#"
            local Players = game:GetService("Players")
            local myChar = Players.LocalPlayer.Character
            local otherChar = Players.OtherPlayer.Character
            myChar:MoveTo(Vector3.new(12, 8, -4))
            assert(myChar.HumanoidRootPart.Position == Vector3.new(12, 8, -4))

            -- Bring via PivotTo
            otherChar:PivotTo(myChar.HumanoidRootPart.CFrame * CFrame.new(0, 0, -4))
            assert((otherChar.HumanoidRootPart.Position - Vector3.new(12, 8, -8)).Magnitude < 1e-4)
            assert((otherChar.Head.Position - otherChar.HumanoidRootPart.Position).Magnitude < 5)

            -- Bring via MoveTo (skips Handle without Size cleanly!)
            otherChar:MoveTo(Vector3.new(30, 10, 30))
            assert(otherChar.HumanoidRootPart.Position == Vector3.new(30, 10, 30))

            -- Bring via HumanoidRootPart.CFrame = ... (moves unwelded remote character limbs together;
            -- rotation_id 5 = diag(1,-1,-1), so initial +2 world Y is -2 local Y -> Y = 13 when upright)
            otherChar.HumanoidRootPart.CFrame = CFrame.new(0, 15, 0)
            assert(otherChar.HumanoidRootPart.Position == Vector3.new(0, 15, 0))
            assert((otherChar.Head.Position - Vector3.new(0, 13, 0)).Magnitude < 1e-3)
            "#,
        )
        .exec()
        .unwrap();
        {
            let w = world.borrow();
            let intents = w.effects["movement_intents"].as_array().unwrap();
            assert_eq!(intents.len(), 1);
            assert_eq!(intents[0]["kind"], "PivotTo");
            assert_eq!(intents[0]["instance_id"], "lchar");
        }
    }

    #[test]
    fn r6_torso_character_body_movers_and_humanoid_tools_and_floor_material_work() {
        let snapshot = json!({
            "version": 1,
            "sequence": 1,
            "local_player": "lp",
            "services": {"Workspace": "ws", "Players": "players"},
            "nodes": [
                {"id": "game", "class_name": "DataModel", "name": "game"},
                {"id": "ws", "class_name": "Workspace", "name": "Workspace", "parent": "game", "properties": {"Gravity": 196.2}},
                {"id": "players", "class_name": "Players", "name": "Players", "parent": "game"},
                {"id": "lp", "class_name": "Player", "name": "LocalPlayer", "parent": "players", "properties": {"Character": {"$ref": "r6"}}},
                {"id": "bp", "class_name": "Backpack", "name": "Backpack", "parent": "lp"},
                {"id": "r6", "class_name": "Model", "name": "R6Char", "parent": "ws", "properties": {"PrimaryPart": null}},
                {"id": "hum", "class_name": "Humanoid", "name": "Humanoid", "parent": "r6", "properties": {"Health": 100, "MaxHealth": 100}},
                {"id": "torso", "class_name": "Part", "name": "Torso", "parent": "r6", "properties": {
                    "Anchored": false,
                    "Size": {"$vector3": [2, 2, 1]},
                    "PivotOffset": {"$cframe": {"position": [0, 0, 0], "rotation_id": 2}},
                    "CFrame": {"$cframe": {"position": [0, 4, 0], "rotation_id": 2}}
                }}
            ]
        });
        let world = Rc::new(RefCell::new(World::from_snapshot(&snapshot, None).unwrap()));
        let lua = Lua::new();
        signals::install(&lua, &world).unwrap();
        world::install(&lua, &world).unwrap();
        numeric::install(&lua).unwrap();
        enums::install(&lua).unwrap();
        cframe::install(&lua).unwrap();
        install(&lua, &world).unwrap();

        // R6 PivotTo & MoveTo queue PivotTo using Torso fallback
        lua.load(
            r#"
            local lp = game:GetService("Players").LocalPlayer
            local char = lp.Character
            char:PivotTo(CFrame.new(5, 10, 15))
            assert(char.Torso.Position == Vector3.new(5, 10, 15))
            "#,
        )
        .exec()
        .unwrap();
        assert_eq!(world.borrow().effects["movement_intents"][0]["root_id"], "torso");
        world.borrow_mut().effects.remove("movement_intents");

        // BodyVelocity & LinearVelocity fly intents (including math.huge MaxForce & Destroy cleanup)
        lua.load(
            r#"
            local torso = game:GetService("Players").LocalPlayer.Character.Torso
            local bv = Instance.new("BodyVelocity")
            bv.MaxForce = Vector3.new(math.huge, math.huge, math.huge)
            bv.Velocity = Vector3.new(10, 25, -5)
            bv.Parent = torso
            bv.Velocity = Vector3.zero -- mid-air hover keeps mover active with [0,0,0]
            bv:Destroy()

            local att = Instance.new("Attachment", torso)
            local lv = Instance.new("LinearVelocity")
            lv.Attachment0 = att
            lv.MaxForce = 1e8
            lv.VectorVelocity = Vector3.new(0, 40, 0)
            lv.Parent = torso
            lv.Enabled = false
            "#,
        )
        .exec()
        .unwrap();
        {
            let w = world.borrow();
            let intents = w.effects["movement_intents"].as_array().unwrap();
            assert_eq!(intents.len(), 5);
            assert_eq!(intents[0]["kind"], "BodyMoverVelocity");
            assert_eq!(intents[0]["velocity"], json!([10.0, 25.0, -5.0]));
            assert_eq!(intents[1]["velocity"], json!([0.0, 0.0, 0.0]));
            assert_eq!(intents[2]["velocity"], Json::Null);
            assert_eq!(intents[3]["velocity"], json!([0.0, 40.0, 0.0]));
            assert_eq!(intents[4]["velocity"], Json::Null);
        }

        // Humanoid EquipTool, UnequipTools, TakeDamage (with ForceField), and FloorMaterial
        lua.load(
            r#"
            local lp = game:GetService("Players").LocalPlayer
            local char = lp.Character
            local hum = char.Humanoid

            assert(hum.FloorMaterial == Enum.Material.Plastic)
            hum:ChangeState(Enum.HumanoidStateType.Flying)
            assert(hum.FloorMaterial == Enum.Material.Air)
            hum:ChangeState(Enum.HumanoidStateType.Running)
            assert(hum.FloorMaterial == Enum.Material.Plastic)

            local sword = Instance.new("Tool", lp.Backpack)
            sword.Name = "Sword"
            hum:EquipTool(sword)
            assert(sword.Parent == char)
            hum:UnequipTools()
            assert(sword.Parent == lp.Backpack)

            local ff = Instance.new("ForceField", char)
            hum:TakeDamage(35)
            assert(hum.Health == 100)
            ff:Destroy()
            hum:TakeDamage(35)
            assert(hum.Health == 65)
            "#,
        )
        .exec()
        .unwrap();
    }
}
