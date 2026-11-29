//! Local Instance wrapper/cache compatibility helpers.
//!
//! Cache state is confined to the current Luau VM and uses weak values, so it
//! canonicalizes wrappers without extending their lifetime or fabricating
//! nodes outside the supplied world snapshot.

use super::world::{self, World, WorldRef};
use mlua::{Lua, MultiValue, Table, Value};
use std::{collections::HashSet, rc::Rc};

fn expect_instance(value: &Value, ctx: &WorldRef) -> mlua::Result<String> {
    if !world::instance_belongs_to(value, ctx) {
        return Err(mlua::Error::RuntimeError(
            "expected Instance from this world".into(),
        ));
    }
    world::instance_id(value).ok_or_else(|| mlua::Error::RuntimeError("expected Instance".into()))
}

fn args2(args: MultiValue, name: &str) -> mlua::Result<(Value, Value)> {
    let args: Vec<Value> = args.into_iter().collect();
    if args.len() != 2 {
        return Err(mlua::Error::RuntimeError(format!(
            "{name} expects two Instances"
        )));
    }
    Ok((args[0].clone(), args[1].clone()))
}

fn is_descendant_of(world: &World, id: &str, ancestor: &str) -> bool {
    let mut current = world.nodes.parent(id).flatten();
    let mut visited: Option<HashSet<String>> = None;
    for depth in 0..world.nodes.len().saturating_add(1) {
        let Some(parent) = current else { return false };
        if parent == ancestor {
            return true;
        }
        let next = world.nodes.parent(&parent).flatten();
        if depth >= 8 && !visited.get_or_insert_with(HashSet::new).insert(parent) {
            return false;
        }
        current = next;
    }
    false
}

fn enumerate(lua: &Lua, ctx: &WorldRef, mode: u8) -> mlua::Result<Table> {
    let matched: Vec<String> = {
        let world = ctx.borrow();
        let core_roots: [Option<&str>; 2] = if mode == 2 {
            [
                world.services.get("CoreGui").map(String::as_str),
                world.services.get("CorePackages").map(String::as_str),
            ]
        } else {
            [None, None]
        };
        world
            .header_order()
            .filter(|id| {
                if !world.nodes.is_live(id) {
                    return false;
                }
                match mode {
                    1 => world.nodes.live_parent(id).is_none(),
                    2 => {
                        let is_script = world.nodes.class_name(id).is_some_and(|class| {
                            matches!(class, "ModuleScript" | "LocalScript" | "Script")
                        });
                        if !is_script {
                            return false;
                        }
                        !core_roots
                            .iter()
                            .flatten()
                            .any(|root| is_descendant_of(&world, id, root))
                    }
                    _ => true,
                }
            })
            .map(str::to_owned)
            .collect()
    };
    let table = lua.create_table_with_capacity(matched.len(), 0)?;
    let mut count = 0;
    for id in &matched {
        let value = world::instance(lua, ctx, id)?;
        if !matches!(value, Value::UserData(_)) {
            continue;
        }
        count += 1;
        table.raw_set(count, value)?;
    }
    Ok(table)
}

pub fn install(lua: &Lua, ctx: &WorldRef) -> mlua::Result<()> {
    let globals = lua.globals();
    let cloneref =
        lua.create_function(|lua, value: Value| world::clone_instance_reference(lua, &value))?;
    super::closures::mark_executor_closure(lua, &cloneref)?;
    globals.set("cloneref", cloneref.clone())?;

    let compareinstances = lua.create_function(|_, args: MultiValue| {
        let (left, right) = args2(args, "compareinstances")?;
        world::compare_instance_references(&left, &right)
    })?;
    super::closures::mark_executor_closure(lua, &compareinstances)?;
    globals.set("compareinstances", compareinstances.clone())?;

    let cache = lua.create_table()?;
    let weak = Rc::downgrade(ctx);
    let invalidate = lua.create_function(move |lua, value: Value| {
        let ctx = weak
            .upgrade()
            .ok_or_else(|| mlua::Error::RuntimeError("world has been released".into()))?;
        let id = expect_instance(&value, &ctx)?;
        world::instance_cache_table(lua, &ctx)?.raw_set(id, Value::Nil)
    })?;
    super::closures::mark_executor_closure(lua, &invalidate)?;
    cache.set("invalidate", invalidate)?;

    let weak = Rc::downgrade(ctx);
    let iscached = lua.create_function(move |lua, value: Value| {
        let ctx = weak
            .upgrade()
            .ok_or_else(|| mlua::Error::RuntimeError("world has been released".into()))?;
        let id = expect_instance(&value, &ctx)?;
        let cached: Value = world::instance_cache_table(lua, &ctx)?.raw_get(id)?;
        Ok(!matches!(cached, Value::Nil))
    })?;
    super::closures::mark_executor_closure(lua, &iscached)?;
    cache.set("iscached", iscached.clone())?;
    cache.set("cached", iscached)?;

    let weak = Rc::downgrade(ctx);
    let replace = lua.create_function(move |lua, args: MultiValue| {
        let ctx = weak
            .upgrade()
            .ok_or_else(|| mlua::Error::RuntimeError("world has been released".into()))?;
        let (original, replacement) = args2(args, "cache.replace")?;
        let id = expect_instance(&original, &ctx)?;
        if !world::instance_belongs_to(&replacement, &ctx) {
            return Err(mlua::Error::RuntimeError(
                "replacement must belong to the same world".into(),
            ));
        }
        world::instance_cache_table(lua, &ctx)?.raw_set(id, replacement)
    })?;
    super::closures::mark_executor_closure(lua, &replace)?;
    cache.set("replace", replace)?;
    cache.set("cloneref", cloneref)?;
    cache.set("compareinstances", compareinstances)?;
    globals.set("cache", cache)?;

    for (name, mode) in [
        ("getinstances", 0),
        ("getnilinstances", 1),
        ("getscripts", 2),
    ] {
        let weak = Rc::downgrade(ctx);
        let func = lua.create_function(move |lua, _: MultiValue| {
            let ctx = weak
                .upgrade()
                .ok_or_else(|| mlua::Error::RuntimeError("world has been released".into()))?;
            enumerate(lua, &ctx, mode)
        })?;
        super::closures::mark_executor_closure(lua, &func)?;
        globals.set(name, func)?;
    }
    Ok(())
}

#[cfg(test)]
#[path = "instance_cache_tests.rs"]
mod tests;
