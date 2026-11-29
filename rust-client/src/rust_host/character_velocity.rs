//! Forward current local-character root velocity and body-mover edits to the prediction owner.
use super::*;
use std::{cell::RefCell, collections::HashMap};

pub(super) fn local_root(ctx: &WorldRef) -> Option<(String, String, String)> {
    find_root(ctx, None)
}

pub(super) fn character_root_of_model(ctx: &WorldRef, character: &str) -> Option<String> {
    let children = world::children(ctx, character);
    let root = children
        .iter()
        .find(|child| world::is_a(ctx, child, "Humanoid"))
        .and_then(|humanoid| property(ctx, humanoid, "RootPart").ok())
        .and_then(|value| value["$ref"].as_str().map(str::to_owned))
        .or_else(|| {
            property(ctx, character, "PrimaryPart")
                .ok()
                .and_then(|v| v["$ref"].as_str().map(str::to_owned))
        })
        .or_else(|| {
            for candidate_name in ["HumanoidRootPart", "Torso", "UpperTorso"] {
                if let Some(found) = children.iter().find(|child| {
                    is_basepart(ctx, child)
                        && ctx
                            .borrow()
                            .nodes
                            .header_name(child)
                            .is_some_and(|n| n.as_ref() == candidate_name)
                }) {
                    return Some(found.clone());
                }
            }
            None
        })?;
    (is_basepart(ctx, &root)
        && ctx.borrow().nodes.live_parent(&root).as_deref() == Some(character))
    .then_some(root)
}

fn find_root(ctx: &WorldRef, candidate: Option<&str>) -> Option<(String, String, String)> {
    let player = ctx
        .borrow()
        .snapshot
        .get("local_player")?
        .as_str()?
        .to_owned();
    let character = property(ctx, &player, "Character").ok()?["$ref"]
        .as_str()?
        .to_owned();
    if candidate
        .is_some_and(|id| ctx.borrow().nodes.live_parent(id).as_deref() != Some(&character))
    {
        return None;
    }
    let root = character_root_of_model(ctx, &character)?;
    Some((player, character, root))
}

pub(super) fn binding(ctx: &WorldRef, id: &str) -> Option<(String, String)> {
    let (player, character, root) = find_root(ctx, Some(id))?;
    (root == id).then_some((player, character))
}

/// If `id` is the root part of a non-local `Player.Character`, returns that `Character` Model ID.
pub(super) fn remote_character_for_root(ctx: &WorldRef, id: &str) -> Option<String> {
    let parent = ctx.borrow().nodes.live_parent(id)?;
    if !world::is_a(ctx, &parent, "Model") {
        return None;
    }
    let local_player = ctx
        .borrow()
        .snapshot
        .get("local_player")
        .and_then(Json::as_str)
        .map(str::to_owned);
    let is_remote_player_char = {
        let w = ctx.borrow();
        w.nodes.class_ids("Player").iter().any(|pid| {
            local_player.as_deref() != Some(pid.as_str())
                && w.nodes.is_live(pid)
                && w.nodes
                    .with_node(pid, |player_node| {
                        world::node_property(player_node, "Character")
                            .and_then(|v| v.get("$ref").and_then(Json::as_str).map(str::to_owned))
                    })
                    .flatten()
                    .as_deref()
                    == Some(parent.as_str())
        })
    };
    if !is_remote_player_char {
        return None;
    }
    (character_root_of_model(ctx, &parent).as_deref() == Some(id)).then_some(parent)
}

pub(super) fn set_vec(
    lua: &Lua,
    ctx: &WorldRef,
    id: &str,
    velocity: [f64; 3],
) -> mlua::Result<()> {
    let target = binding(ctx, id);
    if target.is_some() {
        validate_intent_queue(lua, ctx)?;
    }
    world::set_property(
        lua,
        ctx,
        id,
        "AssemblyLinearVelocity",
        json!({"$vector3":velocity}),
    )?;
    if let Some((player, character)) = target {
        queue_intent(
            lua,
            ctx,
            json!({
                "kind": "AssemblyLinearVelocity",
                "instance_id": id,
                "root_id": id,
                "player_id": player,
                "character_id": character,
                "vector": velocity,
            }),
        )?;
    }
    Ok(())
}

pub(super) fn set(lua: &Lua, ctx: &WorldRef, id: &str, value: Value) -> mlua::Result<bool> {
    if !is_basepart(ctx, id) {
        return Ok(false);
    }
    let velocity = vector(&value, "AssemblyLinearVelocity")?;
    set_vec(lua, ctx, id, velocity)?;
    Ok(true)
}

#[derive(Clone, Default)]
struct MoverState(Rc<RefCell<HashMap<usize, (String, Option<[f64; 3]>)>>>);

fn json_positive_scalar(v: &Json) -> bool {
    if let Some(n) = v.as_f64() {
        return n > 0.0;
    }
    v.get("$number").and_then(Json::as_str) == Some("inf")
}

fn json_positive_vec3(v: &Json) -> bool {
    let Some(arr) = v.get("$vector3").and_then(Json::as_array) else {
        return false;
    };
    arr.len() == 3 && arr.iter().any(json_positive_scalar)
}

fn json_finite_vec3(v: &Json) -> Option<[f64; 3]> {
    let arr = v.get("$vector3").and_then(Json::as_array)?;
    if arr.len() != 3 {
        return None;
    }
    let mut out = [0.0; 3];
    for (dst, item) in out.iter_mut().zip(arr) {
        let n = item.as_f64()?;
        if !n.is_finite() || n.abs() >= 1.0e9 {
            return None;
        }
        *dst = n;
    }
    Some(out)
}

fn json_finite_vec2(v: &Json) -> Option<[f64; 2]> {
    let arr = v.get("$vector2").and_then(Json::as_array)?;
    if arr.len() != 2 {
        return None;
    }
    let x = arr[0].as_f64().filter(|n| n.is_finite() && n.abs() < 1.0e9)?;
    let y = arr[1].as_f64().filter(|n| n.is_finite() && n.abs() < 1.0e9)?;
    Some([x, y])
}

fn part_belongs_to_character(ctx: &WorldRef, part_id: &str, character: &str, root: &str) -> bool {
    if part_id == root {
        return true;
    }
    is_basepart(ctx, part_id)
        && ctx.borrow().nodes.live_parent(part_id).as_deref() == Some(character)
}

fn active_character_mover_velocity(
    ctx: &WorldRef,
    character: &str,
    root: &str,
) -> Option<[f64; 3]> {
    let (bv_ids, lv_ids) = {
        let w = ctx.borrow();
        (
            w.nodes.class_ids("BodyVelocity").to_vec(),
            w.nodes.class_ids("LinearVelocity").to_vec(),
        )
    };

    // Check LinearVelocity constraints first (newest wins).
    // Like all Roblox constraints, LinearVelocity is inactive while Parent is nil.
    for id in lv_ids.iter().rev() {
        let lv_parent = {
            let w = ctx.borrow();
            if !w.nodes.is_live(id) {
                continue;
            }
            w.nodes.live_parent(id)
        };
        let Some(lv_parent) = lv_parent else {
            continue;
        };
        let enabled = world::get_property(ctx, id, "Enabled")
            .ok()
            .and_then(|v| v.as_bool())
            .unwrap_or(true);
        if !enabled {
            continue;
        }
        let attached_part = world::get_property(ctx, id, "Attachment0")
            .ok()
            .and_then(|v| v.get("$ref").and_then(Json::as_str).map(str::to_owned))
            .and_then(|att_id| {
                let w = ctx.borrow();
                w.nodes
                    .is_live(&att_id)
                    .then(|| w.nodes.live_parent(&att_id))
                    .flatten()
            })
            .or(Some(lv_parent));
        let Some(part_id) = attached_part else {
            continue;
        };
        if !part_belongs_to_character(ctx, &part_id, character, root) {
            continue;
        }
        let limits_enabled = world::get_property(ctx, id, "ForceLimitsEnabled")
            .ok()
            .and_then(|v| v.as_bool())
            .unwrap_or(true);
        if limits_enabled {
            let force_mode = world::get_property(ctx, id, "ForceLimitMode")
                .ok()
                .and_then(|v| {
                    v.get("$enum")
                        .and_then(|e| e.get("value"))
                        .unwrap_or(&v)
                        .as_i64()
                })
                .unwrap_or(0);
            let has_force = if force_mode == 1 {
                world::get_property(ctx, id, "MaxAxesForce")
                    .ok()
                    .is_some_and(|v| json_positive_vec3(&v))
            } else {
                world::get_property(ctx, id, "MaxForce")
                    .ok()
                    .is_some_and(|v| json_positive_scalar(&v))
            };
            if !has_force {
                continue;
            }
        }
        let mode = world::get_property(ctx, id, "VelocityConstraintMode")
            .ok()
            .and_then(|v| {
                v.get("$enum")
                    .and_then(|e| e.get("value"))
                    .unwrap_or(&v)
                    .as_i64()
            })
            .unwrap_or(2);
        let vel = match mode {
            0 => {
                let dir = world::get_property(ctx, id, "LineDirection")
                    .ok()
                    .and_then(|v| json_finite_vec3(&v))
                    .unwrap_or([1.0, 0.0, 0.0]);
                let speed = world::get_property(ctx, id, "LineVelocity")
                    .ok()
                    .and_then(|v| v.as_f64())
                    .filter(|n| n.is_finite() && n.abs() < 1.0e9)
                    .unwrap_or(0.0);
                let len = (dir[0] * dir[0] + dir[1] * dir[1] + dir[2] * dir[2]).sqrt();
                if len > 1e-12 {
                    Some([
                        dir[0] / len * speed,
                        dir[1] / len * speed,
                        dir[2] / len * speed,
                    ])
                } else {
                    Some([0.0; 3])
                }
            }
            1 => {
                let p = world::get_property(ctx, id, "PlaneVelocity")
                    .ok()
                    .and_then(|v| json_finite_vec2(&v))
                    .unwrap_or([0.0, 0.0]);
                let a0 = world::get_property(ctx, id, "PrimaryTangentAxis")
                    .ok()
                    .and_then(|v| json_finite_vec3(&v))
                    .unwrap_or([1.0, 0.0, 0.0]);
                let a1 = world::get_property(ctx, id, "SecondaryTangentAxis")
                    .ok()
                    .and_then(|v| json_finite_vec3(&v))
                    .unwrap_or([0.0, 1.0, 0.0]);
                Some([
                    a0[0] * p[0] + a1[0] * p[1],
                    a0[1] * p[0] + a1[1] * p[1],
                    a0[2] * p[0] + a1[2] * p[1],
                ])
            }
            _ => world::get_property(ctx, id, "VectorVelocity")
                .ok()
                .and_then(|v| json_finite_vec3(&v))
                .or(Some([0.0; 3])),
        };
        if let Some(vel) = vel {
            return Some(vel);
        }
    }

    // Check classic BodyVelocity movers (newest wins).
    for id in bv_ids.iter().rev() {
        let parent_id = {
            let w = ctx.borrow();
            if !w.nodes.is_live(id) {
                continue;
            }
            w.nodes.live_parent(id)
        };
        let Some(part_id) = parent_id else {
            continue;
        };
        if !part_belongs_to_character(ctx, &part_id, character, root) {
            continue;
        }
        let has_force = world::get_property(ctx, id, "MaxForce")
            .ok()
            .is_some_and(|v| json_positive_vec3(&v));
        if !has_force {
            continue;
        }
        if let Some(vel) = world::get_property(ctx, id, "Velocity")
            .ok()
            .and_then(|v| json_finite_vec3(&v))
            .or(Some([0.0; 3]))
        {
            return Some(vel);
        }
    }

    None
}

pub(super) fn sync_movers(lua: &Lua, ctx: &WorldRef, strict_queue: bool) -> mlua::Result<()> {
    if replaying_intents(lua) || world::uses_actor_namespace(ctx) {
        return Ok(());
    }
    let Some(state) = lua.app_data_ref::<MoverState>().map(|s| s.0.clone()) else {
        return Ok(());
    };
    let world_key = Rc::as_ptr(ctx) as usize;
    let Some((player, character, root)) = local_root(ctx) else {
        state.borrow_mut().remove(&world_key);
        return Ok(());
    };

    let desired = active_character_mover_velocity(ctx, &character, &root);
    let unchanged = {
        let guard = state.borrow();
        match guard.get(&world_key) {
            None => desired.is_none(),
            Some((prev_root, prev_vel)) => prev_root == &root && *prev_vel == desired,
        }
    };
    if unchanged {
        return Ok(());
    }

    if !strict_queue && remaining_intents(lua, ctx) == 0 {
        return Ok(());
    }

    queue_intent(
        lua,
        ctx,
        json!({
            "kind": "BodyMoverVelocity",
            "root_id": root,
            "player_id": player,
            "character_id": character,
            "velocity": desired,
        }),
    )?;

    let mut guard = state.borrow_mut();
    if desired.is_some() {
        guard.insert(world_key, (root, desired));
    } else {
        guard.remove(&world_key);
    }
    Ok(())
}

fn is_mover_or_attachment(ctx: &WorldRef, id: &str) -> bool {
    let w = ctx.borrow();
    matches!(
        w.nodes.class_name(id),
        Some("BodyVelocity" | "LinearVelocity" | "Attachment")
    )
}

fn set_mover_property(
    lua: &Lua,
    ctx: &WorldRef,
    id: &str,
    key: &str,
    value: Value,
) -> mlua::Result<bool> {
    let node_class = {
        let w = ctx.borrow();
        match w.nodes.class_name(id) {
            Some("BodyVelocity") => "BodyVelocity",
            Some("LinearVelocity") => "LinearVelocity",
            _ => return Ok(false),
        }
    };

    let valid_for_class = match (node_class, key) {
        ("BodyVelocity", "Velocity" | "MaxForce") => true,
        (
            "LinearVelocity",
            "VectorVelocity"
            | "MaxForce"
            | "MaxAxesForce"
            | "ForceLimitsEnabled"
            | "ForceLimitMode"
            | "VelocityConstraintMode"
            | "LineDirection"
            | "LineVelocity"
            | "PlaneVelocity"
            | "Enabled"
            | "Attachment0",
        ) => true,
        _ => false,
    };
    if !valid_for_class {
        return Ok(false);
    }

    // Validate value shapes cleanly (allowing math.huge / 9e9 on MaxForce & MaxAxesForce!).
    let json_val = match (node_class, key) {
        ("BodyVelocity", "Velocity") | ("LinearVelocity", "VectorVelocity" | "LineDirection") => {
            let v = vector(&value, key)?;
            json!({"$vector3": v})
        }
        ("BodyVelocity", "MaxForce") | ("LinearVelocity", "MaxAxesForce") => {
            let Value::Vector(v) = &value else {
                return Err(err(format!("{key} expects a Vector3")));
            };
            let comps = [v.x() as f64, v.y() as f64, v.z() as f64];
            if comps.iter().any(|c| c.is_nan()) {
                return Err(err(format!("{key} components must not be NaN")));
            }
            values::to_json(lua, &value)?
        }
        ("LinearVelocity", "MaxForce") => {
            let n = match value {
                Value::Number(n) => n,
                Value::Integer(n) => n as f64,
                _ => return Err(err("MaxForce must be a number")),
            };
            if n.is_nan() {
                return Err(err("MaxForce must not be NaN"));
            }
            values::to_json(lua, &value)?
        }
        ("LinearVelocity", "LineVelocity") => {
            let n = match value {
                Value::Number(n) => n,
                Value::Integer(n) => n as f64,
                _ => return Err(err("LineVelocity must be a number")),
            };
            if !n.is_finite() || n.abs() >= 1.0e9 {
                return Err(err("LineVelocity must be finite and bounded"));
            }
            json!(n)
        }
        ("LinearVelocity", "Enabled" | "ForceLimitsEnabled") => {
            let Value::Boolean(b) = value else {
                return Err(err(format!("{key} must be a boolean")));
            };
            json!(b)
        }
        ("LinearVelocity", "Attachment0") => match &value {
            Value::Nil => Json::Null,
            _ => {
                let target_id = world::instance_id(&value)
                    .filter(|_| world::instance_belongs_to(&value, ctx))
                    .ok_or_else(|| err("Attachment0 expects an Attachment or nil"))?;
                if !world::is_a(ctx, &target_id, "Attachment") {
                    return Err(err("Attachment0 expects an Attachment"));
                }
                json!({"$ref": target_id})
            }
        },
        _ => values::to_json(lua, &value)?,
    };

    world::set_property(lua, ctx, id, key, json_val)?;
    sync_movers(lua, ctx, true)?;
    Ok(true)
}

fn set_mover_parent(lua: &Lua, ctx: &WorldRef, id: &str, value: Value) -> mlua::Result<bool> {
    if !is_mover_or_attachment(ctx, id) {
        return Ok(false);
    }
    let json_val = match &value {
        Value::Nil => Json::Null,
        _ => values::to_json(lua, &value)?,
    };
    world::set_property(lua, ctx, id, "Parent", json_val)?;
    sync_movers(lua, ctx, true)?;
    Ok(true)
}

pub(super) fn install(lua: &Lua, ctx: &WorldRef) {
    if lua.app_data_ref::<MoverState>().is_none() {
        lua.set_app_data(MoverState::default());
    }
    for key in [
        "Velocity",
        "MaxForce",
        "MaxAxesForce",
        "ForceLimitsEnabled",
        "ForceLimitMode",
        "VelocityConstraintMode",
        "VectorVelocity",
        "LineDirection",
        "LineVelocity",
        "PlaneVelocity",
        "Enabled",
        "Attachment0",
    ] {
        world::register_keyed_setter(ctx, key, set_mover_property);
    }
    world::register_setter(ctx, "Parent", set_mover_parent);
}
