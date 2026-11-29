//! World-space point velocity and BasePart impulse methods.
use super::*;

pub(super) fn motion_vector(value: &Json, label: &str) -> mlua::Result<[f64; 3]> {
    let raw = value
        .get("$vector3")
        .and_then(Json::as_array)
        .filter(|v| v.len() == 3)
        .ok_or_else(|| err(format!("{label} is unavailable")))?;
    let mut out = [0.; 3];
    for (index, component) in raw.iter().enumerate() {
        out[index] = component
            .as_f64()
            .filter(|v| v.is_finite() && v.abs() <= f32::MAX as f64)
            .ok_or_else(|| err(format!("{label} must be a finite Vector3")))?;
    }
    Ok(out)
}

fn finite_vector_arg(value: Option<&Value>, label: &str) -> mlua::Result<[f64; 3]> {
    let Some(Value::Vector(v)) = value else {
        return Err(err(format!("{label} requires a finite Vector3")));
    };
    let out = [v.x() as f64, v.y() as f64, v.z() as f64];
    if out.iter().any(|c| !c.is_finite()) {
        return Err(err(format!("{label} requires a finite Vector3")));
    }
    Ok(out)
}

fn resolve_impulse_assembly(
    ctx: &WorldRef,
    id: &str,
    label: &str,
) -> mlua::Result<(String, Vec<String>, bool)> {
    if !ctx.borrow().nodes.is_live(id) || !world::is_a(ctx, id, "BasePart") {
        return Err(err(format!("{label} requires a live BasePart")));
    }
    let members = mass_assembly_members(ctx, id).unwrap_or_default();
    let mut all = members.clone();
    all.push(id.to_owned());
    for part in &all {
        if world::get_property(ctx, part, "Anchored")
            .ok()
            .and_then(|v| v.as_bool())
            == Some(true)
        {
            return Ok((id.to_owned(), members, true));
        }
    }
    let root = mass_assembly_root(ctx, &members, id).unwrap_or_else(|_| id.to_owned());
    Ok((root, members, false))
}

fn effective_assembly_mass(ctx: &WorldRef, source: &str) -> Option<f64> {
    if let Ok(val) = mass_assembly_value(ctx, source, "AssemblyMass") {
        if val.get("$number").and_then(Json::as_str) == Some("inf") {
            return None;
        }
        if let Some(m) = val.as_f64().filter(|m| m.is_finite() && *m > 0.) {
            return Some(m);
        }
    }
    if let Ok(m) = part_mass_properties::read(ctx, source) {
        if m.is_finite() && m > 0. {
            return Some(m);
        }
    }
    if let Ok(val) = world::get_property(ctx, source, "Mass") {
        if let Some(m) = val.as_f64().filter(|m| m.is_finite() && *m > 0.) {
            return Some(m);
        }
    }
    let size = part_mass_properties::size(ctx, source).unwrap_or([4.0, 1.0, 2.0]);
    let fallback = (size[0] * size[1] * size[2] * 0.7).max(1e-4);
    Some(fallback)
}

fn effective_center_of_mass(ctx: &WorldRef, source: &str) -> [f64; 3] {
    if let Ok(val) = mass_assembly_value(ctx, source, "AssemblyCenterOfMass") {
        if let Ok(center) = motion_vector(&val, "AssemblyCenterOfMass") {
            return center;
        }
    }
    if let Ok(center) = mass_world_center(ctx, source) {
        return center;
    }
    if let Ok(cf) = world::get_property(ctx, source, "CFrame") {
        if let Ok(frame) = read_frame(&cf) {
            return frame.position;
        }
    }
    if let Ok(pos) = world::get_property(ctx, source, "Position") {
        if let Ok(v) = motion_vector(&pos, "Position") {
            return v;
        }
    }
    [0.0; 3]
}

fn angular_velocity_delta_from_impulse(
    ctx: &WorldRef,
    source: &str,
    members: &[String],
    impulse: [f64; 3],
) -> mlua::Result<[f64; 3]> {
    // Accumulate rigid assembly inertia tensor about center of mass (with clean
    // cuboid fallback if a partial snapshot omits primitive shape/material).
    let mut all = members.to_vec();
    all.push(source.to_owned());
    let mut total_mass = 0.0;
    let mut center = [0.0; 3];
    let mut cov = [[0.0; 3]; 3];

    for part in &all {
        if part != source
            && world::get_property(ctx, part, "Massless")
                .ok()
                .and_then(|v| v.as_bool())
                == Some(true)
        {
            continue;
        }
        let mass = part_mass_properties::read(ctx, part)
            .ok()
            .or_else(|| {
                world::get_property(ctx, part, "Mass")
                    .ok()
                    .and_then(|v| v.as_f64())
                    .filter(|m| m.is_finite() && *m > 0.0)
            })
            .unwrap_or_else(|| {
                let s = part_mass_properties::size(ctx, part).unwrap_or([4.0, 1.0, 2.0]);
                (s[0] * s[1] * s[2] * 0.7).max(1e-4)
            });
        if mass <= 0.0 {
            continue;
        }
        let s = part_mass_properties::size(ctx, part)
            .ok()
            .filter(|s| s.iter().all(|v| v.is_finite() && *v > 0.0))
            .unwrap_or([4.0, 1.0, 2.0]);
        let shape = part_mass_properties::shape(ctx, part).unwrap_or(1);
        let mut local_c = [[0.0; 3]; 3];
        let mut local_offset = [0.0; 3];
        match shape {
            0 => {
                let r = s[0].min(s[1]).min(s[2]) / 2.0;
                for i in 0..3 {
                    local_c[i][i] = r * r / 5.0;
                }
            }
            2 => {
                let r = s[1].min(s[2]) / 2.0;
                local_c[0][0] = s[0] * s[0] / 12.0;
                local_c[1][1] = r * r / 4.0;
                local_c[2][2] = r * r / 4.0;
            }
            3 => {
                local_offset = [0.0, -s[1] / 6.0, s[2] / 6.0];
                local_c[0][0] = s[0] * s[0] / 12.0;
                local_c[1][1] = s[1] * s[1] / 18.0;
                local_c[2][2] = s[2] * s[2] / 18.0;
                local_c[1][2] = s[1] * s[2] / 36.0;
                local_c[2][1] = local_c[1][2];
            }
            _ => {
                local_c[0][0] = s[0] * s[0] / 12.0;
                local_c[1][1] = s[1] * s[1] / 12.0;
                local_c[2][2] = s[2] * s[2] / 12.0;
            }
        }
        let (pos, rot) = world::get_property(ctx, part, "CFrame")
            .ok()
            .and_then(|cf| read_frame(&cf).ok())
            .map(|f| (f.position, f.rotation))
            .unwrap_or(([0.0; 3], [1.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 1.0]));
        let world_pos = [
            pos[0] + rot[0] * local_offset[0] + rot[1] * local_offset[1] + rot[2] * local_offset[2],
            pos[1] + rot[3] * local_offset[0] + rot[4] * local_offset[1] + rot[5] * local_offset[2],
            pos[2] + rot[6] * local_offset[0] + rot[7] * local_offset[1] + rot[8] * local_offset[2],
        ];
        let world_c: [[f64; 3]; 3] = std::array::from_fn(|i| {
            std::array::from_fn(|j| {
                (0..3)
                    .flat_map(|a| (0..3).map(move |b| rot[3 * i + a] * local_c[a][b] * rot[3 * j + b]))
                    .sum()
            })
        });
        let next_mass = total_mass + mass;
        let delta = [
            world_pos[0] - center[0],
            world_pos[1] - center[1],
            world_pos[2] - center[2],
        ];
        let w_parallel = mass * (total_mass / next_mass);
        for i in 0..3 {
            for j in 0..3 {
                cov[i][j] += w_parallel * delta[i] * delta[j] + mass * world_c[i][j];
            }
        }
        for i in 0..3 {
            center[i] += delta[i] * (mass / next_mass);
        }
        total_mass = next_mass;
    }

    if total_mass <= 0.0 || !total_mass.is_finite() {
        return Ok([0.0; 3]);
    }
    let tensor: [[f64; 3]; 3] = std::array::from_fn(|i| {
        std::array::from_fn(|j| {
            if i == j {
                (0..3).filter(|k| *k != i).map(|k| cov[k][k]).sum()
            } else {
                -cov[i][j]
            }
        })
    });

    // Solve I * d_omega = impulse via scaled Cholesky decomposition.
    let scale = tensor.iter().flatten().fold(0.0_f64, |acc, v| acc.max(v.abs()));
    if scale <= 0.0 || !scale.is_finite() {
        return Ok([0.0; 3]);
    }
    let mut l = [[0.0; 3]; 3];
    for i in 0..3 {
        for j in 0..=i {
            let v = tensor[i][j] / scale - (0..j).map(|k| l[i][k] * l[j][k]).sum::<f64>();
            l[i][j] = if i == j {
                if v <= 0.0 || !v.is_finite() {
                    return Err(err("assembly inertia is not positive definite"));
                }
                v.sqrt()
            } else {
                v / l[j][j]
            };
        }
    }
    let mut y = [0.0; 3];
    for i in 0..3 {
        y[i] = (impulse[i] / scale - (0..i).map(|j| l[i][j] * y[j]).sum::<f64>()) / l[i][i];
    }
    let mut x = [0.0; 3];
    for i in (0..3).rev() {
        x[i] = (y[i] - (i + 1..3).map(|j| l[j][i] * x[j]).sum::<f64>()) / l[i][i];
    }
    Ok(x)
}

fn current_motion_or_zero(ctx: &WorldRef, id: &str, key: &str) -> mlua::Result<[f64; 3]> {
    match world::get_property(ctx, id, key) {
        Ok(val) => motion_vector(&val, key),
        Err(_) => Ok([0.0; 3]),
    }
}

fn apply_impulse(lua: &Lua, ctx: &WorldRef, id: &str, args: MultiValue) -> mlua::Result<MultiValue> {
    if args.len() != 1 {
        return Err(err("ApplyImpulse expects one Vector3"));
    }
    let impulse = finite_vector_arg(args.front(), "ApplyImpulse")?;
    let (source, _members, anchored) = resolve_impulse_assembly(ctx, id, "ApplyImpulse")?;
    if anchored {
        return Ok(MultiValue::new());
    }
    let Some(mass) = effective_assembly_mass(ctx, &source) else {
        return Ok(MultiValue::new());
    };
    let current = current_motion_or_zero(ctx, &source, "AssemblyLinearVelocity")?;
    let next = [
        current[0] + impulse[0] / mass,
        current[1] + impulse[1] / mass,
        current[2] + impulse[2] / mass,
    ];
    if next.iter().any(|v| !v.is_finite() || v.abs() > 1.0e6) {
        return Err(err("ApplyImpulse resulting velocity exceeds supported range"));
    }
    crate::rust_host::movement::set_linear_velocity_vec(lua, ctx, &source, next)?;
    Ok(MultiValue::new())
}

fn apply_angular_impulse(
    lua: &Lua,
    ctx: &WorldRef,
    id: &str,
    args: MultiValue,
) -> mlua::Result<MultiValue> {
    if args.len() != 1 {
        return Err(err("ApplyAngularImpulse expects one Vector3"));
    }
    let impulse = finite_vector_arg(args.front(), "ApplyAngularImpulse")?;
    let (source, members, anchored) = resolve_impulse_assembly(ctx, id, "ApplyAngularImpulse")?;
    if anchored {
        return Ok(MultiValue::new());
    }
    let current = current_motion_or_zero(ctx, &source, "AssemblyAngularVelocity")?;
    let delta = angular_velocity_delta_from_impulse(ctx, &source, &members, impulse)?;
    let next = [
        current[0] + delta[0],
        current[1] + delta[1],
        current[2] + delta[2],
    ];
    if next.iter().any(|v| !v.is_finite() || v.abs() > f32::MAX as f64) {
        return Err(err(
            "ApplyAngularImpulse resulting angular velocity exceeds finite Vector3 range",
        ));
    }
    world::set_property(
        lua,
        ctx,
        &source,
        "AssemblyAngularVelocity",
        json!({"$vector3": next}),
    )?;
    Ok(MultiValue::new())
}

fn apply_impulse_at_position(
    lua: &Lua,
    ctx: &WorldRef,
    id: &str,
    args: MultiValue,
) -> mlua::Result<MultiValue> {
    if args.len() != 2 {
        return Err(err("ApplyImpulseAtPosition expects impulse and position Vector3s"));
    }
    let impulse = finite_vector_arg(args.get(0), "ApplyImpulseAtPosition")?;
    let position = finite_vector_arg(args.get(1), "ApplyImpulseAtPosition")?;
    let (source, members, anchored) = resolve_impulse_assembly(ctx, id, "ApplyImpulseAtPosition")?;
    if anchored {
        return Ok(MultiValue::new());
    }
    let Some(mass) = effective_assembly_mass(ctx, &source) else {
        return Ok(MultiValue::new());
    };
    let current_lin = current_motion_or_zero(ctx, &source, "AssemblyLinearVelocity")?;
    let current_ang = current_motion_or_zero(ctx, &source, "AssemblyAngularVelocity")?;
    let com = effective_center_of_mass(ctx, &source);
    let r = [position[0] - com[0], position[1] - com[1], position[2] - com[2]];
    let torque_impulse = [
        r[1] * impulse[2] - r[2] * impulse[1],
        r[2] * impulse[0] - r[0] * impulse[2],
        r[0] * impulse[1] - r[1] * impulse[0],
    ];
    let delta_ang = angular_velocity_delta_from_impulse(ctx, &source, &members, torque_impulse)?;
    let next_lin = [
        current_lin[0] + impulse[0] / mass,
        current_lin[1] + impulse[1] / mass,
        current_lin[2] + impulse[2] / mass,
    ];
    let next_ang = [
        current_ang[0] + delta_ang[0],
        current_ang[1] + delta_ang[1],
        current_ang[2] + delta_ang[2],
    ];
    if next_lin.iter().any(|v| !v.is_finite() || v.abs() > 1.0e6)
        || next_ang
            .iter()
            .any(|v| !v.is_finite() || v.abs() > f32::MAX as f64)
    {
        return Err(err(
            "ApplyImpulseAtPosition resulting velocity exceeds supported range",
        ));
    }
    crate::rust_host::movement::set_linear_velocity_vec(lua, ctx, &source, next_lin)?;
    world::set_property(
        lua,
        ctx,
        &source,
        "AssemblyAngularVelocity",
        json!({"$vector3": next_ang}),
    )?;
    Ok(MultiValue::new())
}

fn at_position(_lua: &Lua, ctx: &WorldRef, id: &str, args: MultiValue) -> mlua::Result<MultiValue> {
    if !ctx.borrow().nodes.is_live(id) || !world::is_a(ctx, id, "BasePart") {
        return Err(err("GetVelocityAtPosition requires a live BasePart"));
    }
    let Some(Value::Vector(position)) = args.front() else {
        return Err(err("GetVelocityAtPosition requires a finite Vector3"));
    };
    let position = [
        position.x() as f64,
        position.y() as f64,
        position.z() as f64,
    ];
    if position.iter().any(|v| !v.is_finite()) {
        return Err(err("GetVelocityAtPosition requires a finite Vector3"));
    }
    // Received members carry their assembly observations. Locally created rigid
    // members use the same root selection as the existing assembly mass APIs.
    let received = ctx
        .borrow()
        .nodes
        .get(id)
        .is_some_and(|node| node.server_owned);
    let source = if received {
        id.to_owned()
    } else {
        mass_assembly_root(ctx, &mass_assembly_members(ctx, id)?, id)?
    };
    let mut linear = motion_vector(
        &world::get_property(ctx, &source, "AssemblyLinearVelocity")?,
        "AssemblyLinearVelocity",
    )?;
    let angular = motion_vector(
        &world::get_property(ctx, &source, "AssemblyAngularVelocity")?,
        "AssemblyAngularVelocity",
    )?;
    if angular.iter().any(|v| *v != 0.) {
        let center = motion_vector(
            &mass_assembly_value(ctx, &source, "AssemblyCenterOfMass")?,
            "AssemblyCenterOfMass",
        )?;
        let offset = [
            position[0] - center[0],
            position[1] - center[1],
            position[2] - center[2],
        ];
        let spin = [
            angular[1] * offset[2] - angular[2] * offset[1],
            angular[2] * offset[0] - angular[0] * offset[2],
            angular[0] * offset[1] - angular[1] * offset[0],
        ];
        for axis in 0..3 {
            linear[axis] += spin[axis];
        }
    }
    if linear
        .iter()
        .any(|v| !v.is_finite() || v.abs() > f32::MAX as f64)
    {
        return Err(err("point velocity exceeds finite Vector3 range"));
    }
    Ok(MultiValue::from_vec(vec![Value::Vector(Vector::new(
        linear[0] as f32,
        linear[1] as f32,
        linear[2] as f32,
    ))]))
}

pub(super) fn install(ctx: &WorldRef) {
    world::register_method(ctx, "BasePart", "GetVelocityAtPosition", at_position);
    world::register_method(ctx, "BasePart", "ApplyImpulse", apply_impulse);
    world::register_method(ctx, "BasePart", "ApplyAngularImpulse", apply_angular_impulse);
    world::register_method(
        ctx,
        "BasePart",
        "ApplyImpulseAtPosition",
        apply_impulse_at_position,
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{engine_world_projection::ProjectionContext, engine_world_view::SharedWorldView};
    use rove_client_core::{schema::Schema, world::WorldStore};
    use std::collections::HashMap;
    #[test]
    fn received_point_query_keeps_unrelated_shared_parts_lazy() {
        let mut nodes = vec![
            json!({"id":"game","class_name":"DataModel","name":"game"}),
            json!({"id":"ws","class_name":"Workspace","name":"Workspace","parent":"game"}),
            json!({"id":"p","class_name":"Part","name":"Part","parent":"ws","properties":{
                "AssemblyLinearVelocity":{"$vector3":[1,2,3]},"AssemblyAngularVelocity":{"$vector3":[0,0,2]},"AssemblyCenterOfMass":{"$vector3":[0,0,0]}
            }}),
        ];
        for i in 0..1000 {
            nodes.push(json!({"id":format!("untouched{i}"),"class_name":"Part","name":"Part","parent":"ws"}));
        }
        let store =
            WorldStore::from_snapshot(&json!({"version":1,"sequence":0,"nodes":nodes})).unwrap();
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
        let view = SharedWorldView::projected(
            store.view(),
            ProjectionContext::new(&schema, HashMap::new()).unwrap(),
        );
        let ctx = Rc::new(RefCell::new(
            world::World::from_snapshot(&json!({"version":1,"sequence":0,"nodes":[]}), Some(&view))
                .unwrap(),
        ));
        let result = at_position(
            &Lua::new(),
            &ctx,
            "p",
            MultiValue::from_vec(vec![Value::Vector(Vector::new(2., 0., 0.))]),
        )
        .unwrap();
        let Value::Vector(v) = result.front().unwrap() else {
            panic!("expected Vector3")
        };
        assert_eq!([v.x(), v.y(), v.z()], [1., 6., 3.]);
        let world = ctx.borrow();
        for i in 0..1000 {
            assert!(world.nodes.peek(&format!("untouched{i}")).is_none());
        }
        assert!(world.effects.get("mutations").is_none());
    }

    #[test]
    fn apply_impulse_methods_update_velocities_and_queue_local_character_intent() {
        let snapshot = json!({
            "version": 1,
            "sequence": 10,
            "local_player": "player",
            "services": {"Workspace": "ws", "Players": "players"},
            "nodes": [
                {"id": "game", "class_name": "DataModel", "name": "game"},
                {"id": "ws", "class_name": "Workspace", "name": "Workspace", "parent": "game", "properties": {"Gravity": 196.2}},
                {"id": "players", "class_name": "Players", "name": "Players", "parent": "game"},
                {"id": "player", "class_name": "Player", "name": "LocalPlayer", "parent": "players", "properties": {"Character": {"$ref": "char"}}},
                {"id": "char", "class_name": "Model", "name": "Character", "parent": "ws", "properties": {"PrimaryPart": {"$ref": "root"}}},
                {"id": "hum", "class_name": "Humanoid", "name": "Humanoid", "parent": "char", "properties": {"Health": 100, "MaxHealth": 100}},
                {"id": "root", "class_name": "Part", "name": "HumanoidRootPart", "parent": "char", "properties": {
                    "Anchored": false,
                    "Massless": false,
                    "Size": {"$vector3": [2.0, 2.0, 1.0]},
                    "Shape": {"$enum": {"type": "PartType", "value": 1}},
                    "CustomPhysicalProperties": {"$physical_properties": [2.5, 0.3, 0.5, 1.0, 1.0]},
                    "CFrame": {"$cframe": {"position": [0.0, 5.0, 0.0], "rotation": [1.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 1.0]}},
                    "AssemblyLinearVelocity": {"$vector3": [0.0, 0.0, 0.0]},
                    "AssemblyAngularVelocity": {"$vector3": [0.0, 0.0, 0.0]}
                }},
                {"id": "box", "class_name": "Part", "name": "Box", "parent": "ws", "properties": {
                    "Anchored": false,
                    "Massless": false,
                    "Size": {"$vector3": [2.0, 2.0, 2.0]},
                    "Shape": {"$enum": {"type": "PartType", "value": 1}},
                    "CustomPhysicalProperties": {"$physical_properties": [1.0, 0.3, 0.5, 1.0, 1.0]},
                    "CFrame": {"$cframe": {"position": [10.0, 5.0, 0.0], "rotation": [1.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 1.0]}},
                    "AssemblyLinearVelocity": {"$vector3": [0.0, 0.0, 0.0]},
                    "AssemblyAngularVelocity": {"$vector3": [0.0, 0.0, 0.0]}
                }},
                {"id": "wall", "class_name": "Part", "name": "Wall", "parent": "ws", "properties": {
                    "Anchored": true,
                    "Size": {"$vector3": [4.0, 4.0, 4.0]},
                    "CFrame": {"$cframe": {"position": [20.0, 2.0, 0.0], "rotation": [1.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 1.0]}},
                    "AssemblyLinearVelocity": {"$vector3": [0.0, 0.0, 0.0]},
                    "AssemblyAngularVelocity": {"$vector3": [0.0, 0.0, 0.0]}
                }}
            ]
        });
        let lua = Lua::new();
        let ctx = Rc::new(RefCell::new(
            world::World::from_snapshot(&snapshot, None).unwrap(),
        ));
        crate::rust_host::signals::install(&lua, &ctx).unwrap();
        world::install(&lua, &ctx).unwrap();
        crate::rust_host::numeric::install(&lua).unwrap();
        crate::rust_host::enums::install(&lua).unwrap();
        crate::rust_host::cframe::install(&lua).unwrap();
        crate::rust_host::geometry::install(&lua, &ctx).unwrap();
        crate::rust_host::movement::install(&lua, &ctx).unwrap();

        // root mass = 2 * 2 * 1 * 2.5 = 10 -> ApplyImpulse(0, 50, 0) => dv = (0, 5, 0) + character intent!
        lua.load(
            r#"
            local root = game:GetService("Players").LocalPlayer.Character.HumanoidRootPart
            root:ApplyImpulse(Vector3.new(0, 50, 0))
            assert(root.AssemblyLinearVelocity == Vector3.new(0, 5, 0))

            -- box mass = 2 * 2 * 2 * 1.0 = 8; I_zz = 8 * (4 + 4) / 12 = 16/3
            local box = workspace.Box
            box:ApplyAngularImpulse(Vector3.new(0, 0, 16))
            assert(math.abs(box.AssemblyAngularVelocity.Z - 3.0) < 1e-4)

            -- ApplyImpulseAtPosition off-center (+1 on X with +8 Y impulse => +8 Z torque => +1.5 Z spin, +1 Y linear)
            box:ApplyImpulseAtPosition(Vector3.new(0, 8, 0), Vector3.new(11, 5, 0))
            assert(math.abs(box.AssemblyLinearVelocity.Y - 1.0) < 1e-4)
            assert(math.abs(box.AssemblyAngularVelocity.Z - 4.5) < 1e-4)

            -- Anchored part is a clean no-op
            workspace.Wall:ApplyImpulse(Vector3.new(100, 100, 100))
            workspace.Wall:ApplyAngularImpulse(Vector3.new(100, 100, 100))
            assert(workspace.Wall.AssemblyLinearVelocity == Vector3.zero)
            assert(workspace.Wall.AssemblyAngularVelocity == Vector3.zero)
            "#,
        )
        .exec()
        .unwrap();

        let intents = ctx.borrow().effects["movement_intents"]
            .as_array()
            .unwrap()
            .clone();
        assert_eq!(intents.len(), 1);
        assert_eq!(intents[0]["kind"], "AssemblyLinearVelocity");
        assert_eq!(intents[0]["root_id"], "root");
        assert_eq!(intents[0]["vector"], json!([0.0, 5.0, 0.0]));
    }
}
