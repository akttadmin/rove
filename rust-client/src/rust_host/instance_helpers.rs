//! Local helpers over this VM's own Instance handles and callback stores.
//!
//! This module deliberately does not synthesize touch/prompt events, hidden
//! properties, or remote ownership. It only reflects values already held by
//! the current Lua/world state.

use super::{
    bindables, remotes,
    world::{self, WorldRef},
};
use mlua::{Function, Lua, MultiValue, ObjectLike, Thread, Value};
use serde_json::Value as Json;
use std::{
    cell::RefCell,
    collections::{BTreeSet, HashMap},
    rc::Rc,
};

type ThreadStore = Rc<RefCell<HashMap<(usize, String, String), Thread>>>;
type ScriptabilityStore = Rc<RefCell<HashMap<(usize, String, String), bool>>>;
const MAX_CALLBACK_THREADS: usize = 2048;
const MAX_SCRIPTABILITY_OVERRIDES: usize = 4096;
const MAX_SIMULATION_RADIUS: f64 = 1e9;
const DEFAULT_SIMULATION_RADIUS: f64 = 1000.0;
const DEFAULT_FALLEN_PARTS_DESTROY_HEIGHT: f64 = -500.0;

fn world_key(ctx: &WorldRef) -> usize {
    Rc::as_ptr(ctx) as usize
}

pub(super) fn canonical_hidden_property(class: &str, key: &str) -> String {
    match (class, key) {
        ("Fire", "size_xml") => "Size".into(),
        ("Humanoid", "Health_XML") => "Health".into(),
        _ => key.into(),
    }
}

fn is_reflected_hidden(class: &str, key: &str) -> bool {
    matches!(key, "Tags" | "NetworkOwnerV3" | "DefinesCapabilities")
        || matches!(
            (class, key),
            ("Fire", "size_xml") | ("Humanoid", "Health_XML")
        )
        || (matches!(key, "SimulationRadius" | "MaximumSimulationRadius")
            && world::class_chain(class)
                .iter()
                .any(|ancestor| ancestor == "Player"))
        || (key == "formFactorRaw"
            && world::class_chain(class)
                .iter()
                .any(|ancestor| ancestor == "FormFactorPart"))
        || (key == "isPlayerScript"
            && matches!(class, "Script" | "LocalScript" | "ModuleScript"))
}

fn fallback_property_default(ctx: &WorldRef, id: &str, _class: &str, key: &str) -> Option<Json> {
    match key {
        "SimulationRadius" if world::is_a(ctx, id, "Player") => {
            Some(Json::from(DEFAULT_SIMULATION_RADIUS))
        }
        "MaximumSimulationRadius" if world::is_a(ctx, id, "Player") => {
            let sim = world::get_property(ctx, id, "SimulationRadius")
                .ok()
                .and_then(|v| v.as_f64())
                .filter(|v| v.is_finite() && *v >= 0.0)
                .unwrap_or(DEFAULT_SIMULATION_RADIUS);
            Some(Json::from(sim.max(DEFAULT_SIMULATION_RADIUS)))
        }
        "FallenPartsDestroyHeight" if world::is_a(ctx, id, "Workspace") => {
            Some(Json::from(DEFAULT_FALLEN_PARTS_DESTROY_HEIGHT))
        }
        "Massless" if world::is_a(ctx, id, "BasePart") => Some(Json::Bool(false)),
        "RootPriority" if world::is_a(ctx, id, "BasePart") => Some(Json::from(0)),
        _ => None,
    }
}

fn parse_clamped_sim_radius(value: &Value, context: &str) -> mlua::Result<f64> {
    let raw = match value {
        Value::Integer(n) => *n as f64,
        Value::Number(n) => *n,
        _ => {
            return Err(mlua::Error::RuntimeError(format!(
                "{context} expects a numeric radius"
            )))
        }
    };
    if raw.is_nan() || raw < 0.0 {
        return Err(mlua::Error::RuntimeError(format!(
            "{context} radius must be a nonnegative number"
        )));
    }
    Ok(if raw.is_finite() {
        raw
    } else {
        MAX_SIMULATION_RADIUS
    })
}

fn schema_property_type(ctx: &WorldRef, class: &str, key: &str) -> Option<i64> {
    let world = ctx.borrow();
    let classes = world.snapshot.get("class_property_types")?.as_object()?;
    for ancestor in world::class_chain(class) {
        if let Some(value) = classes
            .get(&ancestor)
            .and_then(|items| items.get(key))
            .and_then(Json::as_i64)
        {
            return Some(value);
        }
    }
    None
}

fn schema_marks_hidden(ctx: &WorldRef, class: &str, key: &str) -> bool {
    matches!(schema_property_type(ctx, class, key), Some(8 | 46 | 47))
}

// Some native properties are reflected even though the snapshot does not
// capture their value. Keep descriptor knowledge separate from value reads so
// scriptability queries can work without inventing a value.
fn has_value_less_reflected_descriptor(class: &str, key: &str) -> bool {
    key == "isPlayerScript" && matches!(class, "Script" | "LocalScript" | "ModuleScript")
}

fn property_is_known(ctx: &WorldRef, id: &str, class: &str, key: &str) -> bool {
    if key == "Tags" {
        return ctx
            .borrow()
            .nodes
            .get(id)
            .is_some_and(|node| node.collection_tags_known);
    }
    world::constructor_default(class, key).is_ok()
        || world::get_property(ctx, id, key).is_ok()
        || fallback_property_default(ctx, id, class, key).is_some()
        || schema_property_type(ctx, class, key).is_some()
        || has_value_less_reflected_descriptor(class, key)
}

fn scriptability_store(lua: &Lua) -> ScriptabilityStore {
    if lua.app_data_ref::<ScriptabilityStore>().is_none() {
        lua.set_app_data(ScriptabilityStore::default());
    }
    lua.app_data_ref::<ScriptabilityStore>()
        .expect("scriptability store installed")
        .clone()
}

fn scriptable(ctx: &WorldRef, id: &str, class: &str, key: &str, lua: &Lua) -> Option<bool> {
    let canonical = canonical_hidden_property(class, key);
    if !property_is_known(ctx, id, class, key) && !property_is_known(ctx, id, class, &canonical) {
        return None;
    }
    let key = (world_key(ctx), id.to_owned(), key.to_owned());
    scriptability_store(lua)
        .borrow()
        .get(&key)
        .copied()
        .or_else(|| {
            Some(!is_reflected_hidden(class, &key.2) && !schema_marks_hidden(ctx, class, &key.2))
        })
}

/// Called from ordinary Instance reads and writes after method lookup. Hidden
/// snapshot fields retain their native default access and per-instance opt-in.
pub(super) fn ensure_property_scriptable(
    lua: &Lua,
    ctx: &WorldRef,
    id: &str,
    key: &str,
) -> mlua::Result<()> {
    let class = ctx
        .borrow()
        .nodes
        .class_name(id)
        .map(ToOwned::to_owned)
        .unwrap_or_default();
    if scriptable(ctx, id, &class, key, lua) == Some(false) {
        return Err(mlua::Error::RuntimeError(
            "property is not scriptable".into(),
        ));
    }
    Ok(())
}

fn property_args(
    args: MultiValue,
    name: &str,
    arity: usize,
) -> mlua::Result<(Value, String, Option<Value>)> {
    let args: Vec<Value> = args.into_iter().collect();
    if args.len() != arity {
        return Err(mlua::Error::RuntimeError(format!(
            "{name} expects {arity} arguments"
        )));
    }
    let property = match &args[1] {
        Value::String(value) => value.to_str()?.to_string(),
        _ => {
            return Err(mlua::Error::RuntimeError(
                "property name must be a string".into(),
            ))
        }
    };
    Ok((args[0].clone(), property, args.get(2).cloned()))
}

fn hidden_get(lua: &Lua, ctx: &WorldRef, args: MultiValue) -> mlua::Result<MultiValue> {
    let (instance, raw_key, _) = property_args(args, "gethiddenproperty", 2)?;
    let id = checked_instance(&instance, ctx)?;
    let class = ctx
        .borrow()
        .nodes
        .class_name(&id)
        .map(ToOwned::to_owned)
        .unwrap_or_default();
    let key = canonical_hidden_property(&class, &raw_key);
    if !property_is_known(ctx, &id, &class, &raw_key) && !property_is_known(ctx, &id, &class, &key)
    {
        return Err(mlua::Error::RuntimeError(format!(
            "unknown property '{raw_key}'"
        )));
    }
    let hidden =
        is_reflected_hidden(&class, &raw_key) || schema_marks_hidden(ctx, &class, &raw_key);
    let value = if raw_key == "Tags" {
        let bytes = ctx
            .borrow()
            .nodes
            .get(&id)
            .map(|node| node.collection_tags.join("\0"))
            .ok_or_else(|| mlua::Error::RuntimeError("Instance is unavailable".into()))?;
        Value::String(lua.create_string(bytes.as_bytes())?)
    } else {
        let value = match world::get_property(ctx, &id, &key) {
            Ok(v) => v,
            Err(err) => fallback_property_default(ctx, &id, &class, &key).ok_or(err)?,
        };
        world::value_from_json(lua, ctx, &value)?
    };
    Ok(MultiValue::from_vec(vec![value, Value::Boolean(hidden)]))
}

fn hidden_set(lua: &Lua, ctx: &WorldRef, args: MultiValue) -> mlua::Result<bool> {
    let (instance, raw_key, value) = property_args(args, "sethiddenproperty", 3)?;
    let id = checked_instance(&instance, ctx)?;
    let class = ctx
        .borrow()
        .nodes
        .class_name(&id)
        .map(ToOwned::to_owned)
        .unwrap_or_default();
    let key = canonical_hidden_property(&class, &raw_key);
    if !property_is_known(ctx, &id, &class, &raw_key) && !property_is_known(ctx, &id, &class, &key)
    {
        return Err(mlua::Error::RuntimeError(format!(
            "unknown property '{raw_key}'"
        )));
    }
    if raw_key == "Tags"
        || raw_key == "NetworkOwnerV3"
        || raw_key == "DefinesCapabilities"
        || raw_key == "isPlayerScript"
    {
        return Err(mlua::Error::RuntimeError(format!(
            "property '{raw_key}' is read-only in this snapshot"
        )));
    }
    let value = value.expect("three argument property call");
    let json = if world::is_a(ctx, &id, "Player")
        && matches!(key.as_str(), "SimulationRadius" | "MaximumSimulationRadius")
    {
        let clamped = parse_clamped_sim_radius(&value, "sethiddenproperty")?;
        if key == "SimulationRadius" {
            if let Ok(cur_max) = world::get_property(ctx, &id, "MaximumSimulationRadius") {
                if cur_max.as_f64().is_some_and(|m| m < clamped) {
                    world::set_property(
                        lua,
                        ctx,
                        &id,
                        "MaximumSimulationRadius",
                        Json::from(clamped),
                    )?;
                }
            }
        }
        Json::from(clamped)
    } else if world::is_a(ctx, &id, "Workspace") && key == "FallenPartsDestroyHeight" {
        let raw = match &value {
            Value::Integer(n) => *n as f64,
            Value::Number(n) => *n,
            _ => {
                return Err(mlua::Error::RuntimeError(
                    "FallenPartsDestroyHeight must be a number".into(),
                ))
            }
        };
        if raw.is_nan() {
            return Err(mlua::Error::RuntimeError(
                "FallenPartsDestroyHeight must not be NaN".into(),
            ));
        }
        Json::from(raw.clamp(-MAX_SIMULATION_RADIUS, MAX_SIMULATION_RADIUS))
    } else if world::is_a(ctx, &id, "BasePart") && key == "Massless" {
        let Value::Boolean(flag) = value else {
            return Err(mlua::Error::RuntimeError(
                "Massless must be a boolean".into(),
            ));
        };
        Json::Bool(flag)
    } else if world::is_a(ctx, &id, "BasePart") && key == "RootPriority" {
        let prio = match &value {
            Value::Integer(n) => *n,
            Value::Number(n) if n.is_finite() && n.fract() == 0.0 => *n as i64,
            _ => {
                return Err(mlua::Error::RuntimeError(
                    "RootPriority must be an integer".into(),
                ))
            }
        };
        if !(-128..=127).contains(&prio) {
            return Err(mlua::Error::RuntimeError(
                "RootPriority must be between -128 and 127".into(),
            ));
        }
        Json::from(prio)
    } else {
        super::values::to_json(lua, &value)?
    };
    world::set_property(lua, ctx, &id, &key, json)?;
    Ok(is_reflected_hidden(&class, &raw_key) || schema_marks_hidden(ctx, &class, &raw_key))
}

fn set_scriptability(lua: &Lua, ctx: &WorldRef, args: MultiValue) -> mlua::Result<Value> {
    let (instance, raw_key, enabled) = property_args(args, "setscriptable", 3)?;
    let id = checked_instance(&instance, ctx)?;
    let class = ctx
        .borrow()
        .nodes
        .class_name(&id)
        .map(ToOwned::to_owned)
        .unwrap_or_default();
    let canonical = canonical_hidden_property(&class, &raw_key);
    if !property_is_known(ctx, &id, &class, &raw_key)
        && !property_is_known(ctx, &id, &class, &canonical)
    {
        // Match the native helper: an unknown reflected member has no prior
        // scriptability value and cannot be enabled by this override.
        return Ok(Value::Nil);
    }
    let Value::Boolean(enabled) = enabled.expect("three argument property call") else {
        return Err(mlua::Error::RuntimeError(
            "scriptable flag must be a boolean".into(),
        ));
    };
    let previous = scriptable(ctx, &id, &class, &raw_key, lua).unwrap_or(false);
    let store = scriptability_store(lua);
    let mut store = store.borrow_mut();
    let key = (world_key(ctx), id, raw_key);
    if !store.contains_key(&key) && store.len() >= MAX_SCRIPTABILITY_OVERRIDES {
        return Err(mlua::Error::RuntimeError(
            "scriptability override limit exceeded".into(),
        ));
    }
    store.insert(key, enabled);
    Ok(Value::Boolean(previous))
}

fn is_scriptable(lua: &Lua, ctx: &WorldRef, args: MultiValue) -> mlua::Result<Value> {
    let (instance, raw_key, _) = property_args(args, "isscriptable", 2)?;
    let id = checked_instance(&instance, ctx)?;
    let class = ctx
        .borrow()
        .nodes
        .class_name(&id)
        .map(ToOwned::to_owned)
        .unwrap_or_default();
    Ok(scriptable(ctx, &id, &class, &raw_key, lua)
        .map(Value::Boolean)
        .unwrap_or(Value::Nil))
}

fn thread_store(lua: &Lua) -> ThreadStore {
    if lua.app_data_ref::<ThreadStore>().is_none() {
        lua.set_app_data(ThreadStore::default());
    }
    lua.app_data_ref::<ThreadStore>()
        .expect("callback thread store installed")
        .clone()
}

fn checked_instance(value: &Value, ctx: &WorldRef) -> mlua::Result<String> {
    if !world::instance_belongs_to(value, ctx) {
        return Err(mlua::Error::RuntimeError(
            "expected Instance from this world".into(),
        ));
    }
    let id = world::instance_id(value)
        .ok_or_else(|| mlua::Error::RuntimeError("expected Instance".into()))?;
    if !ctx
        .borrow()
        .nodes
        .get(&id)
        .is_some_and(|node| !node.destroyed)
    {
        return Err(mlua::Error::RuntimeError("live Instance required".into()));
    }
    Ok(id)
}

fn callback_property(ctx: &WorldRef, id: &str, property: &str) -> mlua::Result<&'static str> {
    let class = ctx
        .borrow()
        .nodes
        .class_name(id)
        .map(ToOwned::to_owned)
        .unwrap_or_default();
    match (class.as_str(), property) {
        ("BindableFunction", "OnInvoke") => Ok("OnInvoke"),
        ("RemoteFunction", "OnClientInvoke") => Ok("OnClientInvoke"),
        _ => Err(mlua::Error::RuntimeError(
            "unsupported callback property".into(),
        )),
    }
}

fn callback_setter(
    lua: &Lua,
    ctx: &WorldRef,
    id: &str,
    property: &str,
    function: Function,
) -> mlua::Result<()> {
    let property = callback_property(ctx, id, property)?;
    let userdata = world::instance(lua, ctx, id)?;
    let Value::UserData(userdata) = userdata else {
        return Err(mlua::Error::RuntimeError(
            "callback target is unavailable".into(),
        ));
    };
    userdata.set(property, Value::Function(function))
}

fn callback_getter(lua: &Lua, ctx: &WorldRef, id: &str, property: &str) -> mlua::Result<Value> {
    let property = callback_property(ctx, id, property)?;
    let callback = match property {
        "OnInvoke" => bindables::get_on_invoke(lua, ctx, id)?,
        "OnClientInvoke" => remotes::get_on_client_invoke(lua, ctx, id)?,
        _ => None,
    };
    Ok(callback.map(Value::Function).unwrap_or(Value::Nil))
}

fn callbacks_set(lua: &Lua, ctx: &WorldRef, args: MultiValue) -> mlua::Result<()> {
    let args: Vec<Value> = args.into_iter().collect();
    if args.len() != 3 {
        return Err(mlua::Error::RuntimeError(
            "setcallback expects Instance, property and function".into(),
        ));
    }
    let id = checked_instance(&args[0], ctx)?;
    let property = match &args[1] {
        Value::String(value) => value.to_str()?.to_string(),
        _ => {
            return Err(mlua::Error::RuntimeError(
                "callback property name must be a string".into(),
            ))
        }
    };
    let Value::Function(function) = &args[2] else {
        return Err(mlua::Error::RuntimeError(
            "callback must be a function".into(),
        ));
    };
    callback_setter(lua, ctx, &id, &property, function.clone())
}

fn callbacks_get(lua: &Lua, ctx: &WorldRef, args: MultiValue) -> mlua::Result<Value> {
    let args: Vec<Value> = args.into_iter().collect();
    if args.len() != 2 {
        return Err(mlua::Error::RuntimeError(
            "getcallback expects Instance and property".into(),
        ));
    }
    let id = checked_instance(&args[0], ctx)?;
    let property = match &args[1] {
        Value::String(value) => value.to_str()?.to_string(),
        _ => {
            return Err(mlua::Error::RuntimeError(
                "callback property name must be a string".into(),
            ))
        }
    };
    callback_getter(lua, ctx, &id, &property)
}

fn set_callback_thread(lua: &Lua, ctx: &WorldRef, args: MultiValue) -> mlua::Result<()> {
    let args: Vec<Value> = args.into_iter().collect();
    if args.len() != 3 {
        return Err(mlua::Error::RuntimeError(
            "setcallbackthread expects Instance, property and thread".into(),
        ));
    }
    let id = checked_instance(&args[0], ctx)?;
    let property = match &args[1] {
        Value::String(value) => value.to_str()?.to_string(),
        _ => {
            return Err(mlua::Error::RuntimeError(
                "callback property name must be a string".into(),
            ))
        }
    };
    let property = callback_property(ctx, &id, &property)?.to_owned();
    let Value::Thread(thread) = &args[2] else {
        return Err(mlua::Error::RuntimeError(
            "callback thread must be a coroutine".into(),
        ));
    };
    let store = thread_store(lua);
    let mut store = store.borrow_mut();
    let scope = world_key(ctx);
    let key = (scope, id, property);
    let scoped_len = store.keys().filter(|(world, _, _)| *world == scope).count();
    if !store.contains_key(&key) && scoped_len >= MAX_CALLBACK_THREADS {
        return Err(mlua::Error::RuntimeError(
            "callback thread limit exceeded".into(),
        ));
    }
    store.insert(key, thread.clone());
    Ok(())
}

fn get_callback_thread(lua: &Lua, ctx: &WorldRef, args: MultiValue) -> mlua::Result<Value> {
    let args: Vec<Value> = args.into_iter().collect();
    if args.len() != 2 {
        return Err(mlua::Error::RuntimeError(
            "getcallbackthread expects Instance and property".into(),
        ));
    }
    let id = checked_instance(&args[0], ctx)?;
    let property = match &args[1] {
        Value::String(value) => value.to_str()?.to_string(),
        _ => {
            return Err(mlua::Error::RuntimeError(
                "callback property name must be a string".into(),
            ))
        }
    };
    let property = callback_property(ctx, &id, &property)?.to_owned();
    let key = (world_key(ctx), id, property);
    Ok(thread_store(lua)
        .borrow()
        .get(&key)
        .cloned()
        .map(Value::Thread)
        .unwrap_or(Value::Nil))
}

fn instance_cache(lua: &Lua, ctx: &WorldRef) -> mlua::Result<Value> {
    let mut ids = world::cached_instance_ids(lua, ctx)?;
    ids.sort();
    let table = lua.create_table_with_capacity(ids.len(), 0)?;
    for (index, id) in ids.iter().enumerate() {
        table.raw_set(index + 1, world::instance(lua, ctx, id)?)?;
    }
    Ok(Value::Table(table))
}

fn numeric_property(ctx: &WorldRef, id: &str, property: &str) -> mlua::Result<f64> {
    let value = world::get_property(ctx, id, property)?;
    let number = value
        .as_f64()
        .or_else(|| {
            value
                .get("$number")
                .and_then(Json::as_str)
                .and_then(|s| match s {
                    "inf" => Some(f64::INFINITY),
                    "-inf" => Some(f64::NEG_INFINITY),
                    "nan" => Some(f64::NAN),
                    _ => None,
                })
        })
        .ok_or_else(|| {
            mlua::Error::RuntimeError(format!("{property} is not a number in this snapshot"))
        })?;
    if !number.is_finite() {
        return Err(mlua::Error::RuntimeError(format!(
            "{property} is non-finite in this snapshot"
        )));
    }
    Ok(number)
}

fn parse_owner_peer(value: &Json) -> Option<u64> {
    value
        .as_u64()
        .or_else(|| {
            value
                .as_f64()
                .filter(|n| n.is_finite() && *n >= 0.0 && n.fract() == 0.0 && *n <= u32::MAX as f64)
                .map(|n| n as u64)
        })
        .filter(|n| *n <= u32::MAX as u64)
}

fn received_property(node: &world::Node, key: &str) -> Option<Json> {
    if let Some(projected) = &node.projected {
        if let Ok(Some(value)) = projected.property(key) {
            return Some(value);
        }
    }
    node.properties.get(key).cloned()
}

fn node_owner_peer(ctx: &WorldRef, id: &str) -> Option<u64> {
    ctx.borrow()
        .nodes
        .get(id)
        .filter(|node| !node.destroyed)
        .and_then(|node| world::node_property(node, "NetworkOwnerV3"))
        .and_then(|value| parse_owner_peer(&value))
}

fn is_part_anchored(ctx: &WorldRef, id: &str) -> bool {
    let received_or_terrain = {
        let world = ctx.borrow();
        let Some(node) = world.nodes.get(id) else {
            return true;
        };
        if node.destroyed || node.class_name == "Terrain" {
            return true;
        }
        received_property(node, "Anchored").and_then(|v| v.as_bool()) == Some(true)
    };
    if received_or_terrain {
        return true;
    }
    world::get_property(ctx, id, "Anchored")
        .ok()
        .and_then(|v| v.as_bool())
        == Some(true)
}

fn explicit_root_part_id(ctx: &WorldRef, id: &str) -> Option<String> {
    let world = ctx.borrow();
    world.nodes.with_node(id, |node| {
        if node.destroyed {
            return None;
        }
        for key in ["PhysicsRepRootPart", "PhysicsRepRootRef", "AssemblyRootPart"] {
            if let Some(target) = world::node_property(node, key)
                .and_then(|v| v.get("$ref").and_then(Json::as_str).map(str::to_owned))
            {
                if world.nodes.is_live(&target) {
                    return Some(target);
                }
            }
        }
        None
    })?
}

fn explicit_root_chain(ctx: &WorldRef, start_id: &str) -> Vec<String> {
    let mut chain = Vec::new();
    let mut current = start_id.to_owned();
    for _ in 0..8 {
        let Some(next) = explicit_root_part_id(ctx, &current) else {
            break;
        };
        if next == start_id || chain.contains(&next) {
            break;
        }
        chain.push(next.clone());
        current = next;
    }
    chain
}

fn part_or_explicit_root_peer(ctx: &WorldRef, id: &str) -> Option<u64> {
    if let Some(peer) = node_owner_peer(ctx, id) {
        return Some(peer);
    }
    for root_id in explicit_root_chain(ctx, id) {
        if world::is_a(ctx, &root_id, "BasePart") {
            if let Some(peer) = node_owner_peer(ctx, &root_id) {
                return Some(peer);
            }
        }
    }
    None
}

fn is_part_or_explicit_root_anchored(ctx: &WorldRef, id: &str) -> bool {
    if is_part_anchored(ctx, id) {
        return true;
    }
    explicit_root_chain(ctx, id)
        .iter()
        .any(|root_id| world::is_a(ctx, root_id, "BasePart") && is_part_anchored(ctx, root_id))
}

fn character_peer_for_player(
    ctx: &WorldRef,
    player_id: &str,
    terrain_peer: Option<u64>,
) -> Option<u64> {
    let char_id = world::get_property(ctx, player_id, "Character")
        .ok()
        .and_then(|v| v.get("$ref").and_then(Json::as_str).map(str::to_owned))?;
    let candidates = {
        let world = ctx.borrow();
        let char_node = world.nodes.get(&char_id).filter(|n| !n.destroyed)?;
        let mut ids = Vec::new();
        if let Some(primary) = world::node_property(char_node, "PrimaryPart")
            .and_then(|v| v.get("$ref").and_then(Json::as_str).map(str::to_owned))
        {
            ids.push(primary);
        }
        let child_ids = world.nodes.child_ids(&char_id);
        for child_id in &child_ids {
            if let Some(child) = world.nodes.get(child_id) {
                if !child.destroyed && child.name == "HumanoidRootPart" {
                    ids.push(child.id.clone());
                }
            }
        }
        for child_id in child_ids {
            if !ids.contains(&child_id) {
                ids.push(child_id);
            }
        }
        ids
    };
    for part_id in candidates {
        if world::is_a(ctx, &part_id, "BasePart") && !is_part_anchored(ctx, &part_id) {
            if let Some(peer) = part_or_explicit_root_peer(ctx, &part_id) {
                if peer >= 4 && Some(peer) != terrain_peer {
                    return Some(peer);
                }
            }
        }
    }
    None
}

fn is_assembly_grounded(
    ctx: &WorldRef,
    id: &str,
    rigid_graph: Option<&super::joint_graph::Graph>,
) -> bool {
    if is_part_or_explicit_root_anchored(ctx, id) {
        return true;
    }
    if let Some(graph) = rigid_graph {
        if let Ok(connected) = graph.connected(id, true) {
            if connected
                .iter()
                .any(|part_id| is_part_or_explicit_root_anchored(ctx, part_id))
            {
                return true;
            }
        }
    }
    false
}

fn resolve_part_owner_peer(
    ctx: &WorldRef,
    id: &str,
    rigid_graph: Option<&super::joint_graph::Graph>,
) -> Option<u64> {
    if is_assembly_grounded(ctx, id, rigid_graph) {
        return None;
    }
    if let Some(peer) = part_or_explicit_root_peer(ctx, id) {
        return Some(peer);
    }
    if let Some(graph) = rigid_graph {
        if let Ok(Some(root_id)) = graph.root(ctx, id) {
            if let Some(peer) = part_or_explicit_root_peer(ctx, &root_id) {
                return Some(peer);
            }
        }
        if let Ok(connected) = graph.connected(id, true) {
            let mut found = None;
            for part_id in connected {
                if let Some(peer) = part_or_explicit_root_peer(ctx, &part_id) {
                    match found {
                        None => found = Some(peer),
                        Some(prev) if prev == peer => {}
                        Some(_) => return None,
                    }
                }
            }
            if found.is_some() {
                return found;
            }
        }
    }
    None
}

fn world_has_replicated_owner_metadata(
    ctx: &WorldRef,
    terrain_peer: Option<u64>,
    snapshot_scope: Option<u64>,
    local_player: Option<&str>,
    all_players: &[String],
) -> bool {
    if terrain_peer.is_some() || snapshot_scope.is_some() {
        return true;
    }
    if let Some(local_id) = local_player {
        if character_peer_for_player(ctx, local_id, terrain_peer).is_some() {
            return true;
        }
    }
    if all_players
        .iter()
        .any(|pid| character_peer_for_player(ctx, pid, terrain_peer).is_some())
    {
        return true;
    }
    let world = ctx.borrow();
    let has_any = world
        .nodes
        .materialized_values()
        .take(256)
        .any(|node| !node.destroyed && world::node_property(node, "NetworkOwnerV3").is_some());
    has_any
}

fn network_owner(ctx: &WorldRef, name: &str, args: MultiValue) -> mlua::Result<bool> {
    let args: Vec<Value> = args.into_iter().collect();
    if args.len() != 1 {
        return Err(mlua::Error::RuntimeError(format!(
            "{name} expects one BasePart"
        )));
    }
    let id = checked_instance(&args[0], ctx)?;
    if !world::is_a(ctx, &id, "BasePart") {
        return Err(mlua::Error::RuntimeError("live BasePart required".into()));
    }
    let rigid_graph =
        super::joint_graph::Graph::build(ctx, super::joint_graph::Scope::Rigid).ok();
    let (terrain_peer, snapshot_scope, local_player, all_players) = {
        let world = ctx.borrow();
        let terrain_peer = world
            .nodes
            .class_ids("Terrain")
            .iter()
            .filter_map(|tid| {
                world.nodes.with_node(tid, |n| {
                    (!n.destroyed)
                        .then(|| world::node_property(n, "NetworkOwnerV3"))
                        .flatten()
                        .and_then(|v| parse_owner_peer(&v))
                })
            })
            .flatten()
            .next();
        let snapshot_scope = world
            .snapshot
            .get("client_scope")
            .and_then(parse_owner_peer)
            .filter(|scope| *scope >= 4);
        let players_service = world.services.get("Players").cloned();
        let all_players = {
            let mut ids = world.nodes.class_ids("Player");
            ids.retain(|pid| world.nodes.is_live(pid));
            ids
        };
        drop(world);
        let local_player = players_service
            .and_then(|players| world::get_property(ctx, &players, "LocalPlayer").ok())
            .and_then(|v| v.get("$ref").and_then(Json::as_str).map(str::to_owned))
            .or_else(|| {
                ctx.borrow()
                    .snapshot
                    .get("local_player")
                    .and_then(Json::as_str)
                    .map(str::to_owned)
            });
        (terrain_peer, snapshot_scope, local_player, all_players)
    };
    let Some(peer) = resolve_part_owner_peer(ctx, &id, rigid_graph.as_deref()) else {
        let is_local_part = ctx.borrow().nodes.server_owned(&id) == Some(false);
        if is_local_part
            && !is_assembly_grounded(ctx, &id, rigid_graph.as_deref())
            && !world_has_replicated_owner_metadata(
                ctx,
                terrain_peer,
                snapshot_scope,
                local_player.as_deref(),
                &all_players,
            )
        {
            return Ok(true);
        }
        return Ok(false);
    };
    if peer < 4 {
        return Ok(false);
    }
    if Some(peer) == terrain_peer {
        return Ok(false);
    }
    if let Some(scope) = snapshot_scope {
        return Ok(peer == scope);
    }
    if let Some(local_id) = &local_player {
        if let Some(local_peer) = character_peer_for_player(ctx, local_id, terrain_peer) {
            return Ok(peer == local_peer);
        }
    }
    for player_id in all_players {
        if local_player.as_deref() == Some(player_id.as_str()) {
            continue;
        }
        if character_peer_for_player(ctx, &player_id, terrain_peer) == Some(peer) {
            return Ok(false);
        }
    }
    Ok(true)
}

fn local_player_id(ctx: &WorldRef) -> mlua::Result<String> {
    let (players_service, snapshot_local) = {
        let world = ctx.borrow();
        (
            world.services.get("Players").cloned(),
            world
                .snapshot
                .get("local_player")
                .and_then(Json::as_str)
                .map(str::to_owned),
        )
    };
    if let Some(players) = &players_service {
        if let Ok(prop) = world::get_property(ctx, players, "LocalPlayer") {
            if let Some(id) = prop.get("$ref").and_then(Json::as_str) {
                if ctx.borrow().nodes.is_live(id) && world::is_a(ctx, id, "Player") {
                    return Ok(id.to_owned());
                }
            }
        }
    }
    if let Some(id) = snapshot_local {
        if ctx.borrow().nodes.is_live(&id) && world::is_a(ctx, &id, "Player") {
            return Ok(id);
        }
    }
    if players_service.is_none() {
        Err(mlua::Error::RuntimeError(
            "Players service unavailable in this snapshot".into(),
        ))
    } else {
        Err(mlua::Error::RuntimeError(
            "LocalPlayer is unavailable in this snapshot".into(),
        ))
    }
}

fn simulation_radius(ctx: &WorldRef) -> mlua::Result<f64> {
    let local_player = local_player_id(ctx)?;
    match world::get_property(ctx, &local_player, "SimulationRadius") {
        Ok(_) => numeric_property(ctx, &local_player, "SimulationRadius"),
        Err(_) => Ok(DEFAULT_SIMULATION_RADIUS),
    }
}

fn set_simulation_radius(ctx: &WorldRef, name: &str, args: MultiValue) -> mlua::Result<()> {
    let args: Vec<Value> = args.into_iter().collect();
    if args.is_empty() || args.len() > 2 {
        return Err(mlua::Error::RuntimeError(format!(
            "{name} expects 1 or 2 arguments"
        )));
    }
    let radius = parse_clamped_sim_radius(&args[0], name)?;
    let explicit_max = match args.get(1) {
        None | Some(Value::Nil) => None,
        Some(value) => Some(parse_clamped_sim_radius(value, name)?),
    };
    let local_player = local_player_id(ctx)?;
    let max_radius = match explicit_max {
        Some(max_val) => max_val.max(radius),
        None => {
            let existing_max = world::get_property(ctx, &local_player, "MaximumSimulationRadius")
                .ok()
                .and_then(|v| v.as_f64())
                .filter(|v| v.is_finite() && *v >= 0.0)
                .unwrap_or(DEFAULT_SIMULATION_RADIUS);
            existing_max.max(radius)
        }
    };
    world::set_engine_property(
        ctx,
        &local_player,
        "SimulationRadius",
        Json::from(radius),
        None,
    )?;
    world::set_engine_property(
        ctx,
        &local_player,
        "MaximumSimulationRadius",
        Json::from(max_radius),
        None,
    )?;
    Ok(())
}

fn well_known_class_properties(ancestor: &str) -> &'static [&'static str] {
    match ancestor {
        "Instance" => &["Name", "ClassName", "Parent", "Archivable", "Tags", "DefinesCapabilities"],
        "BasePart" => &[
            "Anchored",
            "CanCollide",
            "CanTouch",
            "CanQuery",
            "Massless",
            "RootPriority",
            "Size",
            "Position",
            "CFrame",
            "Orientation",
            "Rotation",
            "Color",
            "BrickColor",
            "Transparency",
            "Reflectance",
            "Material",
            "CastShadow",
            "Locked",
            "AssemblyLinearVelocity",
            "AssemblyAngularVelocity",
            "AssemblyMass",
            "AssemblyRootPart",
            "NetworkOwnerV3",
        ],
        "FormFactorPart" => &["formFactorRaw"],
        "Part" => &["Shape"],
        "Player" => &[
            "UserId",
            "Character",
            "DisplayName",
            "Team",
            "TeamColor",
            "Neutral",
            "AccountAge",
            "MembershipType",
            "LocaleId",
            "GameplayPaused",
            "HasVerifiedBadge",
            "ReplicationFocus",
            "SimulationRadius",
            "MaximumSimulationRadius",
        ],
        "Workspace" => &[
            "Gravity",
            "CurrentCamera",
            "FallenPartsDestroyHeight",
            "DistributedGameTime",
            "StreamingEnabled",
        ],
        "Model" => &["PrimaryPart", "WorldPivot", "LevelOfDetail", "ModelStreamingMode"],
        "Humanoid" => &[
            "Health",
            "MaxHealth",
            "WalkSpeed",
            "JumpPower",
            "JumpHeight",
            "UseJumpPower",
            "HipHeight",
            "AutoRotate",
            "PlatformStand",
            "Sit",
            "MoveDirection",
            "FloorMaterial",
            "RigType",
            "DisplayName",
            "Health_XML",
        ],
        "Fire" => &[
            "Size",
            "Heat",
            "Color",
            "SecondaryColor",
            "Enabled",
            "TimeScale",
            "size_xml",
        ],
        "Script" | "LocalScript" | "ModuleScript" => &[
            "Disabled",
            "Enabled",
            "Source",
            "LinkedSource",
            "isPlayerScript",
        ],
        "ProximityPrompt" => &[
            "ActionText",
            "ObjectText",
            "HoldDuration",
            "MaxActivationDistance",
            "Enabled",
            "RequiresLineOfSight",
            "KeyboardKeyCode",
            "Exclusivity",
        ],
        "ProximityPromptService" => &["Enabled", "MaxPromptsVisible", "MaxIndicatorsVisible"],
        "ClickDetector" => &["MaxActivationDistance", "CursorIcon"],
        "Camera" => &[
            "CFrame",
            "Focus",
            "FieldOfView",
            "ViewportSize",
            "CameraType",
            "CameraSubject",
            "FieldOfViewMode",
        ],
        "GuiObject" => &[
            "Position",
            "Size",
            "AnchorPoint",
            "Visible",
            "Active",
            "BackgroundColor3",
            "BackgroundTransparency",
            "BorderSizePixel",
            "Rotation",
            "ZIndex",
            "ClipsDescendants",
            "LayoutOrder",
        ],
        _ => &[],
    }
}

fn collect_candidate_properties(ctx: &WorldRef, id: &str, class: &str) -> BTreeSet<String> {
    let mut names = BTreeSet::new();
    for ancestor in world::class_chain(class).iter() {
        for &prop in well_known_class_properties(ancestor) {
            names.insert(prop.to_owned());
        }
    }
    let world = ctx.borrow();
    world.nodes.with_node(id, |node| {
        for key in node.local_overrides.keys() {
            if !key.starts_with("__") {
                names.insert(key.to_owned());
            }
        }
        for key in node.properties.keys() {
            if !key.starts_with("__") {
                names.insert(key.clone());
            }
        }
        if node.collection_tags_known {
            names.insert("Tags".to_owned());
        }
        if let Some(projected) = &node.projected {
            for ancestor in world::class_chain(class).iter() {
                if let Some(types) = projected.context().property_types().get(ancestor) {
                    for key in types.keys() {
                        if !key.starts_with("__") {
                            names.insert(key.clone());
                        }
                    }
                }
            }
        }
    });
    if let Some(classes) = world
        .snapshot
        .get("class_property_types")
        .and_then(Json::as_object)
    {
        for ancestor in world::class_chain(class).iter() {
            if let Some(items) = classes.get(ancestor).and_then(Json::as_object) {
                for key in items.keys() {
                    if !key.starts_with("__") {
                        names.insert(key.clone());
                    }
                }
            }
        }
    }
    names
}

fn get_properties(
    lua: &Lua,
    ctx: &WorldRef,
    name: &str,
    args: MultiValue,
) -> mlua::Result<Value> {
    let args: Vec<Value> = args.into_iter().collect();
    if args.len() != 1 {
        return Err(mlua::Error::RuntimeError(format!(
            "{name} expects one Instance"
        )));
    }
    let id = checked_instance(&args[0], ctx)?;
    let class = ctx
        .borrow()
        .nodes
        .class_name(&id)
        .map(ToOwned::to_owned)
        .unwrap_or_default();
    let candidates = collect_candidate_properties(ctx, &id, &class);
    let table = lua.create_table()?;
    for key in candidates {
        let is_public = if matches!(key.as_str(), "Name" | "ClassName" | "Parent") {
            scriptable(ctx, &id, &class, &key, lua) != Some(false)
        } else {
            scriptable(ctx, &id, &class, &key, lua) == Some(true)
        };
        if !is_public {
            continue;
        }
        let canonical = canonical_hidden_property(&class, &key);
        let json_opt = world::get_property(ctx, &id, &canonical)
            .ok()
            .or_else(|| fallback_property_default(ctx, &id, &class, &canonical));
        if let Some(json_val) = json_opt {
            if let Ok(lua_val) = world::value_from_json(lua, ctx, &json_val) {
                if !matches!(lua_val, Value::Nil) {
                    table.raw_set(key.as_str(), lua_val)?;
                }
            }
        }
    }
    Ok(Value::Table(table))
}

fn get_hidden_properties(
    lua: &Lua,
    ctx: &WorldRef,
    name: &str,
    args: MultiValue,
) -> mlua::Result<Value> {
    let args: Vec<Value> = args.into_iter().collect();
    if args.len() != 1 {
        return Err(mlua::Error::RuntimeError(format!(
            "{name} expects one Instance"
        )));
    }
    let id = checked_instance(&args[0], ctx)?;
    let class = ctx
        .borrow()
        .nodes
        .class_name(&id)
        .map(ToOwned::to_owned)
        .unwrap_or_default();
    let candidates = collect_candidate_properties(ctx, &id, &class);
    let table = lua.create_table()?;
    for key in candidates {
        let is_hidden = is_reflected_hidden(&class, &key)
            || schema_marks_hidden(ctx, &class, &key)
            || scriptable(ctx, &id, &class, &key, lua) == Some(false);
        if !is_hidden {
            continue;
        }
        if key == "Tags" {
            let tags_opt = ctx.borrow().nodes.with_node(&id, |node| {
                node.collection_tags_known
                    .then(|| node.collection_tags.join("\0"))
            });
            if let Some(Some(bytes)) = tags_opt {
                table.raw_set("Tags", lua.create_string(bytes.as_bytes())?)?;
            }
            continue;
        }
        let canonical = canonical_hidden_property(&class, &key);
        let json_opt = world::get_property(ctx, &id, &canonical)
            .ok()
            .or_else(|| fallback_property_default(ctx, &id, &class, &canonical));
        if let Some(json_val) = json_opt {
            if let Ok(lua_val) = world::value_from_json(lua, ctx, &json_val) {
                if !matches!(lua_val, Value::Nil) {
                    table.raw_set(key.as_str(), lua_val)?;
                }
            }
        }
    }
    Ok(Value::Table(table))
}

pub fn install(lua: &Lua, ctx: &WorldRef) -> mlua::Result<()> {
    world::register_keyed_setter(ctx, "NetworkOwnerV3", |_, ctx, id, _, _| {
        if world::is_a(ctx, id, "BasePart") {
            Err(mlua::Error::RuntimeError(
                "property 'NetworkOwnerV3' is read-only in this snapshot".into(),
            ))
        } else {
            Ok(false)
        }
    });

    let globals = lua.globals();
    let set_executor_global = |name: &str, function: Function| -> mlua::Result<()> {
        super::closures::mark_executor_closure(lua, &function)?;
        globals.set(name, function)
    };

    for name in [
        "gethiddenproperty",
        "sethiddenproperty",
        "isscriptable",
        "setscriptable",
    ] {
        let weak = Rc::downgrade(ctx);
        let function = lua.create_function(move |lua, args: MultiValue| {
            let ctx = weak
                .upgrade()
                .ok_or_else(|| mlua::Error::RuntimeError("world has been released".into()))?;
            match name {
                "gethiddenproperty" => hidden_get(lua, &ctx, args),
                "sethiddenproperty" => Ok(MultiValue::from_vec(vec![Value::Boolean(hidden_set(
                    lua, &ctx, args,
                )?)])),
                "isscriptable" => Ok(MultiValue::from_vec(vec![is_scriptable(lua, &ctx, args)?])),
                "setscriptable" => Ok(MultiValue::from_vec(vec![set_scriptability(
                    lua, &ctx, args,
                )?])),
                _ => unreachable!(),
            }
        })?;
        set_executor_global(name, function)?;
    }
    let weak = Rc::downgrade(ctx);
    for name in [
        "setcallbackvalue",
        "setcallbackfunction",
        "setcallbackmember",
    ] {
        let weak = weak.clone();
        set_executor_global(
            name,
            lua.create_function(move |lua, args: MultiValue| {
                callbacks_set(
                    lua,
                    &weak.upgrade().ok_or_else(|| {
                        mlua::Error::RuntimeError("world has been released".into())
                    })?,
                    args,
                )
            })?,
        )?;
    }
    for name in [
        "getcallbackvalue",
        "getcallbackfunction",
        "getcallbackmember",
    ] {
        let weak = weak.clone();
        set_executor_global(
            name,
            lua.create_function(move |lua, args: MultiValue| {
                callbacks_get(
                    lua,
                    &weak.upgrade().ok_or_else(|| {
                        mlua::Error::RuntimeError("world has been released".into())
                    })?,
                    args,
                )
            })?,
        )?;
    }
    let weak = Rc::downgrade(ctx);
    set_executor_global(
        "setcallbackthread",
        lua.create_function(move |lua, args: MultiValue| {
            set_callback_thread(
                lua,
                &weak
                    .upgrade()
                    .ok_or_else(|| mlua::Error::RuntimeError("world has been released".into()))?,
                args,
            )
        })?,
    )?;
    let weak = Rc::downgrade(ctx);
    set_executor_global(
        "getcallbackthread",
        lua.create_function(move |lua, args: MultiValue| {
            get_callback_thread(
                lua,
                &weak
                    .upgrade()
                    .ok_or_else(|| mlua::Error::RuntimeError("world has been released".into()))?,
                args,
            )
        })?,
    )?;
    for name in ["getinstancelist", "getinstancecache"] {
        let weak = Rc::downgrade(ctx);
        set_executor_global(
            name,
            lua.create_function(move |lua, args: MultiValue| {
                if !args.is_empty() {
                    return Err(mlua::Error::RuntimeError(format!(
                        "{name} takes no arguments"
                    )));
                }
                instance_cache(
                    lua,
                    &weak.upgrade().ok_or_else(|| {
                        mlua::Error::RuntimeError("world has been released".into())
                    })?,
                )
            })?,
        )?;
    }
    for name in ["getnetworkowner", "isnetworkowner"] {
        let weak = Rc::downgrade(ctx);
        set_executor_global(
            name,
            lua.create_function(move |_, args: MultiValue| {
                network_owner(
                    &weak.upgrade().ok_or_else(|| {
                        mlua::Error::RuntimeError("world has been released".into())
                    })?,
                    name,
                    args,
                )
            })?,
        )?;
    }
    for name in ["getsimulationradius", "getsimradius"] {
        let weak = Rc::downgrade(ctx);
        set_executor_global(
            name,
            lua.create_function(move |_, args: MultiValue| {
                if !args.is_empty() {
                    return Err(mlua::Error::RuntimeError(format!(
                        "{name} takes no arguments"
                    )));
                }
                Ok(simulation_radius(&weak.upgrade().ok_or_else(|| {
                    mlua::Error::RuntimeError("world has been released".into())
                })?)?)
            })?,
        )?;
    }
    for name in ["setsimulationradius", "setsimradius"] {
        let weak = Rc::downgrade(ctx);
        set_executor_global(
            name,
            lua.create_function(move |_, args: MultiValue| {
                set_simulation_radius(
                    &weak.upgrade().ok_or_else(|| {
                        mlua::Error::RuntimeError("world has been released".into())
                    })?,
                    name,
                    args,
                )
            })?,
        )?;
    }
    let weak = Rc::downgrade(ctx);
    set_executor_global(
        "getproperties",
        lua.create_function(move |lua, args: MultiValue| {
            get_properties(
                lua,
                &weak
                    .upgrade()
                    .ok_or_else(|| mlua::Error::RuntimeError("world has been released".into()))?,
                "getproperties",
                args,
            )
        })?,
    )?;
    let weak = Rc::downgrade(ctx);
    set_executor_global(
        "gethiddenproperties",
        lua.create_function(move |lua, args: MultiValue| {
            get_hidden_properties(
                lua,
                &weak
                    .upgrade()
                    .ok_or_else(|| mlua::Error::RuntimeError("world has been released".into()))?,
                "gethiddenproperties",
                args,
            )
        })?,
    )?;
    let weak = Rc::downgrade(ctx);
    set_executor_global(
        "clonereference",
        lua.create_function(move |lua, value: Value| {
            let ctx = weak
                .upgrade()
                .ok_or_else(|| mlua::Error::RuntimeError("world has been released".into()))?;
            let id = checked_instance(&value, &ctx)?;
            world::instance(lua, &ctx, &id)
        })?,
    )?;
    super::instance_cache::install(lua, ctx)?;
    for name in [
        "cloneref",
        "compareinstances",
        "getinstances",
        "getnilinstances",
        "getscripts",
    ] {
        if let Ok(func) = globals.get::<Function>(name) {
            super::closures::mark_executor_closure(lua, &func)?;
        }
    }
    if let Ok(cache) = globals.get::<mlua::Table>("cache") {
        for name in ["invalidate", "iscached", "replace"] {
            if let Ok(func) = cache.get::<Function>(name) {
                super::closures::mark_executor_closure(lua, &func)?;
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rust_host::scheduler::{self, Scheduler};
    use serde_json::json;

    fn full_setup(snapshot: Json) -> (Lua, WorldRef) {
        let world = Rc::new(RefCell::new(
            world::World::from_snapshot(&snapshot, None).unwrap(),
        ));
        let lua = Lua::new();
        let sched = Rc::new(RefCell::new(Scheduler::new()));
        scheduler::install(&lua, &sched).unwrap();
        crate::rust_host::install_bindings(&lua, &world).unwrap();
        (lua, world)
    }

    #[test]
    fn new_executor_globals_are_marked_cclosures_and_excluded_from_getrenv() {
        let snapshot = json!({
            "version": 1,
            "sequence": 1,
            "local_player": "plr",
            "services": { "Workspace": "ws", "Players": "players" },
            "nodes": [
                {"id": "game", "class_name": "DataModel", "name": "game", "server_owned": true},
                {"id": "ws", "class_name": "Workspace", "name": "Workspace", "parent": "game", "server_owned": true},
                {"id": "players", "class_name": "Players", "name": "Players", "parent": "game", "server_owned": true, "properties": {"LocalPlayer": {"$ref": "plr"}}},
                {"id": "plr", "class_name": "Player", "name": "Tester", "parent": "players", "server_owned": true, "properties": {"UserId": 42}}
            ]
        });
        let (lua, _world) = full_setup(snapshot);
        lua.load(
            r#"
            for _, name in ipairs({
                "setsimulationradius",
                "setsimradius",
                "getsimulationradius",
                "getsimradius",
                "getproperties",
                "gethiddenproperties",
            }) do
                local fn_val = getgenv()[name]
                assert(type(fn_val) == "function", "missing global: " .. name)
                assert(isexecutorclosure(fn_val) == true, "not executor closure: " .. name)
                assert(iscclosure(fn_val) == true, "not cclosure: " .. name)
                assert(getrenv()[name] == nil, "leaked into getrenv: " .. name)
            end
        "#,
        )
        .exec()
        .unwrap();
    }

    #[test]
    fn setsimulationradius_and_hidden_property_helpers_clamp_and_update_state() {
        let snapshot = json!({
            "version": 1,
            "sequence": 1,
            "local_player": "plr",
            "services": { "Workspace": "ws", "Players": "players" },
            "nodes": [
                {"id": "game", "class_name": "DataModel", "name": "game", "server_owned": true},
                {"id": "ws", "class_name": "Workspace", "name": "Workspace", "parent": "game", "server_owned": true, "properties": {"Gravity": 196.2}},
                {"id": "players", "class_name": "Players", "name": "Players", "parent": "game", "server_owned": true, "properties": {"LocalPlayer": {"$ref": "plr"}}},
                {"id": "plr", "class_name": "Player", "name": "Tester", "parent": "players", "server_owned": true, "properties": {"UserId": 42}},
                {"id": "srv_part", "class_name": "Part", "name": "ServerPart", "parent": "ws", "server_owned": true, "properties": {"Anchored": false}}
            ]
        });
        let (lua, _world) = full_setup(snapshot);
        lua.load(
            r#"
            local lp = game:GetService("Players").LocalPlayer
            local part = workspace:FindFirstChild("ServerPart")

            -- Default SimulationRadius when omitted from snapshot
            assert(getsimulationradius() == 1000)
            local init_sim, sim_hidden = gethiddenproperty(lp, "SimulationRadius")
            assert(init_sim == 1000 and sim_hidden == true)
            local init_max, max_hidden = gethiddenproperty(lp, "MaximumSimulationRadius")
            assert(init_max == 1000 and max_hidden == true)

            -- Explicit radius and maxRadius
            setsimulationradius(500, 1500)
            assert(getsimulationradius() == 500 and getsimradius() == 500)
            assert((gethiddenproperty(lp, "SimulationRadius")) == 500)
            assert((gethiddenproperty(lp, "MaximumSimulationRadius")) == 1500)

            -- Single-argument call bumps MaximumSimulationRadius when >= existing max
            setsimradius(2500)
            assert(getsimulationradius() == 2500)
            assert((gethiddenproperty(lp, "MaximumSimulationRadius")) == 2500)

            -- math.huge clamps to finite 1e9
            setsimulationradius(math.huge, math.huge)
            local huge_sim = getsimulationradius()
            assert(huge_sim == 1e9)
            assert((gethiddenproperty(lp, "SimulationRadius")) == 1e9)
            assert((gethiddenproperty(lp, "MaximumSimulationRadius")) == 1e9)

            -- sethiddenproperty on Player also clamps math.huge
            assert(sethiddenproperty(lp, "SimulationRadius", 750) == true)
            assert(getsimulationradius() == 750)
            assert(sethiddenproperty(lp, "MaximumSimulationRadius", math.huge) == true)
            assert((gethiddenproperty(lp, "MaximumSimulationRadius")) == 1e9)

            -- Validation errors for NaN, negative, non-numeric, and wrong arity
            assert(not pcall(function() setsimulationradius() end))
            assert(not pcall(function() setsimulationradius(1, 2, 3) end))
            assert(not pcall(function() setsimulationradius(0/0) end))
            assert(not pcall(function() setsimulationradius(-1) end))
            assert(not pcall(function() setsimulationradius(-math.huge) end))
            assert(not pcall(function() setsimulationradius("1000") end))
            assert(not pcall(function() sethiddenproperty(lp, "SimulationRadius", -5) end))
            assert(not pcall(function() sethiddenproperty(lp, "SimulationRadius", 0/0) end))

            -- Workspace.FallenPartsDestroyHeight and BasePart Massless / RootPriority
            local fpdh, fpdh_hidden = gethiddenproperty(workspace, "FallenPartsDestroyHeight")
            assert(fpdh == -500 and fpdh_hidden == false)
            sethiddenproperty(workspace, "FallenPartsDestroyHeight", -50000)
            assert((gethiddenproperty(workspace, "FallenPartsDestroyHeight")) == -50000)

            local massless = gethiddenproperty(part, "Massless")
            assert(massless == false)
            sethiddenproperty(part, "Massless", true)
            assert((gethiddenproperty(part, "Massless")) == true)

            local prio = gethiddenproperty(part, "RootPriority")
            assert(prio == 0)
            sethiddenproperty(part, "RootPriority", 42)
            assert((gethiddenproperty(part, "RootPriority")) == 42)
            assert(not pcall(function() sethiddenproperty(part, "RootPriority", 200) end))
        "#,
        )
        .exec()
        .unwrap();
    }

    #[test]
    fn isnetworkowner_supports_multihop_assembly_roots_and_offline_local_parts() {
        // 1. Replicated world: multi-hop PhysicsRepRootPart -> AssemblyRootPart and welded child
        let rep_snapshot = json!({
            "version": 1,
            "sequence": 1,
            "services": { "Workspace": "ws", "Players": "players" },
            "nodes": [
                {"id": "game", "class_name": "DataModel", "name": "game", "server_owned": true},
                {"id": "ws", "class_name": "Workspace", "name": "Workspace", "parent": "game", "server_owned": true},
                {"id": "terrain", "class_name": "Terrain", "name": "Terrain", "parent": "ws", "server_owned": true, "properties": {"Anchored": true, "NetworkOwnerV3": 1}},
                {"id": "players", "class_name": "Players", "name": "Players", "parent": "game", "server_owned": true, "properties": {"LocalPlayer": {"$ref": "lp"}}},
                {"id": "lp", "class_name": "Player", "name": "LP", "parent": "players", "server_owned": true, "properties": {"UserId": 1, "Character": {"$ref": "char"}}},
                {"id": "char", "class_name": "Model", "name": "LP", "parent": "ws", "server_owned": true, "properties": {"PrimaryPart": {"$ref": "hrp"}}},
                {"id": "hrp", "class_name": "Part", "name": "HumanoidRootPart", "parent": "char", "server_owned": true, "properties": {"Anchored": false, "NetworkOwnerV3": 9, "Size": {"$vector3": [2, 2, 1]}}},
                {"id": "sub_root", "class_name": "Part", "name": "SubRoot", "parent": "char", "server_owned": true, "properties": {"Anchored": false, "AssemblyRootPart": {"$ref": "hrp"}, "Size": {"$vector3": [1, 1, 1]}}},
                {"id": "leaf_rep", "class_name": "Part", "name": "LeafRep", "parent": "char", "server_owned": true, "properties": {"Anchored": false, "PhysicsRepRootPart": {"$ref": "sub_root"}, "Size": {"$vector3": [1, 1, 1]}}}
            ]
        });
        let (lua_rep, _world_rep) = full_setup(rep_snapshot);
        lua_rep
            .load(
                r#"
            local char = workspace:FindFirstChild("LP")
            local sub_root = char:FindFirstChild("SubRoot")
            local leaf_rep = char:FindFirstChild("LeafRep")
            assert(isnetworkowner(sub_root) == true)
            assert(isnetworkowner(leaf_rep) == true)

            -- Welded attachment onto sub_root inherits assembly root's NetworkOwnerV3
            local addon = Instance.new("Part")
            addon.Anchored = false
            addon.Size = Vector3.new(1, 1, 1)
            addon.Parent = workspace
            local weld = Instance.new("WeldConstraint")
            weld.Part0 = addon
            weld.Part1 = sub_root
            weld.Parent = workspace
            assert(isnetworkowner(addon) == true)
        "#,
            )
            .exec()
            .unwrap();

        // 2. Offline / standalone snapshot without replicated NetworkOwnerV3: local unanchored parts are owned
        let offline_snapshot = json!({
            "version": 1,
            "sequence": 1,
            "local_player": "lp",
            "services": { "Workspace": "ws", "Players": "players" },
            "nodes": [
                {"id": "game", "class_name": "DataModel", "name": "game", "server_owned": true},
                {"id": "ws", "class_name": "Workspace", "name": "Workspace", "parent": "game", "server_owned": true},
                {"id": "players", "class_name": "Players", "name": "Players", "parent": "game", "server_owned": true, "properties": {"LocalPlayer": {"$ref": "lp"}}},
                {"id": "lp", "class_name": "Player", "name": "LP", "parent": "players", "server_owned": true, "properties": {"UserId": 1}},
                {"id": "srv_unowned", "class_name": "Part", "name": "SrvPart", "parent": "ws", "server_owned": true, "properties": {"Anchored": false}}
            ]
        });
        let (lua_off, _world_off) = full_setup(offline_snapshot);
        lua_off
            .load(
                r#"
            local srv = workspace:FindFirstChild("SrvPart")
            assert(isnetworkowner(srv) == false)

            local p = Instance.new("Part")
            p.Anchored = false
            p.Parent = workspace
            assert(isnetworkowner(p) == true)

            p.Anchored = true
            assert(isnetworkowner(p) == false)
        "#,
            )
            .exec()
            .unwrap();
    }

    #[test]
    fn getproperties_and_gethiddenproperties_enumerate_scriptable_and_hidden_fields() {
        let snapshot = json!({
            "version": 1,
            "sequence": 1,
            "local_player": "plr",
            "services": { "Workspace": "ws", "Players": "players" },
            "nodes": [
                {"id": "game", "class_name": "DataModel", "name": "game", "server_owned": true},
                {"id": "ws", "class_name": "Workspace", "name": "Workspace", "parent": "game", "server_owned": true, "properties": {"Gravity": 196.2}},
                {"id": "players", "class_name": "Players", "name": "Players", "parent": "game", "server_owned": true, "properties": {"LocalPlayer": {"$ref": "plr"}}},
                {"id": "plr", "class_name": "Player", "name": "Tester", "parent": "players", "server_owned": true, "properties": {"UserId": 99, "SimulationRadius": 256}},
                {"id": "part", "class_name": "Part", "name": "OwnedPart", "parent": "ws", "server_owned": true, "collection_tags": ["alpha", "beta"], "collection_tags_known": true, "properties": {"Anchored": false, "NetworkOwnerV3": 7}}
            ]
        });
        let (lua, _world) = full_setup(snapshot);
        lua.load(
            r#"
            local part = workspace:FindFirstChild("OwnedPart")
            local props = getproperties(part)
            assert(props.Name == "OwnedPart")
            assert(props.ClassName == "Part")
            assert(props.Parent == workspace)
            assert(props.Anchored == false)
            assert(props.Massless == false)
            assert(props.RootPriority == 0)
            assert(props.NetworkOwnerV3 == nil)

            local hidden = gethiddenproperties(part)
            assert(hidden.NetworkOwnerV3 == 7)
            assert(hidden.Tags == "alpha\0beta")
            assert(hidden.formFactorRaw == nil)
            assert(hidden.Name == nil)

            local local_part = Instance.new("Part")
            assert(gethiddenproperties(local_part).formFactorRaw == Enum.FormFactor.Brick)

            local fire = Instance.new("Fire")
            fire.Heat = 12
            local fire_props = getproperties(fire)
            assert(fire_props.Name == "Fire" and fire_props.Heat == 12 and fire_props.Size == 5)
            assert(fire_props.size_xml == nil)
            local fire_hidden = gethiddenproperties(fire)
            assert(fire_hidden.size_xml == 5)

            local lp = game:GetService("Players").LocalPlayer
            local lp_hidden = gethiddenproperties(lp)
            assert(lp_hidden.SimulationRadius == 256)
            assert(lp_hidden.MaximumSimulationRadius == 1000)

            assert(not pcall(function() getproperties() end))
            assert(not pcall(function() getproperties(123) end))
            assert(not pcall(function() gethiddenproperties() end))
            assert(not pcall(function() gethiddenproperties("bad") end))
            local dead = Instance.new("Part")
            dead:Destroy()
            assert(not pcall(function() getproperties(dead) end))
            assert(not pcall(function() gethiddenproperties(dead) end))
        "#,
        )
        .exec()
        .unwrap();
    }
}
