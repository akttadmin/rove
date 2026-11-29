//! Bounded local spatial queries over the projected Instance world.
//!
//! Primitive, decoded mesh and voxel queries share the current world catalog.
//! Shape sweeps and occupied-volume queries live in part_queries.
use super::{
    cframe::CFrameValue,
    misc_values::{self, QueryConfig},
    values,
    world::{self, WorldRef},
};

#[path = "geometry_part_queries.rs"]
mod part_queries;
#[path = "assembly_inertia.rs"]
mod assembly_inertia;
#[path = "part_velocity.rs"]
mod part_velocity;
#[path = "part_grounded.rs"]
mod part_grounded;
#[path = "part_mass_properties.rs"]
pub(crate) mod part_mass_properties;
#[path = "part_mass_events.rs"]
pub(crate) mod mass_events;
#[cfg(test)]
#[path = "geometry_tests.rs"]
mod tests;
use mlua::{Lua, MultiValue, UserData, UserDataFields, UserDataMethods, Value, Vector};
use serde_json::{json, Value as Json};
use std::{
    cell::RefCell,
    rc::{Rc, Weak},
};

const MAX_CANDIDATES: usize = 100_000;
const MAX_DISTANCE: f64 = 15_000.0;

#[derive(Clone)]
struct Filter {
    exclude: Vec<String>,
    include: Vec<String>,
    include_active: bool,
    legacy: Vec<String>,
    legacy_include: bool,
    respect_collide: bool,
    brute_force: bool,
    ignore_water: bool,
    collision_group: String,
    margin: f64,
    size_gradient: f64,
    #[allow(dead_code)]
    group: String,
}
impl Default for Filter {
    fn default() -> Self {
        Self {
            exclude: vec![],
            include: vec![],
            include_active: false,
            legacy: vec![],
            legacy_include: false,
            respect_collide: false,
            brute_force: false,
            ignore_water: false,
            collision_group: "Default".into(),
            margin: 0.,
            size_gradient: 0.,
            group: "Default".into(),
        }
    }
}
struct Hit {
    world: Weak<RefCell<world::World>>,
    id: String,
    position: [f32; 3],
    normal: [f32; 3],
    distance: f64,
    material: Json,
}

fn err(s: impl Into<String>) -> mlua::Error {
    mlua::Error::RuntimeError(s.into())
}
fn query_filter(config: &QueryConfig) -> Filter {
    Filter {
        exclude: config.exclude.clone().unwrap_or_default(),
        include: config.include.clone().unwrap_or_default(),
        include_active: config.include.is_some(),
        legacy: config.legacy.clone(),
        legacy_include: config.filter_type == 1,
        respect_collide: config.respect,
        brute_force: config.brute,
        ignore_water: config.ignore_water,
        collision_group: config.group.clone(),
        margin: config.margin,
        size_gradient: config.size_gradient,
        group: config.group.clone(),
    }
}
fn read_vec(v: &Value) -> mlua::Result<[f64; 3]> {
    match v {
        Value::Vector(v) => {
            let a = [v.x() as f64, v.y() as f64, v.z() as f64];
            if a.iter().all(|x| x.is_finite()) {
                Ok(a)
            } else {
                Err(err("Raycast requires finite vectors"))
            }
        }
        _ => Err(err("Vector3 expected")),
    }
}
impl UserData for Hit {
    fn add_fields<F: UserDataFields<Self>>(f: &mut F) {
        f.add_meta_field("__type", "RaycastResult");
        f.add_field_method_get("Instance", |lua, h| {
            let ctx = h
                .world
                .upgrade()
                .ok_or_else(|| err("world has been released"))?;
            world::instance(lua, &ctx, &h.id)
        });
        f.add_field_method_get("Position", |_, h| {
            Ok(Vector::new(h.position[0], h.position[1], h.position[2]))
        });
        f.add_field_method_get("Normal", |_, h| {
            Ok(Vector::new(h.normal[0], h.normal[1], h.normal[2]))
        });
        f.add_field_method_get("Distance", |_, h| Ok(h.distance));
        f.add_field_method_get("Material", |lua, h| values::from_json(lua, &h.material));
    }
    fn add_methods<M: UserDataMethods<Self>>(_m: &mut M) {}
}

fn point(v: &Json) -> mlua::Result<[f64; 3]> {
    let a = v
        .get("$vector3")
        .and_then(Json::as_array)
        .filter(|a| a.len() == 3)
        .ok_or_else(|| err("ray query part Size is unavailable"))?;
    let mut x = [0.; 3];
    for i in 0..3 {
        x[i] = a[i]
            .as_f64()
            .ok_or_else(|| err("ray query geometry must be numeric"))?;
        if !x[i].is_finite() || x[i] <= 0. || x[i] > f32::MAX as f64 {
            return Err(err("ray query geometry must be finite and positive"));
        }
    }
    Ok(x)
}
const IDENTITY_ROT: [f64; 9] = [1., 0., 0., 0., 1., 0., 0., 0., 1.];

#[inline]
fn validate_rotation(rot: &[f64; 9]) -> mlua::Result<bool> {
    if *rot == IDENTITY_ROT {
        return Ok(true);
    }
    if !rot.iter().all(|x| x.is_finite()) {
        return Err(err("ray query needs a rigid part rotation"));
    }
    for a in 0..3 {
        for b in a..3 {
            let d = rot[a] * rot[b] + rot[3 + a] * rot[3 + b] + rot[6 + a] * rot[6 + b];
            let target = if a == b { 1. } else { 0. };
            if (d - target).abs() > 1e-4 {
                return Err(err("ray query needs a rigid part rotation"));
            }
        }
    }
    let det = rot[0] * (rot[4] * rot[8] - rot[5] * rot[7])
        - rot[1] * (rot[3] * rot[8] - rot[5] * rot[6])
        + rot[2] * (rot[3] * rot[7] - rot[4] * rot[6]);
    if (det - 1.).abs() > 1e-4 {
        return Err(err("ray query needs a right-handed part rotation"));
    }
    Ok(false)
}

#[inline]
fn parse_frame_inner(inner: &Json) -> mlua::Result<([f64; 3], [f64; 9], bool)> {
    let p = inner
        .get("position")
        .and_then(Json::as_array)
        .filter(|p| p.len() == 3)
        .ok_or_else(|| err("ray query part CFrame is unavailable"))?;
    let mut pos = [0.; 3];
    for i in 0..3 {
        pos[i] = p[i].as_f64().ok_or_else(|| err("invalid CFrame"))?;
        if !pos[i].is_finite() {
            return Err(err("ray query needs a rigid part rotation"));
        }
    }
    // Rotation is absent for the identity shorthand (`rotation_id`); treat it
    // as unrotated rather than failing the whole ray query.
    let Some(value) = inner.get("rotation") else {
        return Ok((pos, IDENTITY_ROT, true));
    };
    let r = value
        .as_array()
        .filter(|r| r.len() == 9)
        .ok_or_else(|| err("ray query needs a rigid part rotation"))?;
    let mut rot = [0.; 9];
    for i in 0..9 {
        rot[i] = r[i].as_f64().ok_or_else(|| err("invalid CFrame"))?;
    }
    let is_identity = validate_rotation(&rot)?;
    Ok((pos, rot, is_identity))
}

fn read_frame(v: &Json) -> mlua::Result<CFrameValue> {
    let inner = v
        .get("$cframe")
        .ok_or_else(|| err("ray query part CFrame is unavailable"))?;
    let (pos, rot, _) = parse_frame_inner(inner)?;
    Ok(CFrameValue::new(pos, rot))
}
fn mul_t(r: [f64; 9], v: [f64; 3]) -> [f64; 3] {
    [
        r[0] * v[0] + r[3] * v[1] + r[6] * v[2],
        r[1] * v[0] + r[4] * v[1] + r[7] * v[2],
        r[2] * v[0] + r[5] * v[1] + r[8] * v[2],
    ]
}
fn ray_triangle(
    o: [f64; 3],
    d: [f64; 3],
    a: [f64; 3],
    b: [f64; 3],
    c: [f64; 3],
    limit: f64,
) -> Option<(f64, [f64; 3])> {
    let sub = |x: [f64; 3], y: [f64; 3]| [x[0] - y[0], x[1] - y[1], x[2] - y[2]];
    let cross = |x: [f64; 3], y: [f64; 3]| {
        [
            x[1] * y[2] - x[2] * y[1],
            x[2] * y[0] - x[0] * y[2],
            x[0] * y[1] - x[1] * y[0],
        ]
    };
    let dot = |x: [f64; 3], y: [f64; 3]| x[0] * y[0] + x[1] * y[1] + x[2] * y[2];
    let ab = sub(b, a);
    let ac = sub(c, a);
    let p = cross(d, ac);
    let det = dot(ab, p);
    if det.abs() < 1e-12 {
        return None;
    }
    let inv = 1. / det;
    let offset = sub(o, a);
    let u = dot(offset, p) * inv;
    if !(0.0..=1.0).contains(&u) {
        return None;
    }
    let q = cross(offset, ab);
    let v = dot(d, q) * inv;
    if v < 0. || u + v > 1. {
        return None;
    }
    let t = dot(ac, q) * inv;
    if t < 0. || t > limit {
        return None;
    }
    let mut n = cross(ab, ac);
    let len = n[0].hypot(n[1]).hypot(n[2]);
    if !len.is_finite() || len <= 1e-12 {
        return None;
    }
    for x in &mut n {
        *x /= len
    }
    if dot(n, d) > 0. {
        for x in &mut n {
            *x = -*x
        }
    }
    Some((t, n))
}
fn original_property(ctx: &WorldRef, id: &str, key: &str) -> Option<Json> {
    let world = ctx.borrow();
    if let Some(v) = world.nodes.get(id).and_then(|n| n.properties.get(key)) {
        return Some(v.clone());
    }
    world
        .snapshot
        .get("nodes")
        .and_then(Json::as_array)?
        .iter()
        .find(|record| record.get("id").and_then(Json::as_str) == Some(id))
        .and_then(|record| record.get("properties"))
        .and_then(|properties| properties.get(key))
        .cloned()
}
fn mesh_world_points(ctx: &WorldRef, id: &str, vertices: &[Json]) -> mlua::Result<Vec<[f64; 3]>> {
    let (change_pose, change_size) = {
        let w = ctx.borrow();
        let n = w
            .nodes
            .get(id)
            .ok_or_else(|| err("instance is not in this world"))?;
        (
            n.local_overrides.contains_key("CFrame"),
            n.local_overrides.contains_key("Size"),
        )
    };
    let mut points = Vec::with_capacity(vertices.len());
    for vertex in vertices {
        let a = vertex
            .as_array()
            .filter(|a| a.len() == 3)
            .ok_or_else(|| err("ray query requires three geometry components"))?;
        let mut p = [0.; 3];
        for i in 0..3 {
            p[i] = a[i]
                .as_f64()
                .ok_or_else(|| err("ray query geometry must be numeric"))?;
            if !p[i].is_finite() || p[i].abs() > f32::MAX as f64 {
                return Err(err("ray query geometry must fit finite Vector3"));
            }
        }
        points.push(p)
    }
    if !change_pose && !change_size {
        return Ok(points);
    }
    let before = read_frame(
        &original_property(ctx, id, "CFrame")
            .ok_or_else(|| err("decoded geometry source pose is unavailable"))?,
    )?;
    let after = read_frame(&world::get_property(ctx, id, "CFrame")?)?;
    let mut scale = [1.; 3];
    if change_size {
        let old = point(
            &original_property(ctx, id, "Size")
                .ok_or_else(|| err("decoded geometry source Size is unavailable"))?,
        )?;
        let new = point(&world::get_property(ctx, id, "Size")?)?;
        for i in 0..3 {
            if old[i] <= 0. {
                return Err(err("decoded geometry source Size is invalid"));
            }
            scale[i] = new[i] / old[i]
        }
    }
    for p in &mut points {
        let d = [
            p[0] - before.position[0],
            p[1] - before.position[1],
            p[2] - before.position[2],
        ];
        let mut local = mul_t(before.rotation, d);
        for i in 0..3 {
            local[i] *= scale[i]
        }
        for i in 0..3 {
            p[i] = after.position[i]
                + after.rotation[i * 3] * local[0]
                + after.rotation[i * 3 + 1] * local[1]
                + after.rotation[i * 3 + 2] * local[2];
            if !p[i].is_finite() || p[i].abs() > f32::MAX as f64 {
                return Err(err("decoded mesh vertex exceeds finite Vector3 range"));
            }
        }
    }
    Ok(points)
}
fn ray_mesh(
    ctx: &WorldRef,
    id: &str,
    data: &Json,
    o: [f64; 3],
    d: [f64; 3],
    limit: f64,
    work: &mut usize,
) -> mlua::Result<Option<(f64, [f64; 3])>> {
    let vertices = data
        .get("vertices")
        .and_then(Json::as_array)
        .filter(|v| !v.is_empty() && v.len() <= 65536)
        .ok_or_else(|| err("decoded collision mesh size is invalid"))?;
    let triangles = data
        .get("triangles")
        .and_then(Json::as_array)
        .filter(|v| !v.is_empty() && v.len() <= 131072)
        .ok_or_else(|| err("decoded collision mesh size is invalid"))?;
    *work = (*work).saturating_add(vertices.len() + triangles.len());
    if *work > 1_000_000 {
        return Err(err("ray query geometry work limit exceeded"));
    }
    let points = mesh_world_points(ctx, id, vertices)?;
    let mut best = None;
    for triangle in triangles {
        let a = triangle
            .as_array()
            .filter(|a| a.len() == 3)
            .ok_or_else(|| err("collision triangle requires three indices"))?;
        let mut idx = [0usize; 3];
        for i in 0..3 {
            idx[i] = a[i]
                .as_u64()
                .filter(|n| *n < points.len() as u64)
                .ok_or_else(|| err("collision triangle index out of range"))?
                as usize
        }
        let u = [
            points[idx[1]][0] - points[idx[0]][0],
            points[idx[1]][1] - points[idx[0]][1],
            points[idx[1]][2] - points[idx[0]][2],
        ];
        let v = [
            points[idx[2]][0] - points[idx[0]][0],
            points[idx[2]][1] - points[idx[0]][1],
            points[idx[2]][2] - points[idx[0]][2],
        ];
        let cross = [
            u[1] * v[2] - u[2] * v[1],
            u[2] * v[0] - u[0] * v[2],
            u[0] * v[1] - u[1] * v[0],
        ];
        let area = cross[0].hypot(cross[1]).hypot(cross[2]);
        if !area.is_finite() || area <= 1e-12 {
            return Err(err("ray query decoded mesh has a degenerate triangle"));
        }
        if let Some(hit) = ray_triangle(
            o,
            d,
            points[idx[0]],
            points[idx[1]],
            points[idx[2]],
            best.map(|h: (f64, [f64; 3])| h.0).unwrap_or(limit),
        ) {
            best = Some(hit)
        }
    }
    Ok(best)
}
#[cfg(test)]
fn cast_voxels<M>(
    data: &Json,
    direction: [f64; 3],
    limit: f64,
    moving: M,
    ignore_water: bool,
    work: &mut usize,
) -> mlua::Result<Option<(ConvexHit, Option<Json>)>>
where
    M: Fn([f64; 3]) -> [f64; 3],
{
    let identity = [[1., 0., 0.], [0., 1., 0.], [0., 0., 1.]];
    let cells = voxel_grid_cells(data, ignore_water, work)?;
    let mut best: Option<(ConvexHit, Option<Json>)> = None;
    for (center, half, material) in cells {
        let hit = cast_convex(
            direction,
            best.as_ref().map_or(limit, |(hit, _)| hit.distance),
            &moving,
            |axis| add3(center, box_support(identity, half, axis)),
            work,
        )?;
        if let Some(hit) = hit {
            if hit.distance > 0.
                && best
                    .as_ref()
                    .is_none_or(|(old, _)| hit.distance < old.distance)
            {
                best = Some((hit, material));
            }
        }
    }
    Ok(best)
}
fn material_value(v: &Json) -> mlua::Result<i64> {
    let n = v
        .get("$enum")
        .and_then(|e| e.get("value"))
        .or_else(|| Some(v))
        .and_then(Json::as_i64)
        .ok_or_else(|| err("ray query has invalid material"))?;
    if n < 0 {
        return Err(err("ray query has invalid material"));
    }
    Ok(n)
}
fn ray_voxel_grid(
    data: &Json,
    o: [f64; 3],
    d: [f64; 3],
    limit: f64,
    ignore_water: bool,
    work: &mut usize,
) -> mlua::Result<Option<(f64, [f64; 3], Json)>> {
    let vector = |key: &str| -> mlua::Result<[f64; 3]> {
        let a = data
            .get(key)
            .and_then(Json::as_array)
            .filter(|a| a.len() == 3)
            .ok_or_else(|| err("ray query requires three geometry components"))?;
        let mut v = [0.; 3];
        for i in 0..3 {
            v[i] = a[i]
                .as_f64()
                .ok_or_else(|| err("ray query geometry must be numeric"))?;
            if !v[i].is_finite() || v[i].abs() > f32::MAX as f64 {
                return Err(err("ray query geometry must fit finite Vector3"));
            }
        }
        Ok(v)
    };
    let base = vector("origin")?;
    let cell = vector("cell_size")?;
    if cell.iter().any(|x| *x <= 0.) {
        return Err(err("voxel dimensions are invalid"));
    }
    let dims = data
        .get("dimensions")
        .and_then(Json::as_array)
        .filter(|a| a.len() == 3)
        .ok_or_else(|| err("voxel grid shape is invalid"))?;
    let mut shape = [0usize; 3];
    let mut count = 1usize;
    for i in 0..3 {
        shape[i] = dims[i]
            .as_u64()
            .filter(|n| *n > 0 && *n <= 1_000_000)
            .ok_or_else(|| err("voxel dimensions are invalid"))? as usize;
        count = count
            .checked_mul(shape[i])
            .filter(|n| *n <= 1_000_000)
            .ok_or_else(|| err("voxel count limit exceeded"))?
    }
    let occupancy = data
        .get("occupancy")
        .and_then(Json::as_array)
        .filter(|a| a.len() == count)
        .ok_or_else(|| err("voxel occupancy length differs from dimensions"))?;
    let materials = data.get("materials").and_then(Json::as_array);
    if materials.is_some_and(|a| a.len() != count) {
        return Err(err("voxel material count differs from dimensions"));
    }
    let common = data.get("material");
    *work = (*work).saturating_add(count);
    if *work > 1_000_000 {
        return Err(err("ray query geometry work limit exceeded"));
    }
    let frame = CFrameValue::new([0.; 3], IDENTITY_ROT);
    let half = [cell[0] * 0.5, cell[1] * 0.5, cell[2] * 0.5];
    let mut cur_limit = limit;
    let mut ray_aabb = WorldAabb::from_ray(o, d, cur_limit);
    let mut best: Option<(f64, [f64; 3], Json)> = None;
    for i in 0..count {
        let occupied = occupancy[i]
            .as_bool()
            .ok_or_else(|| err("voxel occupancy must be boolean"))?;
        if !occupied {
            continue;
        }
        let raw = materials.and_then(|a| a.get(i)).or(common);
        if ignore_water && raw.is_none() {
            return Err(err("terrain material data is unavailable for IgnoreWater"));
        }
        let mat = raw.map(material_value).transpose()?;
        if ignore_water && mat == Some(2048) {
            continue;
        }
        let xyz = [
            i / (shape[1] * shape[2]),
            (i / shape[2]) % shape[1],
            i % shape[2],
        ];
        let center = [
            base[0] + cell[0] * (xyz[0] as f64 + 0.5),
            base[1] + cell[1] * (xyz[1] as f64 + 0.5),
            base[2] + cell[2] * (xyz[2] as f64 + 0.5),
        ];
        if !ray_aabb.overlaps_center_extents(center, half) {
            continue;
        }
        let pose = CFrameValue::new(center, frame.rotation);
        if let Some((t, n)) = ray_box(o, d, &pose, half, cur_limit) {
            if best.as_ref().is_none_or(|h| t < h.0) {
                let material = match raw {
                    Some(raw) if raw.get("$enum").is_some() => raw.clone(),
                    Some(_) => json!({"$enum":{"type":"Material","value":mat.unwrap()}}),
                    None => return Err(err("ray hit material is unavailable")),
                };
                cur_limit = t;
                ray_aabb = WorldAabb::from_ray(o, d, cur_limit);
                best = Some((t, n, material));
            }
        }
    }
    Ok(best)
}
fn voxel_grid_cells(
    data: &Json,
    ignore_water: bool,
    work: &mut usize,
) -> mlua::Result<Vec<([f64; 3], [f64; 3], Option<Json>)>> {
    let vector = |key: &str| -> mlua::Result<[f64; 3]> {
        let values = data
            .get(key)
            .and_then(Json::as_array)
            .filter(|values| values.len() == 3)
            .ok_or_else(|| err("ray query requires three geometry components"))?;
        let mut output = [0.; 3];
        for i in 0..3 {
            output[i] = values[i]
                .as_f64()
                .ok_or_else(|| err("ray query geometry must be numeric"))?;
            if !output[i].is_finite() || output[i].abs() > f32::MAX as f64 {
                return Err(err("ray query geometry must fit finite Vector3"));
            }
        }
        Ok(output)
    };
    let origin = vector("origin")?;
    let cell_size = vector("cell_size")?;
    if cell_size.iter().any(|value| *value <= 0.) {
        return Err(err("voxel dimensions are invalid"));
    }
    let dimensions = data
        .get("dimensions")
        .and_then(Json::as_array)
        .filter(|values| values.len() == 3)
        .ok_or_else(|| err("voxel grid shape is invalid"))?;
    let mut shape = [0usize; 3];
    let mut count = 1usize;
    for i in 0..3 {
        shape[i] = dimensions[i]
            .as_u64()
            .filter(|value| *value > 0 && *value <= 1_000_000)
            .ok_or_else(|| err("voxel dimensions are invalid"))? as usize;
        count = count
            .checked_mul(shape[i])
            .filter(|value| *value <= 1_000_000)
            .ok_or_else(|| err("voxel count limit exceeded"))?;
    }
    let occupancy = data
        .get("occupancy")
        .and_then(Json::as_array)
        .filter(|values| values.len() == count)
        .ok_or_else(|| err("voxel occupancy length differs from dimensions"))?;
    let materials = data.get("materials").and_then(Json::as_array);
    if materials.is_some_and(|values| values.len() != count) {
        return Err(err("voxel material count differs from dimensions"));
    }
    *work = (*work).saturating_add(count);
    if *work > 1_000_000 {
        return Err(err("ray query geometry work limit exceeded"));
    }
    let common = data.get("material");
    let half = [cell_size[0] * 0.5, cell_size[1] * 0.5, cell_size[2] * 0.5];
    let mut cells = Vec::new();
    for (index, occupancy) in occupancy.iter().enumerate() {
        if !occupancy
            .as_bool()
            .ok_or_else(|| err("voxel occupancy must be boolean"))?
        {
            continue;
        }
        let raw = materials.and_then(|values| values.get(index)).or(common);
        let material = raw.map(material_value).transpose()?;
        if ignore_water && material.is_none() {
            return Err(err("terrain material data is unavailable for IgnoreWater"));
        }
        if ignore_water && material == Some(2048) {
            continue;
        }
        let xyz = [
            index / (shape[1] * shape[2]),
            (index / shape[2]) % shape[1],
            index % shape[2],
        ];
        let center = [
            origin[0] + cell_size[0] * (xyz[0] as f64 + 0.5),
            origin[1] + cell_size[1] * (xyz[1] as f64 + 0.5),
            origin[2] + cell_size[2] * (xyz[2] as f64 + 0.5),
        ];
        let material = raw.map(|value| {
            if value.get("$enum").is_some() {
                value.clone()
            } else {
                json!({"$enum":{"type":"Material","value":material.unwrap()}})
            }
        });
        cells.push((center, half, material));
    }
    Ok(cells)
}
fn ray_box(
    origin: [f64; 3],
    direction: [f64; 3],
    frame: &CFrameValue,
    half: [f64; 3],
    limit: f64,
) -> Option<(f64, [f64; 3])> {
    let delta = [
        origin[0] - frame.position[0],
        origin[1] - frame.position[1],
        origin[2] - frame.position[2],
    ];
    let o = mul_t(frame.rotation, delta);
    let d = mul_t(frame.rotation, direction);
    let mut near = f64::NEG_INFINITY;
    let mut far = f64::INFINITY;
    let mut en = [0.; 3];
    let mut ex = [0.; 3];
    for i in 0..3 {
        if d[i] == 0. {
            if o[i] < -half[i] || o[i] > half[i] {
                return None;
            }
            continue;
        }
        let mut a = (-half[i] - o[i]) / d[i];
        let mut b = (half[i] - o[i]) / d[i];
        let mut na = [0.; 3];
        let mut nb = [0.; 3];
        na[i] = -1.;
        nb[i] = 1.;
        if a > b {
            std::mem::swap(&mut a, &mut b);
            std::mem::swap(&mut na, &mut nb)
        }
        if a > near {
            near = a;
            en = na
        }
        if b < far {
            far = b;
            ex = nb
        }
        if near > far {
            return None;
        }
    }
    let (t, n) = if near >= 0. { (near, en) } else { (far, ex) };
    if !t.is_finite() || t < 0. || t > limit {
        return None;
    }
    let world_n = [
        frame.rotation[0] * n[0] + frame.rotation[1] * n[1] + frame.rotation[2] * n[2],
        frame.rotation[3] * n[0] + frame.rotation[4] * n[1] + frame.rotation[5] * n[2],
        frame.rotation[6] * n[0] + frame.rotation[7] * n[1] + frame.rotation[8] * n[2],
    ];
    Some((t, world_n))
}
fn ray_primitive(
    o: [f64; 3],
    d: [f64; 3],
    half: [f64; 3],
    shape: i64,
    limit: f64,
) -> Option<(f64, [f64; 3])> {
    if shape == 1 {
        return ray_box(
            o,
            d,
            &CFrameValue::new([0.; 3], [1., 0., 0., 0., 1., 0., 0., 0., 1.]),
            half,
            limit,
        );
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
            c += p * p
        }
        let mut best: Option<(f64, [f64; 3])> = None;
        let mut add = |t: f64, n: [f64; 3]| {
            if t.is_finite()
                && t >= 0.
                && t <= limit
                && best.as_ref().is_none_or(|(old, _)| t < *old)
            {
                let length = n[0].hypot(n[1]).hypot(n[2]);
                if length > 0. {
                    best = Some((t, [n[0] / length, n[1] / length, n[2] / length]))
                }
            }
        };
        let disc = b * b - 4. * a * c;
        if a > 0. && disc >= 0. {
            let root = disc.sqrt();
            for t in [(-b - root) / (2. * a), (-b + root) / (2. * a)] {
                if shape != 2 || (o[0] + t * d[0]).abs() <= half[0] {
                    let mut n = [0.; 3];
                    for i in first..3 {
                        n[i] = (o[i] + t * d[i]) / (half[i] * half[i])
                    }
                    add(t, n)
                }
            }
        }
        if shape == 2 && d[0] != 0. {
            for sign in [-1., 1.] {
                let t = (sign * half[0] - o[0]) / d[0];
                let y = (o[1] + t * d[1]) / half[1];
                let z = (o[2] + t * d[2]) / half[2];
                if y * y + z * z <= 1. {
                    add(t, [sign, 0., 0.])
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
    let (mut entry, mut exit) = ([0.; 3], [0.; 3]);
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
            if t > near {
                near = t;
                entry = n
            }
        } else if t < far {
            far = t;
            exit = n
        }
        if near > far {
            return None;
        }
    }
    let (t, n) = if near >= 0. {
        (near, entry)
    } else {
        (far, exit)
    };
    if !t.is_finite() || t < 0. || t > limit {
        return None;
    }
    let l = n[0].hypot(n[1]).hypot(n[2]);
    if l == 0. {
        None
    } else {
        Some((t, [n[0] / l, n[1] / l, n[2] / l]))
    }
}
fn closest_primitive(point: [f64; 3], half: [f64; 3], shape: i64) -> mlua::Result<[f64; 3]> {
    if shape == 1 {
        return Ok([
            point[0].clamp(-half[0], half[0]),
            point[1].clamp(-half[1], half[1]),
            point[2].clamp(-half[2], half[2]),
        ]);
    }
    if shape == 0 || shape == 2 {
        let first = if shape == 2 { 1 } else { 0 };
        let mut out = point;
        if shape == 2 {
            out[0] = point[0].clamp(-half[0], half[0])
        }
        let norm = |lambda: f64| {
            let mut sum = 0.;
            for i in first..3 {
                let q = point[i] * half[i] / (half[i] * half[i] + lambda);
                sum += q * q
            }
            sum
        };
        if norm(0.) <= 1. {
            return Ok(out);
        }
        let mut low = 0.;
        let mut high: f64 = 0.;
        for i in first..3 {
            high = high.hypot(point[i] * half[i])
        }
        for _ in 0..256 {
            let mid = (low + high) * 0.5;
            if mid == low || mid == high {
                break;
            }
            if norm(mid) > 1. {
                low = mid
            } else {
                high = mid
            }
        }
        for i in first..3 {
            let sq = half[i] * half[i];
            out[i] = point[i] * sq / (sq + high)
        }
        return Ok(out);
    }
    if shape != 3 && shape != 4 {
        return Err(err("unknown primitive shape"));
    }
    let mut planes_buf = [([0.; 3], 0.); 8];
    planes_buf[0] = ([1., 0., 0.], half[0]);
    planes_buf[1] = ([-1., 0., 0.], half[0]);
    planes_buf[2] = ([0., 1., 0.], half[1]);
    planes_buf[3] = ([0., -1., 0.], half[1]);
    planes_buf[4] = ([0., 0., 1.], half[2]);
    planes_buf[5] = ([0., 0., -1.], half[2]);
    let plane_len = if shape == 3 {
        planes_buf[6] = ([0., 1. / half[1], -1. / half[2]], 0.);
        7
    } else {
        planes_buf[6] = ([-1. / half[0], 1. / half[1], 0.], 0.);
        planes_buf[7] = ([0., 1. / half[1], 1. / half[2]], 0.);
        8
    };
    let planes = &mut planes_buf[..plane_len];
    for (n, d) in &mut *planes {
        let l = n[0].hypot(n[1]).hypot(n[2]);
        for v in n {
            *v /= l
        }
        *d /= l
    }
    let dot = |a: [f64; 3], b: [f64; 3]| a[0] * b[0] + a[1] * b[1] + a[2] * b[2];
    let inside = |p: [f64; 3]| planes.iter().all(|(n, d)| dot(*n, p) <= *d + 1e-12);
    if inside(point) {
        return Ok(point);
    }
    let mut best = None;
    let mut best_d = f64::INFINITY;
    let mut admit = |p: [f64; 3]| {
        if inside(p) {
            let d =
                (p[0] - point[0]).powi(2) + (p[1] - point[1]).powi(2) + (p[2] - point[2]).powi(2);
            if d < best_d {
                best_d = d;
                best = Some(p)
            }
        }
    };
    for i in 0..planes.len() {
        let (a, da) = planes[i];
        let gap = dot(a, point) - da;
        let face = [
            point[0] - gap * a[0],
            point[1] - gap * a[1],
            point[2] - gap * a[2],
        ];
        admit(face);
        for j in i + 1..planes.len() {
            let (b, db) = planes[j];
            let line = [
                a[1] * b[2] - a[2] * b[1],
                a[2] * b[0] - a[0] * b[2],
                a[0] * b[1] - a[1] * b[0],
            ];
            let len = dot(line, line);
            if len == 0. {
                continue;
            }
            let u = [
                b[1] * line[2] - b[2] * line[1],
                b[2] * line[0] - b[0] * line[2],
                b[0] * line[1] - b[1] * line[0],
            ];
            let v = [
                line[1] * a[2] - line[2] * a[1],
                line[2] * a[0] - line[0] * a[2],
                line[0] * a[1] - line[1] * a[0],
            ];
            let origin = [
                (da * u[0] + db * v[0]) / len,
                (da * u[1] + db * v[1]) / len,
                (da * u[2] + db * v[2]) / len,
            ];
            let along = dot(
                [
                    point[0] - origin[0],
                    point[1] - origin[1],
                    point[2] - origin[2],
                ],
                line,
            ) / len;
            let edge = [
                origin[0] + along * line[0],
                origin[1] + along * line[1],
                origin[2] + along * line[2],
            ];
            admit(edge);
            for k in j + 1..planes.len() {
                let (c, dc) = planes[k];
                let den = dot(c, line);
                if den == 0. {
                    continue;
                }
                let t = (dc - dot(c, origin)) / den;
                admit([
                    origin[0] + t * line[0],
                    origin[1] + t * line[1],
                    origin[2] + t * line[2],
                ])
            }
        }
    }
    best.ok_or_else(|| err("could not project onto wedge geometry"))
}
#[derive(Clone, Copy)]
struct WorldAabb {
    low: [f64; 3],
    high: [f64; 3],
}

impl WorldAabb {
    #[inline]
    fn from_ray(origin: [f64; 3], unit_dir: [f64; 3], limit: f64) -> Self {
        let end = [
            origin[0] + unit_dir[0] * limit,
            origin[1] + unit_dir[1] * limit,
            origin[2] + unit_dir[2] * limit,
        ];
        Self {
            low: [
                origin[0].min(end[0]),
                origin[1].min(end[1]),
                origin[2].min(end[2]),
            ],
            high: [
                origin[0].max(end[0]),
                origin[1].max(end[1]),
                origin[2].max(end[2]),
            ],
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

#[inline]
fn obb_world_extents(rot: &[f64; 9], half: [f64; 3], is_identity: bool) -> [f64; 3] {
    if is_identity {
        return half;
    }
    [
        rot[0].abs() * half[0] + rot[1].abs() * half[1] + rot[2].abs() * half[2],
        rot[3].abs() * half[0] + rot[4].abs() * half[1] + rot[5].abs() * half[2],
        rot[6].abs() * half[0] + rot[7].abs() * half[1] + rot[8].abs() * half[2],
    ]
}

#[inline]
fn ray_overlaps_center_extents(
    origin: [f64; 3],
    unit_dir: [f64; 3],
    inv_dir: [f64; 3],
    pos: [f64; 3],
    ext: [f64; 3],
    limit: f64,
) -> bool {
    const PAD: f64 = 1e-7;
    let mut t_min = 0.0f64;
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

#[derive(Clone, Copy, PartialEq, Eq)]
enum PartClass {
    NotPart,
    Terrain,
    Primitive(i64),
    Part,
    TriangleMesh,
}

#[inline]
fn part_class_info(class_name: &str) -> PartClass {
    match class_name {
        "Part" => PartClass::Part,
        "WedgePart" => PartClass::Primitive(3),
        "CornerWedgePart" => PartClass::Primitive(4),
        "Seat" | "VehicleSeat" | "SpawnLocation" | "TrussPart" => PartClass::Primitive(1),
        "MeshPart" | "UnionOperation" | "PartOperation" | "NegateOperation"
        | "IntersectOperation" | "TriangleMeshPart" => PartClass::TriangleMesh,
        "Terrain" => PartClass::Terrain,
        "Model" | "Folder" | "Attachment" | "WeldConstraint" | "Weld" | "Motor6D" | "Motor"
        | "Snap" | "ManualWeld" | "Script" | "LocalScript" | "ModuleScript" | "Humanoid"
        | "Player" | "Camera" | "Frame" | "TextLabel" | "TextButton" | "TextBox"
        | "ImageLabel" | "ImageButton" | "ScrollingFrame" | "UIStroke" | "UICorner"
        | "UIListLayout" | "UIPadding" | "UIScale" | "UIGradient" | "UIAspectRatioConstraint"
        | "ScreenGui" | "BillboardGui" | "SurfaceGui" | "Decal" | "Texture" | "Sound"
        | "ParticleEmitter" | "Beam" | "Trail" | "PointLight" | "SpotLight" | "SurfaceLight"
        | "Animation" | "Animator" | "AnimationTrack" | "BoolValue" | "NumberValue"
        | "IntValue" | "StringValue" | "ObjectValue" | "Vector3Value" | "CFrameValue"
        | "Color3Value" | "BrickColorValue" | "RayValue" | "RemoteEvent" | "RemoteFunction"
        | "BindableEvent" | "BindableFunction" | "Accessory" | "Tool" | "Shirt" | "Pants"
        | "BodyColors" | "SpecialMesh" | "BlockMesh" | "CylinderMesh" | "SurfaceAppearance"
        | "Highlight" | "ProximityPrompt" | "ClickDetector" | "Configuration" | "DataModel"
        | "Workspace" | "WorldModel" | "ReplicatedStorage" | "Players" | "StarterGui" => {
            PartClass::NotPart
        }
        _ => {
            let chain = world::class_chain(class_name);
            if chain.iter().any(|c| c == "Terrain") {
                PartClass::Terrain
            } else if chain.iter().any(|c| c == "TriangleMeshPart") {
                PartClass::TriangleMesh
            } else if chain.iter().any(|c| c == "Part") {
                PartClass::Part
            } else if chain.iter().any(|c| c == "BasePart") {
                PartClass::Primitive(1)
            } else {
                PartClass::NotPart
            }
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ShapeMode {
    Ignore,
    Lenient,
    Strict,
}

#[derive(Clone, Copy)]
struct PartPose {
    pos: [f64; 3],
    rot: [f64; 9],
    is_identity: bool,
    size: [f64; 3],
    ext: [f64; 3],
    shape: i64,
}

impl PartPose {
    #[inline]
    fn cframe(&self) -> CFrameValue {
        CFrameValue::new(self.pos, self.rot)
    }

    #[inline]
    fn half(&self) -> [f64; 3] {
        [self.size[0] * 0.5, self.size[1] * 0.5, self.size[2] * 0.5]
    }
}

enum FastCull {
    Culled,
    Candidate(PartPose),
    Fallback,
}

#[inline]
fn parse_size_ref(v: &Json) -> Option<[f64; 3]> {
    let a = v.get("$vector3")?.as_array()?;
    if a.len() != 3 {
        return None;
    }
    let mut x = [0.; 3];
    for i in 0..3 {
        let val = a[i].as_f64()?;
        if !val.is_finite() || val <= 0. || val > f32::MAX as f64 {
            return None;
        }
        x[i] = val;
    }
    Some(x)
}

#[inline]
fn parse_frame_ref(v: &Json, allow_untagged: bool) -> Option<([f64; 3], [f64; 9], bool)> {
    let inner = match v.get("$cframe") {
        Some(inner) => inner,
        None if allow_untagged => v,
        None => return None,
    };
    let p = inner.get("position")?.as_array()?;
    if p.len() != 3 {
        return None;
    }
    let mut pos = [0.; 3];
    for i in 0..3 {
        let val = p[i].as_f64()?;
        if !val.is_finite() {
            return None;
        }
        pos[i] = val;
    }
    let Some(rot_val) = inner.get("rotation") else {
        return Some((pos, IDENTITY_ROT, true));
    };
    let r = rot_val.as_array()?;
    if r.len() != 9 {
        return None;
    }
    let mut rot = [0.; 9];
    for i in 0..9 {
        rot[i] = r[i].as_f64()?;
    }
    let is_identity = validate_rotation(&rot).ok()?;
    Some((pos, rot, is_identity))
}

fn constructor_part_defaults(class_name: &str) -> (Option<[f64; 3]>, Option<([f64; 3], [f64; 9], bool)>) {
    use std::sync::{Mutex, OnceLock};
    type CacheMap = std::collections::HashMap<Box<str>, (Option<[f64; 3]>, Option<([f64; 3], [f64; 9], bool)>)>;
    static CACHE: OnceLock<Mutex<CacheMap>> = OnceLock::new();
    let mutex = CACHE.get_or_init(|| Mutex::new(std::collections::HashMap::new()));
    if let Ok(guard) = mutex.lock() {
        if let Some(&cached) = guard.get(class_name) {
            return cached;
        }
    }
    let size = world::constructor_default(class_name, "Size")
        .ok()
        .and_then(|(v, _)| parse_size_ref(&v));
    let frame = world::constructor_default(class_name, "CFrame")
        .ok()
        .and_then(|(v, _)| parse_frame_ref(&v, false));
    if let Ok(mut guard) = mutex.lock() {
        if guard.len() < 128 {
            guard.insert(class_name.into(), (size, frame));
        }
    }
    (size, frame)
}

#[inline]
fn received_joint_field<'a>(node: &'a world::Node, key: &str) -> Option<&'a Json> {
    node.data
        .as_deref()?
        .properties
        .get("__RoveJointReceivedPose")?
        .get("fields")?
        .get(key)
}

#[inline]
fn parse_shape_json(v: &Json, mode: ShapeMode) -> Option<i64> {
    match mode {
        ShapeMode::Ignore => Some(1),
        ShapeMode::Lenient => Some(
            v.get("$enum")
                .and_then(|e| e.get("value"))
                .and_then(Json::as_i64)
                .unwrap_or(1),
        ),
        ShapeMode::Strict => {
            let kind = v
                .get("$enum")
                .and_then(|e| e.get("value"))
                .or(Some(v))
                .and_then(Json::as_i64)?;
            (0..=4).contains(&kind).then_some(kind)
        }
    }
}

fn read_projected_size_and_frame(
    world: &world::World,
    proj: &crate::engine_world_projection::ProjectedNode,
    class_name: &str,
    server_owned: bool,
) -> Option<([f64; 3], [f64; 3], [f64; 9], bool)> {
    let raw = proj.raw();
    let mut complete_cached: Option<bool> = None;
    let mut is_complete = || {
        *complete_cached.get_or_insert_with(|| {
            raw.record_field("received_creation_complete") == Some(Json::Bool(true))
        })
    };

    let check_size = |s: [f64; 3]| -> Option<[f64; 3]> {
        s.iter()
            .all(|&v| v.is_finite() && v > 0. && v <= f32::MAX as f64)
            .then_some(s)
    };

    let size = if raw.has_property("Size") {
        raw.property_vec3("Size").and_then(check_size)?
    } else if proj.class_property_type("size") == Some(22) && raw.has_property("size") {
        raw.property_vec3("size").and_then(check_size)?
    } else if class_name == "Terrain" {
        [2048., 512., 2048.]
    } else {
        let complete = is_complete();
        if complete {
            constructor_part_defaults(class_name)
                .0
                .unwrap_or([4., 1., 2.])
        } else if world.tolerate_unknown_sets || !server_owned {
            [4., 1., 2.]
        } else {
            return None;
        }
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
                        let is_id = validate_rotation(&r).ok()?;
                        (pos, r, is_id)
                    }
                }
            } else {
                let norm = proj.property("CFrame").ok().flatten()?;
                parse_frame_ref(&norm, false)?
            }
        } else if class_name == "Terrain" {
            ([0.; 3], IDENTITY_ROT, true)
        } else {
            let complete = is_complete();
            if complete {
                constructor_part_defaults(class_name)
                    .1
                    .unwrap_or(([0.; 3], IDENTITY_ROT, true))
            } else if world.tolerate_unknown_sets || !server_owned {
                ([0.; 3], IDENTITY_ROT, true)
            } else {
                return None;
            }
        }
    } else if let Some(norm) = proj.property("CFrame").ok().flatten() {
        parse_frame_ref(&norm, false)?
    } else if class_name == "Terrain"
        || is_complete()
        || world.tolerate_unknown_sets
        || !server_owned
    {
        ([0.; 3], IDENTITY_ROT, true)
    } else {
        return None;
    };

    Some((size, pos, rot, is_identity))
}

fn read_node_size_and_frame(
    world: &world::World,
    node: &world::Node,
    class_name: &str,
) -> Option<([f64; 3], [f64; 3], [f64; 9], bool)> {
    let local_size = node
        .local_overrides
        .get("Size")
        .or_else(|| received_joint_field(node, "Size"));
    let local_cf = node
        .local_overrides
        .get("CFrame")
        .or_else(|| received_joint_field(node, "CFrame"));

    if let Some(proj) = &node.projected {
        if local_size.is_none() && local_cf.is_none() {
            return read_projected_size_and_frame(world, proj, class_name, node.server_owned);
        }
        let size = if let Some(v) = local_size {
            parse_size_ref(v)?
        } else {
            read_projected_size_and_frame(world, proj, class_name, node.server_owned)?.0
        };
        let (pos, rot, is_identity) = if let Some(v) = local_cf {
            parse_frame_ref(v, false)?
        } else {
            let (_, p, r, id) =
                read_projected_size_and_frame(world, proj, class_name, node.server_owned)?;
            (p, r, id)
        };
        return Some((size, pos, rot, is_identity));
    }

    let size = if let Some(v) = local_size.or_else(|| node.properties.get("Size")) {
        parse_size_ref(v)?
    } else if class_name == "Terrain" {
        [2048., 512., 2048.]
    } else if !node.server_owned || node.received_creation_complete || world.tolerate_unknown_sets {
        [4., 1., 2.]
    } else {
        return None;
    };

    let (pos, rot, is_identity) =
        if let Some(v) = local_cf.or_else(|| node.properties.get("CFrame")) {
            parse_frame_ref(v, false)?
        } else if class_name == "Terrain"
            || !node.server_owned
            || node.received_creation_complete
            || world.tolerate_unknown_sets
        {
            ([0.; 3], IDENTITY_ROT, true)
        } else {
            return None;
        };

    Some((size, pos, rot, is_identity))
}

fn read_part_shape_fast(
    world: &world::World,
    id: &str,
    part_class: PartClass,
    mode: ShapeMode,
) -> Option<i64> {
    if mode == ShapeMode::Ignore {
        return Some(1);
    }
    match part_class {
        PartClass::Primitive(kind) => Some(kind),
        PartClass::TriangleMesh | PartClass::Terrain => Some(1),
        PartClass::NotPart => None,
        PartClass::Part => {
            if !world.nodes.is_materialized(id) {
                let proj = world.nodes.projected(id)?;
                let raw = proj.raw();
                if !raw.has_property("Shape") {
                    return Some(1);
                }
                if let Some(n) = raw.property_i64("Shape") {
                    return match mode {
                        ShapeMode::Ignore => Some(1),
                        ShapeMode::Lenient => Some(if (0..=4).contains(&n) { n } else { 1 }),
                        ShapeMode::Strict => (0..=4).contains(&n).then_some(n),
                    };
                }
                let v = raw.property("Shape")?;
                return parse_shape_json(&v, mode);
            }
            if world.nodes.projected(id).is_none() {
                let node = world.nodes.peek(id)?;
                let Some(v) = node
                    .local_overrides
                    .get("Shape")
                    .or_else(|| received_joint_field(node, "Shape"))
                    .or_else(|| node.properties.get("Shape"))
                else {
                    return Some(1);
                };
                if let Some(n) = v.as_i64() {
                    return match mode {
                        ShapeMode::Ignore => Some(1),
                        ShapeMode::Lenient => Some(if (0..=4).contains(&n) { n } else { 1 }),
                        ShapeMode::Strict => (0..=4).contains(&n).then_some(n),
                    };
                }
                return parse_shape_json(v, mode);
            }
            match world::get_property_from_world(world, id, "Shape") {
                Ok(v) => parse_shape_json(&v, mode),
                Err(_) => Some(1),
            }
        }
    }
}

fn has_collision_geometry_fast(world: &world::World, id: &str) -> bool {
    if !world.nodes.is_materialized(id) {
        return world
            .nodes
            .projected(id)
            .is_some_and(|proj| proj.raw().has_property("CollisionGeometry"));
    }
    if world.nodes.projected(id).is_none() {
        return world.nodes.peek(id).is_some_and(|node| {
            node.local_overrides.contains_key("CollisionGeometry")
                || node.properties.contains_key("CollisionGeometry")
        });
    }
    world::get_property_from_world(world, id, "CollisionGeometry").is_ok()
}

fn part_has_default_group_fast(world: &world::World, id: &str) -> bool {
    if !world.nodes.is_materialized(id) {
        let Some(proj) = world.nodes.projected(id) else {
            return true;
        };
        let raw = proj.raw();
        if raw.has_property("CollisionGroup") {
            return raw
                .property_cow_str("CollisionGroup")
                .is_some_and(|s| s.as_ref() == "Default");
        }
        if raw.has_property("CollisionGroupReplicate") {
            return raw
                .property_cow_str("CollisionGroupReplicate")
                .is_some_and(|s| s.len() == 1 || s.as_ref() == "\0Default");
        }
        return true;
    }
    if world.nodes.projected(id).is_none() {
        let Some(node) = world.nodes.peek(id) else {
            return true;
        };
        if let Some(v) = node
            .local_overrides
            .get("CollisionGroup")
            .or_else(|| node.properties.get("CollisionGroup"))
        {
            return v.as_str() == Some("Default");
        }
        return !node.properties.contains_key("CollisionGroupReplicate");
    }
    false
}

#[allow(clippy::too_many_arguments)]
fn fast_cull_part(
    world: &world::World,
    id: &str,
    class_name: &str,
    part_class: PartClass,
    query_aabb: WorldAabb,
    shape_mode: ShapeMode,
    allow_mesh_obb: bool,
    allow_ray_mesh_fallback_obb: bool,
    require_f32_pos: bool,
    check_default_group: bool,
) -> FastCull {
    match part_class {
        PartClass::NotPart => return FastCull::Culled,
        PartClass::Terrain => return FastCull::Fallback,
        PartClass::TriangleMesh if !allow_mesh_obb => {
            if !allow_ray_mesh_fallback_obb || has_collision_geometry_fast(world, id) {
                return FastCull::Fallback;
            }
        }
        _ => {}
    }

    if check_default_group && !part_has_default_group_fast(world, id) {
        return FastCull::Fallback;
    }

    let parsed = if !world.nodes.is_materialized(id) {
        world.nodes.projected(id).and_then(|proj| {
            let server_owned = world.nodes.server_owned(id).unwrap_or(true);
            read_projected_size_and_frame(world, proj, class_name, server_owned)
        })
    } else if world.nodes.projected(id).is_none() {
        world
            .nodes
            .peek(id)
            .and_then(|node| read_node_size_and_frame(world, node, class_name))
    } else {
        world
            .nodes
            .with_node(id, |node| read_node_size_and_frame(world, node, class_name))
            .flatten()
    };

    let Some((size, pos, rot, is_identity)) = parsed else {
        return FastCull::Fallback;
    };

    if require_f32_pos && pos.iter().any(|v| v.abs() > f32::MAX as f64) {
        return FastCull::Fallback;
    }

    let half = [size[0] * 0.5, size[1] * 0.5, size[2] * 0.5];
    let ext = obb_world_extents(&rot, half, is_identity);

    if !query_aabb.overlaps_center_extents(pos, ext) {
        // In strict mode (Shapecast/GetPartsInPart), validate Shape on Part only if
        // present on materialized nodes; valid parts cull in 6 float comparisons.
        if shape_mode == ShapeMode::Strict && part_class == PartClass::Part {
            if read_part_shape_fast(world, id, part_class, shape_mode).is_none() {
                return FastCull::Fallback;
            }
        }
        return FastCull::Culled;
    }

    let Some(shape) = read_part_shape_fast(world, id, part_class, shape_mode) else {
        return FastCull::Fallback;
    };

    FastCull::Candidate(PartPose {
        pos,
        rot,
        is_identity,
        size,
        ext,
        shape,
    })
}

enum IdSet<'a> {
    Empty,
    Small(&'a [String]),
    Large(std::collections::HashSet<&'a str>),
}

impl<'a> IdSet<'a> {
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
            Self::Small(slice) => slice.iter().any(|x| x == id),
            Self::Large(set) => set.contains(id),
        }
    }
}

struct CompiledFilter<'a> {
    exclude: IdSet<'a>,
    include: IdSet<'a>,
    include_active: bool,
    legacy: IdSet<'a>,
    legacy_include: bool,
    has_instance_filters: bool,
    impossible: bool,
    respect_collide: bool,
    brute_force: bool,
    ignore_water: bool,
    collision_group: &'a str,
    groups: Option<&'a GroupTable>,
    default_mask: u32,
    query_id: u8,
    query_mask: u32,
    needs_default_group_check: bool,
}

impl<'a> CompiledFilter<'a> {
    fn new(f: &'a Filter, groups: Option<&'a GroupTable>) -> mlua::Result<Self> {
        let exclude = IdSet::new(&f.exclude);
        let include = IdSet::new(&f.include);
        let legacy = IdSet::new(&f.legacy);
        let has_instance_filters = !exclude.is_empty()
            || f.include_active
            || !legacy.is_empty()
            || f.legacy_include;
        let impossible =
            (f.include_active && include.is_empty()) || (f.legacy_include && legacy.is_empty());

        let (default_mask, query_id, query_mask, needs_default_group_check) =
            if !f.brute_force {
                if let Some(table) = groups {
                    let default = table
                        .rows
                        .iter()
                        .find(|r| r.id == 0)
                        .ok_or_else(|| err("collision group data lacks Default"))?;
                    let query = table
                        .rows
                        .iter()
                        .find(|r| r.name == f.collision_group)
                        .unwrap_or(default);
                    let needs_check = !table.complete;
                    (default.mask, query.id, query.mask, needs_check)
                } else {
                    (u32::MAX, 0, u32::MAX, true)
                }
            } else {
                (u32::MAX, 0, u32::MAX, false)
            };

        Ok(Self {
            exclude,
            include,
            include_active: f.include_active,
            legacy,
            legacy_include: f.legacy_include,
            has_instance_filters,
            impossible,
            respect_collide: f.respect_collide,
            brute_force: f.brute_force,
            ignore_water: f.ignore_water,
            collision_group: f.collision_group.as_str(),
            groups,
            default_mask,
            query_id,
            query_mask,
            needs_default_group_check,
        })
    }

    #[inline]
    fn blocks_fast_cull(&self) -> bool {
        !self.brute_force
            && self.needs_default_group_check
            && self.collision_group != "Default"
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

#[inline]
fn live_parent_cow<'w>(
    world: &'w world::World,
    cur: &str,
) -> Option<std::borrow::Cow<'w, str>> {
    if !world.nodes.is_live(cur) {
        return None;
    }
    any_parent_cow(world, cur)
}

fn in_root_fast(
    world: &world::World,
    id: &str,
    root: &str,
    known: &mut std::collections::HashMap<String, bool>,
    work: &mut usize,
) -> mlua::Result<bool> {
    if let Some(&ans) = known.get(id) {
        return Ok(ans);
    }
    let mut inline_seen: [&str; 16] = [""; 16];
    let mut inline_owned: [Option<String>; 16] = std::array::from_fn(|_| None);
    let mut depth = 0usize;
    let mut overflow_path: Vec<String> = Vec::new();
    let mut overflow_seen: Option<std::collections::HashSet<String>> = None;

    let mut cur_borrowed: Option<&str> = Some(id);
    let mut cur_owned: Option<String> = None;

    let answer = loop {
        let cur: &str = cur_borrowed.unwrap_or_else(|| cur_owned.as_deref().unwrap());
        if depth > 0 {
            if let Some(&ans) = known.get(cur) {
                break ans;
            }
        }
        *work = work.saturating_add(1);
        if *work > 1_000_000 {
            return Err(err("spatial query geometry work limit exceeded"));
        }

        if let Some(seen) = &mut overflow_seen {
            if !seen.insert(cur.to_owned()) {
                return Err(err("spatial query ancestry cycle"));
            }
            overflow_path.push(cur.to_owned());
        } else {
            for prev in 0..depth {
                let prev_str = if !inline_seen[prev].is_empty() {
                    inline_seen[prev]
                } else {
                    inline_owned[prev].as_deref().unwrap_or("")
                };
                if prev_str == cur {
                    return Err(err("spatial query ancestry cycle"));
                }
            }
            if depth < 16 {
                if let Some(b) = cur_borrowed {
                    inline_seen[depth] = b;
                } else {
                    inline_owned[depth] = cur_owned.clone();
                }
                depth += 1;
            } else {
                let mut seen = std::collections::HashSet::with_capacity(32);
                for prev in 0..16 {
                    let s = if !inline_seen[prev].is_empty() {
                        inline_seen[prev].to_owned()
                    } else {
                        inline_owned[prev].take().unwrap_or_default()
                    };
                    seen.insert(s.clone());
                    overflow_path.push(s);
                }
                if !seen.insert(cur.to_owned()) {
                    return Err(err("spatial query ancestry cycle"));
                }
                overflow_path.push(cur.to_owned());
                overflow_seen = Some(seen);
            }
        }

        if !world.nodes.is_live(cur) {
            break false;
        }
        let Some(class_name) = world.nodes.class_name(cur) else {
            break false;
        };
        if matches!(class_name, "Workspace" | "WorldModel") {
            break cur == root;
        }
        let Some(parent) = live_parent_cow(world, cur) else {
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

    // Only memoize ancestor containers (`prev >= 1`), skipping leaf parts that
    // sit directly under `root` (`depth == 1`) so a 100k-part flat Workspace
    // allocates zero Strings in `known`.
    if let Some(_) = overflow_seen {
        for node_id in overflow_path.into_iter().skip(1) {
            known.insert(node_id, answer);
        }
    } else if depth > 1 {
        for prev in 1..depth {
            let s = if !inline_seen[prev].is_empty() {
                inline_seen[prev].to_owned()
            } else {
                inline_owned[prev].take().unwrap_or_default()
            };
            known.insert(s, answer);
        }
    }
    Ok(answer)
}

fn instance_passes_ancestor_filters(
    world: &world::World,
    id: &str,
    cf: &CompiledFilter<'_>,
) -> bool {
    let mut hit_include = !cf.include_active;
    let mut hit_legacy = false;
    let need_legacy = !cf.legacy.is_empty();

    let mut cur_borrowed: Option<&str> = Some(id);
    let mut cur_owned: Option<String> = None;
    let mut steps = 0usize;

    loop {
        let cur = cur_borrowed.unwrap_or_else(|| cur_owned.as_deref().unwrap());
        if cf.exclude.contains(cur) {
            return false;
        }
        if !hit_include && cf.include.contains(cur) {
            hit_include = true;
        }
        if need_legacy && !hit_legacy && cf.legacy.contains(cur) {
            hit_legacy = true;
            if !cf.legacy_include {
                return false;
            }
        }
        // Early exit if no exclusion sets exist and all positive requirements are satisfied.
        if cf.exclude.is_empty()
            && hit_include
            && (!need_legacy || (cf.legacy_include && hit_legacy))
        {
            break;
        }
        steps += 1;
        if steps > 100_000 {
            break;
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

    hit_include && (hit_legacy == cf.legacy_include)
}

fn read_bool_prop_fast(world: &world::World, id: &str, key: &str) -> Option<bool> {
    if !world.nodes.is_materialized(id) {
        let proj = world.nodes.projected(id)?;
        let raw = proj.raw();
        if let Some(b) = raw.property_bool(key) {
            return Some(b);
        }
        if !raw.has_property(key)
            && raw.record_field("received_creation_complete") == Some(Json::Bool(true))
        {
            return Some(true);
        }
        return None;
    }
    if world.nodes.projected(id).is_none() {
        let node = world.nodes.peek(id)?;
        return node
            .local_overrides
            .get(key)
            .or_else(|| node.properties.get(key))
            .and_then(Json::as_bool);
    }
    world::get_property_from_world(world, id, key)
        .ok()
        .and_then(|v| v.as_bool())
}

fn read_collision_group_cow<'w>(
    world: &'w world::World,
    id: &str,
    class_name: &str,
) -> std::borrow::Cow<'w, str> {
    if !world.nodes.is_materialized(id) {
        let Some(proj) = world.nodes.projected(id) else {
            return std::borrow::Cow::Borrowed("Default");
        };
        let raw = proj.raw();
        if let Some(s) = raw.property_cow_str("CollisionGroup") {
            return if s.as_ref() == "Default" {
                std::borrow::Cow::Borrowed("Default")
            } else {
                s
            };
        }
        if raw.has_property("CollisionGroupReplicate") {
            if let Some(s) = raw.property_cow_str("CollisionGroupReplicate") {
                let bytes = s.as_bytes();
                if bytes.len() == 1 {
                    return std::borrow::Cow::Borrowed("Default");
                }
                if let Ok(name) = std::str::from_utf8(&bytes[1..]) {
                    return if name == "Default" {
                        std::borrow::Cow::Borrowed("Default")
                    } else {
                        std::borrow::Cow::Owned(name.to_owned())
                    };
                }
            }
            if let Some(v) = raw.property("CollisionGroupReplicate") {
                if let Ok(Some(decoded)) =
                    super::world_aliases::from_wire(class_name, "CollisionGroupReplicate", &v)
                {
                    if let Some(s) = decoded.as_str() {
                        return if s == "Default" {
                            std::borrow::Cow::Borrowed("Default")
                        } else {
                            std::borrow::Cow::Owned(s.to_owned())
                        };
                    }
                }
            }
        }
        return std::borrow::Cow::Borrowed("Default");
    }
    if world.nodes.projected(id).is_none() {
        let Some(node) = world.nodes.peek(id) else {
            return std::borrow::Cow::Borrowed("Default");
        };
        if let Some(v) = node
            .local_overrides
            .get("CollisionGroup")
            .or_else(|| node.properties.get("CollisionGroup"))
        {
            if let Some(s) = v.as_str() {
                return std::borrow::Cow::Borrowed(s);
            }
        }
        if let Some(v) = node.properties.get("CollisionGroupReplicate") {
            if let Ok(Some(decoded)) =
                super::world_aliases::from_wire(class_name, "CollisionGroupReplicate", v)
            {
                if let Some(s) = decoded.as_str() {
                    return if s == "Default" {
                        std::borrow::Cow::Borrowed("Default")
                    } else {
                        std::borrow::Cow::Owned(s.to_owned())
                    };
                }
            }
        }
        return std::borrow::Cow::Borrowed("Default");
    }
    world::get_property_from_world(world, id, "CollisionGroup")
        .ok()
        .and_then(|v| v.as_str().map(ToOwned::to_owned))
        .map(std::borrow::Cow::Owned)
        .unwrap_or(std::borrow::Cow::Borrowed("Default"))
}

fn filtered_in_world(
    world: &world::World,
    id: &str,
    class_name: &str,
    cf: &CompiledFilter<'_>,
) -> mlua::Result<bool> {
    if cf.impossible {
        return Ok(false);
    }
    if cf.has_instance_filters && !instance_passes_ancestor_filters(world, id, cf) {
        return Ok(false);
    }
    if cf.brute_force {
        return Ok(true);
    }
    let can_collide = read_bool_prop_fast(world, id, "CanCollide");
    if cf.respect_collide {
        if can_collide == Some(false) {
            return Ok(false);
        }
    } else if can_collide == Some(false) && read_bool_prop_fast(world, id, "CanQuery") == Some(false) {
        return Ok(false);
    }

    let part_group = read_collision_group_cow(world, id, class_name);
    let owned_table;
    let (table, default_mask, query_id, query_mask) = if let Some(t) = cf.groups {
        (t, cf.default_mask, cf.query_id, cf.query_mask)
    } else {
        owned_table = group_table_in_world(world, id)?;
        let d = owned_table
            .rows
            .iter()
            .find(|r| r.id == 0)
            .ok_or_else(|| err("collision group data lacks Default"))?;
        let q = owned_table
            .rows
            .iter()
            .find(|r| r.name == cf.collision_group)
            .unwrap_or(d);
        (&owned_table, d.mask, q.id, q.mask)
    };

    if !table.complete && (part_group.as_ref() != "Default" || cf.collision_group != "Default") {
        return Err(err("collision group matrix is unavailable"));
    }

    let (part_id, part_mask) = if part_group.as_ref() == "Default" {
        (0u8, default_mask)
    } else {
        table
            .rows
            .iter()
            .find(|r| r.name == part_group.as_ref())
            .map(|r| (r.id, r.mask))
            .unwrap_or((0u8, default_mask))
    };

    if part_mask & (1u32 << query_id) == 0 || query_mask & (1u32 << part_id) == 0 {
        return Ok(false);
    }
    Ok(true)
}

#[inline]
fn single_return(value: Value) -> MultiValue {
    let mut mv = MultiValue::new();
    mv.push_back(value);
    mv
}

/// March a single ray against candidate parts in `root`. Shared by
/// `Workspace:Raycast`, `FindPartOnRay*`, and the local mouse/VirtualUser pick.
pub(crate) struct RayPick {
    pub distance: f64,
    pub id: String,
    pub normal: [f64; 3],
    pub material: Json,
}

#[allow(clippy::too_many_arguments)]
fn cast_ray_in_world(
    ctx: &WorldRef,
    world: &world::World,
    root: &str,
    origin: [f64; 3],
    direction: [f64; 3],
    length: f64,
    filter: &Filter,
    groups: Option<&GroupTable>,
    work: &mut usize,
) -> mlua::Result<Option<RayPick>> {
    let cf = CompiledFilter::new(filter, groups)?;
    if cf.impossible {
        return Ok(None);
    }
    let check_default_group = cf.needs_default_group_check;
    let force_fallback_for_group = cf.blocks_fast_cull();

    let inv_dir = [
        if direction[0] != 0.0 { 1.0 / direction[0] } else { 0.0 },
        if direction[1] != 0.0 { 1.0 / direction[1] } else { 0.0 },
        if direction[2] != 0.0 { 1.0 / direction[2] } else { 0.0 },
    ];
    let mut cur_limit = length;
    let mut ray_aabb = WorldAabb::from_ray(origin, direction, cur_limit);

    let mut membership = std::collections::HashMap::new();
    membership.insert(root.to_owned(), true);
    let mut root_work = 0usize;

    let mut best: Option<(f64, &str, [f64; 3], Json)> = None;
    let better = |distance: f64, id: &str, best: &Option<(f64, &str, [f64; 3], Json)>| -> bool {
        match best {
            None => true,
            Some((d, best_id, ..)) => distance < *d || (distance == *d && id < *best_id),
        }
    };

    for id in world.nodes.ids() {
        if id == root || !world.nodes.is_live(id) {
            continue;
        }
        let Some(class_name) = world.nodes.class_name(id) else {
            continue;
        };
        let part_class = part_class_info(class_name);
        if part_class == PartClass::NotPart {
            continue;
        }

        let cull = if force_fallback_for_group {
            FastCull::Fallback
        } else {
            fast_cull_part(
                world,
                id,
                class_name,
                part_class,
                ray_aabb,
                ShapeMode::Lenient,
                false,
                true,
                false,
                check_default_group,
            )
        };

        match cull {
            FastCull::Culled => continue,
            FastCull::Candidate(pose) => {
                if !ray_overlaps_center_extents(
                    origin,
                    direction,
                    inv_dir,
                    pose.pos,
                    pose.ext,
                    cur_limit,
                ) {
                    continue;
                }
                if !in_root_fast(world, id, root, &mut membership, &mut root_work)? {
                    continue;
                }
                if !filtered_in_world(world, id, class_name, &cf)? {
                    continue;
                }
                let delta = [
                    origin[0] - pose.pos[0],
                    origin[1] - pose.pos[1],
                    origin[2] - pose.pos[2],
                ];
                let (local_o, local_d) = if pose.is_identity {
                    (delta, direction)
                } else {
                    (mul_t(pose.rot, delta), mul_t(pose.rot, direction))
                };
                let Some((distance, local_normal)) =
                    ray_primitive(local_o, local_d, pose.half(), pose.shape, cur_limit)
                else {
                    continue;
                };
                if better(distance, id, &best) {
                    let normal = if pose.is_identity {
                        local_normal
                    } else {
                        [
                            pose.rot[0] * local_normal[0]
                                + pose.rot[1] * local_normal[1]
                                + pose.rot[2] * local_normal[2],
                            pose.rot[3] * local_normal[0]
                                + pose.rot[4] * local_normal[1]
                                + pose.rot[5] * local_normal[2],
                            pose.rot[6] * local_normal[0]
                                + pose.rot[7] * local_normal[1]
                                + pose.rot[8] * local_normal[2],
                        ]
                    };
                    let material = world::get_property_from_world(world, id, "Material")
                        .map_err(|_| err("ray hit material is unavailable"))?;
                    cur_limit = distance;
                    ray_aabb = WorldAabb::from_ray(origin, direction, cur_limit);
                    best = Some((distance, id, normal, material));
                }
            }
            FastCull::Fallback => {
                if !in_root_fast(world, id, root, &mut membership, &mut root_work)? {
                    continue;
                }
                if !filtered_in_world(world, id, class_name, &cf)? {
                    continue;
                }
                if part_class == PartClass::Terrain {
                    let sparse_hit = terrain_voxels::raycast_terrain_grid(
                        ctx,
                        id,
                        origin,
                        direction,
                        cur_limit,
                        cf.ignore_water,
                        work,
                    )?;
                    let snap_limit = sparse_hit.as_ref().map_or(cur_limit, |(t, _, _)| *t);
                    let snap_hit = match world::get_property_from_world(world, id, "CollisionGeometry")
                    {
                        Ok(data) => match data.get("kind").and_then(Json::as_str) {
                            Some("voxel_grid") => ray_voxel_grid(
                                &data,
                                origin,
                                direction,
                                snap_limit,
                                cf.ignore_water,
                                work,
                            )?,
                            Some("triangle_mesh") => {
                                ray_mesh(ctx, id, &data, origin, direction, snap_limit, work)?.map(
                                    |(t, n)| {
                                        (t, n, data.get("material").cloned().unwrap_or(Json::Null))
                                    },
                                )
                            }
                            _ => {
                                return Err(err(
                                    "ray query Terrain collision geometry is unavailable",
                                ))
                            }
                        },
                        Err(_) => None,
                    };
                    let hit = match (sparse_hit, snap_hit) {
                        (Some(a), Some(b)) => Some(if b.0 < a.0 { b } else { a }),
                        (Some(a), None) => Some(a),
                        (None, Some(b)) => Some(b),
                        (None, None) => None,
                    };
                    if let Some((distance, normal, material)) = hit {
                        if better(distance, id, &best) {
                            if material.is_null() {
                                return Err(err("ray hit material is unavailable"));
                            }
                            cur_limit = distance;
                            ray_aabb = WorldAabb::from_ray(origin, direction, cur_limit);
                            best = Some((distance, id, normal, material));
                        }
                    }
                    continue;
                }

                let size = point(&world::get_property_from_world(world, id, "Size")?)?;
                let frame = read_frame(&world::get_property_from_world(world, id, "CFrame")?)?;
                let half = [size[0] * 0.5, size[1] * 0.5, size[2] * 0.5];
                if part_class == PartClass::TriangleMesh {
                    let Ok(data) = world::get_property_from_world(world, id, "CollisionGeometry")
                    else {
                        let ext = obb_world_extents(&frame.rotation, half, false);
                        if !ray_aabb.overlaps_center_extents(frame.position, ext) {
                            continue;
                        }
                        let delta = [
                            origin[0] - frame.position[0],
                            origin[1] - frame.position[1],
                            origin[2] - frame.position[2],
                        ];
                        let local_o = mul_t(frame.rotation, delta);
                        let local_d = mul_t(frame.rotation, direction);
                        let Some((distance, local_normal)) =
                            ray_primitive(local_o, local_d, half, 1, cur_limit)
                        else {
                            continue;
                        };
                        if better(distance, id, &best) {
                            let normal = [
                                frame.rotation[0] * local_normal[0]
                                    + frame.rotation[1] * local_normal[1]
                                    + frame.rotation[2] * local_normal[2],
                                frame.rotation[3] * local_normal[0]
                                    + frame.rotation[4] * local_normal[1]
                                    + frame.rotation[5] * local_normal[2],
                                frame.rotation[6] * local_normal[0]
                                    + frame.rotation[7] * local_normal[1]
                                    + frame.rotation[8] * local_normal[2],
                            ];
                            let material = world::get_property_from_world(world, id, "Material")
                                .map_err(|_| err("ray hit material is unavailable"))?;
                            cur_limit = distance;
                            ray_aabb = WorldAabb::from_ray(origin, direction, cur_limit);
                            best = Some((distance, id, normal, material));
                        }
                        continue;
                    };
                    let Some((distance, normal)) =
                        ray_mesh(ctx, id, &data, origin, direction, cur_limit, work)?
                    else {
                        continue;
                    };
                    if better(distance, id, &best) {
                        let material = if let Some(m) = data.get("material") {
                            m.clone()
                        } else {
                            world::get_property_from_world(world, id, "Material")
                                .map_err(|_| err("ray hit material is unavailable"))?
                        };
                        cur_limit = distance;
                        ray_aabb = WorldAabb::from_ray(origin, direction, cur_limit);
                        best = Some((distance, id, normal, material));
                    }
                    continue;
                }

                let ext = obb_world_extents(&frame.rotation, half, false);
                if !ray_aabb.overlaps_center_extents(frame.position, ext) {
                    continue;
                }
                let delta = [
                    origin[0] - frame.position[0],
                    origin[1] - frame.position[1],
                    origin[2] - frame.position[2],
                ];
                let local_o = mul_t(frame.rotation, delta);
                let local_d = mul_t(frame.rotation, direction);
                let shape = read_part_shape_fast(world, id, part_class, ShapeMode::Lenient)
                    .unwrap_or(1);
                let Some((distance, local_normal)) =
                    ray_primitive(local_o, local_d, half, shape, cur_limit)
                else {
                    continue;
                };
                if better(distance, id, &best) {
                    let normal = [
                        frame.rotation[0] * local_normal[0]
                            + frame.rotation[1] * local_normal[1]
                            + frame.rotation[2] * local_normal[2],
                        frame.rotation[3] * local_normal[0]
                            + frame.rotation[4] * local_normal[1]
                            + frame.rotation[5] * local_normal[2],
                        frame.rotation[6] * local_normal[0]
                            + frame.rotation[7] * local_normal[1]
                            + frame.rotation[8] * local_normal[2],
                    ];
                    let material = world::get_property_from_world(world, id, "Material")
                        .map_err(|_| err("ray hit material is unavailable"))?;
                    cur_limit = distance;
                    ray_aabb = WorldAabb::from_ray(origin, direction, cur_limit);
                    best = Some((distance, id, normal, material));
                }
            }
        }
    }

    Ok(best.map(|(distance, id, normal, material)| RayPick {
        distance,
        id: id.to_owned(),
        normal,
        material,
    }))
}

fn raycast(lua: &Lua, ctx: &WorldRef, root: &str, args: MultiValue) -> mlua::Result<MultiValue> {
    let arg_len = args.len();
    if !(2..=3).contains(&arg_len) {
        return Err(err(
            "Raycast expects origin, direction and optional RaycastParams",
        ));
    }
    let mut iter = args.into_iter();
    let arg0 = iter.next().unwrap();
    let arg1 = iter.next().unwrap();
    let arg2 = iter.next();

    let origin = read_vec(&arg0)?;
    let mut direction = read_vec(&arg1)?;
    let length = direction[0].hypot(direction[1]).hypot(direction[2]);
    if length > MAX_DISTANCE {
        return Err(err("Raycast direction exceeds 15000 studs"));
    }
    if length == 0. {
        return Ok(single_return(Value::Nil));
    }
    for x in &mut direction {
        *x /= length
    }
    let filter = if let Some(value) = arg2.as_ref().filter(|v| !matches!(v, Value::Nil)) {
        if !misc_values::query_params_belongs_to(value, ctx) {
            return Err(err("RaycastParams belongs to another world"));
        }
        let config =
            misc_values::query_config(value).ok_or_else(|| err("RaycastParams expected"))?;
        if config.overlap {
            return Err(err("RaycastParams expected"));
        }
        query_filter(&config)
    } else {
        Filter::default()
    };
    if filter.margin != 0. {
        return Err(err(
            "Raycast Margin is unavailable; use Spherecast for explicit sphere casting",
        ));
    }

    let best = {
        let world = ctx.borrow();
        part_queries::validate_root_in_world(&world, root, "Raycast")?;
        if world.nodes.len() > MAX_CANDIDATES {
            return Err(err("ray query geometry work limit exceeded"));
        }
        let groups = if filter.brute_force {
            None
        } else {
            Some(group_table_in_world(&world, root)?)
        };
        let mut work = 0usize;
        cast_ray_in_world(
            ctx,
            &world,
            root,
            origin,
            direction,
            length,
            &filter,
            groups.as_ref(),
            &mut work,
        )?
    };

    let value = if let Some(RayPick {
        distance,
        id,
        normal,
        material,
    }) = best
    {
        let p = [
            origin[0] + direction[0] * distance,
            origin[1] + direction[1] * distance,
            origin[2] + direction[2] * distance,
        ];
        if !p
            .iter()
            .all(|x| x.is_finite() && x.abs() <= f32::MAX as f64)
        {
            return Err(err("ray position exceeds finite Vector3 range"));
        }
        Value::UserData(lua.create_userdata(Hit {
            world: Rc::downgrade(ctx),
            id,
            position: [p[0] as f32, p[1] as f32, p[2] as f32],
            normal: [normal[0] as f32, normal[1] as f32, normal[2] as f32],
            distance,
            material,
        })?)
    } else {
        Value::Nil
    };
    Ok(single_return(value))
}

/// Pick the nearest part along a world ray without needing a Luau VM. Used by
/// the local pointer/mouse pipeline. Returns `None` when nothing is hit.
pub(crate) fn pick_ray(
    ctx: &WorldRef,
    root: &str,
    origin: [f64; 3],
    direction: [f64; 3],
    length: f64,
    exclude: &[String],
) -> mlua::Result<Option<RayPick>> {
    if length <= 0. || length > MAX_DISTANCE {
        return Ok(None);
    }
    let mut unit = direction;
    let len = unit[0].hypot(unit[1]).hypot(unit[2]);
    if len == 0. || !len.is_finite() {
        return Ok(None);
    }
    for v in &mut unit {
        *v /= len;
    }
    let filter = Filter {
        exclude: exclude.to_vec(),
        ..Filter::default()
    };
    let world = ctx.borrow();
    if world.nodes.len() > MAX_CANDIDATES {
        return Err(err("ray query geometry work limit exceeded"));
    }
    let groups = group_table_in_world(&world, root).ok();
    let mut work = 0usize;
    cast_ray_in_world(
        ctx,
        &world,
        root,
        origin,
        unit,
        length,
        &filter,
        groups.as_ref(),
        &mut work,
    )
}

/// Legacy `FindPartOnRay*` family. Returns hit part, position, normal and
/// material in the historic multi-return shape, using the real raycast.
fn legacy_ray(
    lua: &Lua,
    ctx: &WorldRef,
    root: &str,
    args: MultiValue,
    mode: &str,
) -> mlua::Result<MultiValue> {
    let args: Vec<Value> = args.into_iter().collect();
    part_queries::validate_root(ctx, root, "legacy ray")?;
    let ray_pos = |v: &Value| -> mlua::Result<[f64; 3]> {
        let ud = match v {
            Value::UserData(ud) => ud,
            _ => return Err(err("Ray expected")),
        };
        let ray = ud.borrow::<super::misc_values::Ray>()?;
        Ok([
            ray.origin[0] as f64,
            ray.origin[1] as f64,
            ray.origin[2] as f64,
        ])
    };
    let ray_dir = |v: &Value| -> mlua::Result<[f64; 3]> {
        let ud = match v {
            Value::UserData(ud) => ud,
            _ => return Err(err("Ray expected")),
        };
        let ray = ud.borrow::<super::misc_values::Ray>()?;
        Ok([
            ray.direction[0] as f64,
            ray.direction[1] as f64,
            ray.direction[2] as f64,
        ])
    };
    let parse_instance_table = |v: &Value| -> mlua::Result<Vec<String>> {
        let Value::Table(list) = v else {
            return Err(err("legacy ray filter requires an array of Instances"));
        };
        let mut out = Vec::new();
        for i in 1..=4097 {
            let item: Value = list.raw_get(i)?;
            if matches!(item, Value::Nil) {
                break;
            }
            if i > 4096 {
                return Err(err("legacy ray filter limit exceeded"));
            }
            if !world::instance_belongs_to(&item, ctx) {
                return Err(err("legacy ray filter belongs to another world"));
            }
            let id =
                world::instance_id(&item).ok_or_else(|| err("legacy ray filter requires Instances"))?;
            out.push(id);
        }
        Ok(out)
    };
    let is_whitelist = matches!(mode, "FindPartOnRayWithWhitelist" | "FindPartOnRayWithWhiteList");
    let is_ignore_list = mode == "FindPartOnRayWithIgnoreList";
    let (origin, direction, mut filter) = match args.first() {
        Some(Value::UserData(_)) => {
            let origin = ray_pos(&args[0])?;
            let direction = ray_dir(&args[0])?;
            let mut filter = Filter::default();
            if is_whitelist {
                let list = args
                    .get(1)
                    .ok_or_else(|| err("FindPartOnRayWithWhitelist requires a filter table"))?;
                filter.include = parse_instance_table(list)?;
                filter.include_active = true;
                if let Some(Value::Boolean(v)) = args.get(2) {
                    filter.ignore_water = *v;
                }
            } else if is_ignore_list {
                let list = args
                    .get(1)
                    .ok_or_else(|| err("FindPartOnRayWithIgnoreList requires a filter table"))?;
                filter.exclude = parse_instance_table(list)?;
                if let Some(Value::Boolean(v)) = args.get(3) {
                    filter.ignore_water = *v;
                }
            } else {
                if let Some(v) = args.get(1).filter(|v| !matches!(v, Value::Nil)) {
                    if let Value::Table(_) = v {
                        filter.exclude = parse_instance_table(v)?;
                    } else {
                        if !world::instance_belongs_to(v, ctx) {
                            return Err(err("ignored Instance belongs to another world"));
                        }
                        let id = world::instance_id(v).ok_or_else(|| {
                            err("ignoreDescendantsInstance requires an Instance or nil")
                        })?;
                        filter.exclude.push(id);
                    }
                }
                if let Some(Value::Boolean(v)) = args.get(3) {
                    filter.ignore_water = *v;
                }
            }
            (origin, direction, filter)
        }
        Some(a) => {
            let origin = read_vec(a)?;
            let Some(b) = args.get(1) else {
                return Err(err("legacy ray requires a direction"));
            };
            let direction = read_vec(b)?;
            (origin, direction, Filter::default())
        }
        None => return Err(err("legacy ray requires a Ray")),
    };
    let length = direction[0].hypot(direction[1]).hypot(direction[2]);
    if length == 0. || !length.is_finite() {
        return Ok(single_return(Value::Nil));
    }
    if length > MAX_DISTANCE {
        return Err(err("legacy ray direction exceeds 15000 studs"));
    }
    let unit = [
        direction[0] / length,
        direction[1] / length,
        direction[2] / length,
    ];
    let pick = {
        let world = ctx.borrow();
        if world.nodes.len() > MAX_CANDIDATES {
            return Err(err("ray query geometry work limit exceeded"));
        }
        let mut work = 0usize;
        let groups = group_table_in_world(&world, root).ok();
        let mut pick = cast_ray_in_world(
            ctx,
            &world,
            root,
            origin,
            unit,
            length,
            &filter,
            groups.as_ref(),
            &mut work,
        )?;
        if filter.ignore_water {
            while let Some(found) = pick.as_ref() {
                let water = world::get_property_from_world(&world, &found.id, "Material")
                    .ok()
                    .is_some_and(|v| {
                        v.pointer("/$enum/name").and_then(Json::as_str) == Some("Water")
                            || v.pointer("/$enum/value").and_then(Json::as_i64) == Some(2048)
                    });
                if !water {
                    break;
                }
                filter.exclude.push(found.id.clone());
                pick = cast_ray_in_world(
                    ctx,
                    &world,
                    root,
                    origin,
                    unit,
                    length,
                    &filter,
                    groups.as_ref(),
                    &mut work,
                )?;
            }
        }
        pick
    };
    let Some(found) = pick else {
        return Ok(single_return(Value::Nil));
    };
    let position = [
        origin[0] + unit[0] * found.distance,
        origin[1] + unit[1] * found.distance,
        origin[2] + unit[2] * found.distance,
    ];
    let material = json!({
        "$enum": {
            "type": "Material",
            "value": material_value(&found.material).unwrap_or(256)
        }
    });
    Ok(MultiValue::from_vec(vec![
        world::instance(lua, ctx, &found.id)?,
        Value::Vector(Vector::new(
            position[0] as f32,
            position[1] as f32,
            position[2] as f32,
        )),
        Value::Vector(Vector::new(
            found.normal[0] as f32,
            found.normal[1] as f32,
            found.normal[2] as f32,
        )),
        values::from_json(lua, &material)?,
    ]))
}

fn find_part_on_ray(l: &Lua, c: &WorldRef, i: &str, a: MultiValue) -> mlua::Result<MultiValue> {
    legacy_ray(l, c, i, a, "FindPartOnRay")
}
fn find_part_on_ray_with_ignore_list(
    l: &Lua,
    c: &WorldRef,
    i: &str,
    a: MultiValue,
) -> mlua::Result<MultiValue> {
    legacy_ray(l, c, i, a, "FindPartOnRayWithIgnoreList")
}
fn find_part_on_ray_with_whitelist(
    l: &Lua,
    c: &WorldRef,
    i: &str,
    a: MultiValue,
) -> mlua::Result<MultiValue> {
    legacy_ray(l, c, i, a, "FindPartOnRayWithWhitelist")
}
fn find_part_on_ray_lower(l: &Lua, c: &WorldRef, i: &str, a: MultiValue) -> mlua::Result<MultiValue> {
    legacy_ray(l, c, i, a, "findPartOnRay")
}
fn axes(c: &CFrameValue) -> [[f64; 3]; 3] {
    [
        [c.rotation[0], c.rotation[3], c.rotation[6]],
        [c.rotation[1], c.rotation[4], c.rotation[7]],
        [c.rotation[2], c.rotation[5], c.rotation[8]],
    ]
}
fn axes_rot(rot: &[f64; 9]) -> [[f64; 3]; 3] {
    [
        [rot[0], rot[3], rot[6]],
        [rot[1], rot[4], rot[7]],
        [rot[2], rot[5], rot[8]],
    ]
}
fn boxes_overlap_with_axes(
    a_pos: [f64; 3],
    aa: [[f64; 3]; 3],
    ah: [f64; 3],
    b_pos: [f64; 3],
    bb: [[f64; 3]; 3],
    bh: [f64; 3],
) -> bool {
    let delta = [
        b_pos[0] - a_pos[0],
        b_pos[1] - a_pos[1],
        b_pos[2] - a_pos[2],
    ];
    let dot = |x: [f64; 3], y: [f64; 3]| x[0] * y[0] + x[1] * y[1] + x[2] * y[2];
    let separated = |axis: [f64; 3]| {
        let ra = ah[0] * dot(axis, aa[0]).abs()
            + ah[1] * dot(axis, aa[1]).abs()
            + ah[2] * dot(axis, aa[2]).abs();
        let rb = bh[0] * dot(axis, bb[0]).abs()
            + bh[1] * dot(axis, bb[1]).abs()
            + bh[2] * dot(axis, bb[2]).abs();
        dot(axis, delta).abs() > ra + rb
    };
    for axis in aa {
        if separated(axis) {
            return false;
        }
    }
    for axis in bb {
        if separated(axis) {
            return false;
        }
    }
    for x in aa {
        for y in bb {
            let c = [
                x[1] * y[2] - x[2] * y[1],
                x[2] * y[0] - x[0] * y[2],
                x[0] * y[1] - x[1] * y[0],
            ];
            if separated(c) {
                return false;
            }
        }
    }
    true
}
fn boxes_overlap(a: &CFrameValue, ah: [f64; 3], b: &CFrameValue, bh: [f64; 3]) -> bool {
    boxes_overlap_with_axes(a.position, axes(a), ah, b.position, axes(b), bh)
}
#[cfg(test)]
fn sweep_box_box(
    moving: &CFrameValue,
    mh: [f64; 3],
    direction: [f64; 3],
    limit: f64,
    target: &CFrameValue,
    th: [f64; 3],
) -> Option<(f64, [f64; 3], [f64; 3])> {
    let ma = axes(moving);
    let ta = axes(target);
    let delta = [
        moving.position[0] - target.position[0],
        moving.position[1] - target.position[1],
        moving.position[2] - target.position[2],
    ];
    let dot = |a: [f64; 3], b: [f64; 3]| a[0] * b[0] + a[1] * b[1] + a[2] * b[2];
    let mut axes = Vec::with_capacity(15);
    axes.extend(ma);
    axes.extend(ta);
    for a in ma {
        for b in ta {
            axes.push([
                a[1] * b[2] - a[2] * b[1],
                a[2] * b[0] - a[0] * b[2],
                a[0] * b[1] - a[1] * b[0],
            ])
        }
    }
    let (mut enter, mut exit) = (f64::NEG_INFINITY, f64::INFINITY);
    let mut normal = [0.; 3];
    for mut axis in axes {
        let mag = axis[0].hypot(axis[1]).hypot(axis[2]);
        if mag < 1e-10 {
            continue;
        }
        for x in &mut axis {
            *x /= mag
        }
        let r1 = (0..3).map(|i| mh[i] * dot(axis, ma[i]).abs()).sum::<f64>();
        let r2 = (0..3).map(|i| th[i] * dot(axis, ta[i]).abs()).sum::<f64>();
        let radius = r1 + r2;
        let c = dot(delta, axis);
        let v = dot(direction, axis);
        if v == 0. {
            if c.abs() > radius {
                return None;
            }
            continue;
        }
        let t1 = (-radius - c) / v;
        let t2 = (radius - c) / v;
        let lo = t1.min(t2);
        let hi = t1.max(t2);
        if lo > enter {
            enter = lo;
            normal = if v > 0. {
                [-axis[0], -axis[1], -axis[2]]
            } else {
                axis
            }
        }
        exit = exit.min(hi);
        if enter > exit {
            return None;
        }
    }
    if enter <= 0. || enter > limit || !enter.is_finite() {
        return None;
    }
    let mut point = target.position;
    for i in 0..3 {
        let sign = if dot(ta[i], normal) >= 0. { 1. } else { -1. };
        for k in 0..3 {
            point[k] += ta[i][k] * th[i] * sign
        }
    }
    Some((enter, normal, point))
}
#[derive(Clone, Copy, Default)]
struct CastVertex {
    delta: [f64; 3],
    target: [f64; 3],
}
#[derive(Clone, Copy)]
struct CastSimplex {
    vertices: [CastVertex; 4],
    count: usize,
}
struct CastWitness {
    delta: [f64; 3],
    target: [f64; 3],
    distance: f64,
}
fn dot3(a: [f64; 3], b: [f64; 3]) -> f64 {
    a[0] * b[0] + a[1] * b[1] + a[2] * b[2]
}
fn sub3(a: [f64; 3], b: [f64; 3]) -> [f64; 3] {
    [a[0] - b[0], a[1] - b[1], a[2] - b[2]]
}
fn add3(a: [f64; 3], b: [f64; 3]) -> [f64; 3] {
    [a[0] + b[0], a[1] + b[1], a[2] + b[2]]
}
fn scale3(a: [f64; 3], s: f64) -> [f64; 3] {
    [a[0] * s, a[1] * s, a[2] * s]
}
fn length3(a: [f64; 3]) -> f64 {
    a[0].hypot(a[1]).hypot(a[2])
}
fn cast_weights(simplex: &CastSimplex, indices: &[usize]) -> Option<[f64; 4]> {
    let count = indices.len();
    let origin = simplex.vertices[indices[0]].delta;
    let mut basis = [[0.; 3]; 3];
    let mut upper = [[0.; 3]; 3];
    let mut rhs = [0.; 3];
    let mut weights = [0.; 4];
    for col in 0..count.saturating_sub(1) {
        let edge = sub3(simplex.vertices[indices[col + 1]].delta, origin);
        let mut residual = edge;
        for row in 0..col {
            upper[row][col] = dot3(basis[row], residual);
            residual = sub3(residual, scale3(basis[row], upper[row][col]))
        }
        upper[col][col] = length3(residual);
        if upper[col][col] <= length3(edge) * 1e-14 {
            return None;
        }
        basis[col] = scale3(residual, 1. / upper[col][col]);
        rhs[col] = -dot3(basis[col], origin)
    }
    weights[0] = 1.;
    for row in (0..count.saturating_sub(1)).rev() {
        let mut value = rhs[row];
        for col in row + 1..count.saturating_sub(1) {
            value -= upper[row][col] * weights[col + 1]
        }
        weights[row + 1] = value / upper[row][row];
        weights[0] -= weights[row + 1]
    }
    if weights[..count].iter().any(|w| *w < -1e-12) {
        return None;
    }
    let mut total = 0.;
    for w in &mut weights[..count] {
        *w = w.max(0.);
        total += *w;
    }
    if total == 0. {
        return None;
    }
    for w in &mut weights[..count] {
        *w /= total
    }
    Some(weights)
}
fn reduce_simplex(simplex: &mut CastSimplex) -> CastWitness {
    let mut best = CastWitness {
        delta: [0.; 3],
        target: [0.; 3],
        distance: f64::INFINITY,
    };
    let original = *simplex;
    let mut reduced = CastSimplex {
        vertices: [CastVertex::default(); 4],
        count: 0,
    };
    for mask in 1..(1 << original.count) {
        let mut ids_buf = [0usize; 4];
        let mut id_len = 0usize;
        for i in 0..original.count {
            if mask & (1 << i) != 0 {
                ids_buf[id_len] = i;
                id_len += 1;
            }
        }
        let ids = &ids_buf[..id_len];
        let Some(weights) = cast_weights(&original, ids) else {
            continue;
        };
        let mut delta = [0.; 3];
        let mut target = [0.; 3];
        for (i, id) in ids.iter().enumerate() {
            delta = add3(delta, scale3(original.vertices[*id].delta, weights[i]));
            target = add3(target, scale3(original.vertices[*id].target, weights[i]))
        }
        let distance = length3(delta);
        if distance >= best.distance {
            continue;
        }
        best = CastWitness {
            delta,
            target,
            distance,
        };
        reduced.count = 0;
        for (i, id) in ids.iter().enumerate() {
            if weights[i] > 0. {
                reduced.vertices[reduced.count] = original.vertices[*id];
                reduced.count += 1
            }
        }
    }
    *simplex = reduced;
    best
}
fn cast_distance<S: Fn([f64; 3]) -> CastVertex>(
    support: S,
    work: &mut usize,
) -> mlua::Result<CastWitness> {
    let mut s = CastSimplex {
        vertices: [CastVertex::default(); 4],
        count: 1,
    };
    s.vertices[0] = support([1., 0., 0.]);
    for _ in 0..96 {
        *work = (*work).saturating_add(16);
        if *work > 1_000_000 {
            return Err(err("ray query geometry work limit exceeded"));
        }
        let closest = reduce_simplex(&mut s);
        if closest.distance <= 1e-8 {
            return Ok(closest);
        }
        let normal = scale3(closest.delta, 1. / closest.distance);
        let next = support(scale3(normal, -1.));
        let gap = dot3(next.delta, normal);
        if closest.distance - gap <= 1e-10 * closest.distance.max(1.) {
            return Ok(closest);
        }
        if s.count == 4 {
            return Err(err("convex cast simplex did not converge"));
        }
        s.vertices[s.count] = next;
        s.count += 1
    }
    Err(err("convex cast distance did not converge"))
}
struct ConvexHit {
    distance: f64,
    point: [f64; 3],
    normal: [f64; 3],
}
#[cfg(test)]
fn cast_convex<M, T>(
    direction: [f64; 3],
    limit: f64,
    moving: M,
    target: T,
    work: &mut usize,
) -> mlua::Result<Option<ConvexHit>>
where
    M: Fn([f64; 3]) -> [f64; 3],
    T: Fn([f64; 3]) -> [f64; 3],
{
    let (mut travel, mut previous) = (0., [0.; 3]);
    for _ in 0..96 {
        let support = |axis: [f64; 3]| {
            let target_point = target(scale3(axis, -1.));
            let moving_point = add3(moving(axis), scale3(direction, travel));
            CastVertex {
                delta: sub3(moving_point, target_point),
                target: target_point,
            }
        };
        let closest = cast_distance(support, work)?;
        if closest.distance <= 1e-8 {
            return Ok(Some(ConvexHit {
                distance: travel,
                point: closest.target,
                normal: previous,
            }));
        }
        let normal = scale3(closest.delta, 1. / closest.distance);
        let closing = -dot3(normal, direction);
        if closing <= 0. {
            return Ok(None);
        }
        let gap = dot3(support(scale3(normal, -1.)).delta, normal);
        if travel == limit {
            return Ok(None);
        }
        let estimated = travel + gap / closing;
        if estimated - limit > 1e-10 * limit.max(1.) {
            return Ok(None);
        }
        let next = estimated.min(limit);
        if next <= travel {
            return Err(err("convex cast could not advance"));
        }
        travel = next;
        previous = normal
    }
    Err(err("convex cast contact did not converge"))
}
#[cfg(test)]
fn box_support(axes: [[f64; 3]; 3], half: [f64; 3], axis: [f64; 3]) -> [f64; 3] {
    let mut p = [0.; 3];
    for i in 0..3 {
        p = add3(
            p,
            scale3(
                axes[i],
                if dot3(axes[i], axis) >= 0. {
                    half[i]
                } else {
                    -half[i]
                },
            ),
        )
    }
    p
}
fn primitive_support(half: [f64; 3], shape: i64, axis: [f64; 3]) -> [f64; 3] {
    if shape == 1 {
        return [
            if axis[0] >= 0. { half[0] } else { -half[0] },
            if axis[1] >= 0. { half[1] } else { -half[1] },
            if axis[2] >= 0. { half[2] } else { -half[2] },
        ];
    }
    if shape == 0 || shape == 2 {
        let first = if shape == 2 { 1 } else { 0 };
        let mut denom: f64 = 0.;
        for i in first..3 {
            denom = denom.hypot(half[i] * axis[i])
        }
        let mut p = [0.; 3];
        for i in 0..3 {
            if i < first {
                p[i] = if axis[i] >= 0. { half[i] } else { -half[i] }
            } else {
                p[i] = if denom > 0. {
                    half[i] * (half[i] * axis[i] / denom)
                } else {
                    0.
                }
            }
        }
        return p;
    }
    let mut low = [
        if axis[0] >= 0. { half[0] } else { -half[0] },
        -half[1],
        if axis[2] >= 0. { half[2] } else { -half[2] },
    ];
    let mut high = low;
    high[1] = half[1];
    if shape == 3 {
        high[2] = half[2]
    } else {
        high[0] = half[0];
        high[2] = -half[2]
    }
    if dot3(high, axis) > dot3(low, axis) {
        low = high
    }
    low
}
fn primitive_world_support(
    frame: &CFrameValue,
    half: [f64; 3],
    shape: i64,
    axis: [f64; 3],
) -> [f64; 3] {
    let local = primitive_support(half, shape, mul_t(frame.rotation, axis));
    add3(
        frame.position,
        [
            frame.rotation[0] * local[0]
                + frame.rotation[1] * local[1]
                + frame.rotation[2] * local[2],
            frame.rotation[3] * local[0]
                + frame.rotation[4] * local[1]
                + frame.rotation[5] * local[2],
            frame.rotation[6] * local[0]
                + frame.rotation[7] * local[1]
                + frame.rotation[8] * local[2],
        ],
    )
}
fn sphere_box(center: [f64; 3], radius: f64, frame: &CFrameValue, half: [f64; 3]) -> bool {
    let d = [
        center[0] - frame.position[0],
        center[1] - frame.position[1],
        center[2] - frame.position[2],
    ];
    let local = mul_t(frame.rotation, d);
    let mut dist = 0.;
    for i in 0..3 {
        let gap = (local[i].abs() - half[i]).max(0.);
        dist += gap * gap
    }
    dist <= radius * radius
}
fn sphere_box_rot(
    center: [f64; 3],
    radius_sq: f64,
    pos: [f64; 3],
    rot: &[f64; 9],
    is_identity: bool,
    half: [f64; 3],
) -> bool {
    let d = [center[0] - pos[0], center[1] - pos[1], center[2] - pos[2]];
    let local = if is_identity { d } else { mul_t(*rot, d) };
    let mut dist = 0.;
    for i in 0..3 {
        let gap = (local[i].abs() - half[i]).max(0.);
        dist += gap * gap;
    }
    dist <= radius_sq
}

fn overlap_query(
    lua: &Lua,
    ctx: &WorldRef,
    root: &str,
    method: &str,
    args: MultiValue,
) -> mlua::Result<MultiValue> {
    let arg_len = args.len();
    if !(2..=3).contains(&arg_len) {
        return Err(err(
            "overlap query expects shape arguments and optional OverlapParams",
        ));
    }
    let mut iter = args.into_iter();
    let arg0 = iter.next().unwrap();
    let arg1 = iter.next().unwrap();
    let arg2 = iter.next();

    part_queries::validate_root(ctx, root, "overlap query")?;
    let (shape, half, radius) = if method == "GetPartBoundsInBox" {
        let cf = match &arg0 {
            Value::UserData(u) => u.borrow::<CFrameValue>()?.clone(),
            _ => return Err(err("CFrame expected")),
        };
        let size = read_vec(&arg1)?;
        if size.iter().any(|x| *x < 0.) {
            return Err(err("box size must be non-negative"));
        }
        (cf, [size[0] * 0.5, size[1] * 0.5, size[2] * 0.5], None)
    } else {
        let center = read_vec(&arg0)?;
        let r = match arg1 {
            Value::Number(n) => n,
            Value::Integer(n) => n as f64,
            _ => return Err(err("radius requires a number")),
        };
        if !r.is_finite() || r < 0. {
            return Err(err("radius must be finite and non-negative"));
        }
        (
            CFrameValue::new(center, IDENTITY_ROT),
            [0.; 3],
            Some(r),
        )
    };
    let (f, max_parts, tolerance) =
        if let Some(value) = arg2.as_ref().filter(|v| !matches!(v, Value::Nil)) {
            if !misc_values::query_params_belongs_to(value, ctx) {
                return Err(err("OverlapParams belongs to another world"));
            }
            let c = misc_values::query_config(value).ok_or_else(|| err("OverlapParams expected"))?;
            if !c.overlap {
                return Err(err("OverlapParams expected"));
            }
            (query_filter(&c), c.max_parts as usize, c.tolerance)
        } else {
            (Filter::default(), 0, 0.)
        };

    let out_ids: Vec<String> = {
        let world = ctx.borrow();
        if world.nodes.len() > MAX_CANDIDATES {
            return Err(err("ray query geometry work limit exceeded"));
        }
        let groups = if f.brute_force {
            None
        } else {
            Some(group_table_in_world(&world, root)?)
        };
        let cf_filter = CompiledFilter::new(&f, groups.as_ref())?;
        if cf_filter.impossible {
            Vec::new()
        } else {
            let check_default_group = cf_filter.needs_default_group_check;
            let force_fallback_for_group = cf_filter.blocks_fast_cull();
            let mut membership = std::collections::HashMap::new();
            membership.insert(root.to_owned(), true);
            let mut root_work = 0usize;
            let mut matched: Vec<&str> = Vec::new();

            if let Some(r) = radius {
                let eff_r = r + tolerance;
                let eff_r_sq = eff_r * eff_r;
                let center = shape.position;
                let query_aabb = WorldAabb {
                    low: [center[0] - eff_r, center[1] - eff_r, center[2] - eff_r],
                    high: [center[0] + eff_r, center[1] + eff_r, center[2] + eff_r],
                };
                for id in world.nodes.ids() {
                    if id == root || !world.nodes.is_live(id) {
                        continue;
                    }
                    let Some(class_name) = world.nodes.class_name(id) else {
                        continue;
                    };
                    let part_class = part_class_info(class_name);
                    if part_class == PartClass::NotPart {
                        continue;
                    }
                    let cull = if force_fallback_for_group {
                        FastCull::Fallback
                    } else {
                        fast_cull_part(
                            &world,
                            id,
                            class_name,
                            part_class,
                            query_aabb,
                            ShapeMode::Ignore,
                            true,
                            true,
                            false,
                            check_default_group,
                        )
                    };
                    match cull {
                        FastCull::Culled => continue,
                        FastCull::Candidate(pose) => {
                            if !in_root_fast(&world, id, root, &mut membership, &mut root_work)? {
                                continue;
                            }
                            if !filtered_in_world(&world, id, class_name, &cf_filter)? {
                                continue;
                            }
                            if sphere_box_rot(
                                center,
                                eff_r_sq,
                                pose.pos,
                                &pose.rot,
                                pose.is_identity,
                                pose.half(),
                            ) {
                                matched.push(id);
                            }
                        }
                        FastCull::Fallback => {
                            if !in_root_fast(&world, id, root, &mut membership, &mut root_work)?
                                || !filtered_in_world(&world, id, class_name, &cf_filter)?
                            {
                                continue;
                            }
                            if part_class == PartClass::Terrain {
                                if terrain_voxels::terrain_overlaps_sphere(
                                    ctx,
                                    &world,
                                    id,
                                    center,
                                    eff_r,
                                    query_aabb,
                                )? {
                                    matched.push(id);
                                }
                                continue;
                            }
                            let s = point(&world::get_property_from_world(&world, id, "Size")?)?;
                            let part_cf =
                                read_frame(&world::get_property_from_world(&world, id, "CFrame")?)?;
                            if sphere_box(
                                center,
                                eff_r,
                                &part_cf,
                                [s[0] * 0.5, s[1] * 0.5, s[2] * 0.5],
                            ) {
                                matched.push(id);
                            }
                        }
                    }
                }
            } else {
                let ah = [
                    half[0] + tolerance,
                    half[1] + tolerance,
                    half[2] + tolerance,
                ];
                let shape_is_identity = shape.rotation == IDENTITY_ROT;
                let query_ext = obb_world_extents(&shape.rotation, ah, shape_is_identity);
                let query_aabb = WorldAabb {
                    low: [
                        shape.position[0] - query_ext[0],
                        shape.position[1] - query_ext[1],
                        shape.position[2] - query_ext[2],
                    ],
                    high: [
                        shape.position[0] + query_ext[0],
                        shape.position[1] + query_ext[1],
                        shape.position[2] + query_ext[2],
                    ],
                };
                let shape_axes = axes(&shape);
                for id in world.nodes.ids() {
                    if id == root || !world.nodes.is_live(id) {
                        continue;
                    }
                    let Some(class_name) = world.nodes.class_name(id) else {
                        continue;
                    };
                    let part_class = part_class_info(class_name);
                    if part_class == PartClass::NotPart {
                        continue;
                    }
                    let cull = if force_fallback_for_group {
                        FastCull::Fallback
                    } else {
                        fast_cull_part(
                            &world,
                            id,
                            class_name,
                            part_class,
                            query_aabb,
                            ShapeMode::Ignore,
                            true,
                            true,
                            false,
                            check_default_group,
                        )
                    };
                    match cull {
                        FastCull::Culled => continue,
                        FastCull::Candidate(pose) => {
                            if !in_root_fast(&world, id, root, &mut membership, &mut root_work)? {
                                continue;
                            }
                            if !filtered_in_world(&world, id, class_name, &cf_filter)? {
                                continue;
                            }
                            let bh = pose.half();
                            let overlaps = if shape_is_identity && pose.is_identity {
                                (pose.pos[0] - shape.position[0]).abs() <= ah[0] + bh[0]
                                    && (pose.pos[1] - shape.position[1]).abs() <= ah[1] + bh[1]
                                    && (pose.pos[2] - shape.position[2]).abs() <= ah[2] + bh[2]
                            } else {
                                boxes_overlap_with_axes(
                                    shape.position,
                                    shape_axes,
                                    ah,
                                    pose.pos,
                                    axes_rot(&pose.rot),
                                    bh,
                                )
                            };
                            if overlaps {
                                matched.push(id);
                            }
                        }
                        FastCull::Fallback => {
                            if !in_root_fast(&world, id, root, &mut membership, &mut root_work)?
                                || !filtered_in_world(&world, id, class_name, &cf_filter)?
                            {
                                continue;
                            }
                            if part_class == PartClass::Terrain {
                                if terrain_voxels::terrain_overlaps_box(
                                    ctx,
                                    &world,
                                    id,
                                    &shape,
                                    ah,
                                    shape_is_identity,
                                    shape_axes,
                                    query_aabb,
                                )? {
                                    matched.push(id);
                                }
                                continue;
                            }
                            let s = point(&world::get_property_from_world(&world, id, "Size")?)?;
                            let part_cf =
                                read_frame(&world::get_property_from_world(&world, id, "CFrame")?)?;
                            if boxes_overlap(
                                &shape,
                                ah,
                                &part_cf,
                                [s[0] * 0.5, s[1] * 0.5, s[2] * 0.5],
                            ) {
                                matched.push(id);
                            }
                        }
                    }
                }
            }

            if matched.len() > 1 {
                matched.sort_unstable();
            }
            if max_parts > 0 && matched.len() > max_parts {
                matched.truncate(max_parts);
            }
            matched.into_iter().map(str::to_owned).collect()
        }
    };

    let t = lua.create_table_with_capacity(out_ids.len(), 0)?;
    for (i, id) in out_ids.iter().enumerate() {
        t.raw_set(i + 1, world::instance(lua, ctx, id)?)?
    }
    Ok(single_return(Value::Table(t)))
}

fn region_query(
    lua: &Lua,
    ctx: &WorldRef,
    root: &str,
    method: &str,
    args: MultiValue,
) -> mlua::Result<MultiValue> {
    let args: Vec<Value> = args.into_iter().collect();
    let empty = method.starts_with("IsRegion3Empty");
    let white = method == "FindPartsInRegion3WithWhiteList";
    let list = white || method.ends_with("WithIgnoreList") || method.ends_with("WithWhiteList");
    let min_args = if list { 2 } else { 1 };
    let max_args = if empty { 2 } else { 3 };
    if args.len() < min_args || args.len() > max_args {
        return Err(err(
            "region query expects Region3, filter, and optional maxParts for result lists",
        ));
    }
    let minmax = args
        .first()
        .and_then(misc_values::region3_bounds)
        .ok_or_else(|| err("region query requires Region3"))?;
    let (mut low, mut high) = minmax;
    if !low.iter().chain(high.iter()).all(|v| v.is_finite()) || (0..3).any(|i| low[i] > high[i]) {
        return Err(err("region query requires finite ordered bounds"));
    }
    if empty {
        for i in 0..3 {
            low[i] = (low[i] / 4.).floor() * 4.;
            high[i] = (high[i] / 4.).ceil() * 4.;
        }
    }
    part_queries::validate_root(ctx, root, "region query")?;
    let mut f = Filter::default();
    if list {
        let t = match args.get(1) {
            Some(Value::Table(t)) => t,
            _ => return Err(err("legacy query filter requires an array of Instances")),
        };
        let mut ids = Vec::new();
        for i in 1..=4097 {
            let v: Value = t.raw_get(i)?;
            if matches!(v, Value::Nil) {
                break;
            }
            if i > 4096 {
                return Err(err("legacy query filter limit exceeded"));
            }
            if !world::instance_belongs_to(&v, ctx) {
                return Err(err("legacy query filter belongs to another world"));
            }
            let id = world::instance_id(&v)
                .ok_or_else(|| err("legacy query filter requires Instances"))?;
            ids.push(id)
        }
        if white {
            f.include = ids;
            f.include_active = true
        } else {
            f.exclude = ids
        }
    } else if let Some(v) = args.get(1).filter(|v| !matches!(v, Value::Nil)) {
        let id = world::instance_id(v)
            .ok_or_else(|| err("ignoreDescendantsInstance requires an Instance or nil"))?;
        if !ctx.borrow().nodes.contains_key(&id) {
            return Err(err("ignored Instance belongs to another world"));
        }
        f.exclude.push(id)
    }
    let mut limit = if empty { 1 } else { 20 };
    let mut no_results = false;
    if !empty {
        if let Some(v) = args.get(2) {
            let n = match v {
                Value::Number(n) => *n,
                Value::Integer(i) => *i as f64,
                _ => return Err(err("maxParts requires a number")),
            };
            if n == f64::INFINITY {
                limit = 0
            } else {
                if !n.is_finite() || n < 0. || n > i32::MAX as f64 || n.fract() != 0. {
                    return Err(err(
                        "maxParts requires a nonnegative integer or positive infinity",
                    ));
                }
                limit = n as usize;
                no_results = limit == 0
            }
        }
    }

    let query_aabb = WorldAabb { low, high };
    let hits: Vec<String> = {
        let world = ctx.borrow();
        if world.nodes.len() > MAX_CANDIDATES {
            return Err(err("ray query geometry work limit exceeded"));
        }
        let groups = if f.brute_force {
            None
        } else {
            Some(group_table_in_world(&world, root)?)
        };
        let cf_filter = CompiledFilter::new(&f, groups.as_ref())?;
        if no_results || cf_filter.impossible {
            Vec::new()
        } else {
            let check_default_group = cf_filter.needs_default_group_check;
            let force_fallback_for_group = cf_filter.blocks_fast_cull();
            let mut membership = std::collections::HashMap::new();
            membership.insert(root.to_owned(), true);
            let mut root_work = 0usize;
            let mut matched: Vec<&str> = Vec::new();

            for id in world.nodes.ids() {
                if id == root || !world.nodes.is_live(id) {
                    continue;
                }
                let Some(class_name) = world.nodes.class_name(id) else {
                    continue;
                };
                let part_class = part_class_info(class_name);
                if part_class == PartClass::NotPart {
                    continue;
                }
                let cull = if force_fallback_for_group {
                    FastCull::Fallback
                } else {
                    fast_cull_part(
                        &world,
                        id,
                        class_name,
                        part_class,
                        query_aabb,
                        ShapeMode::Ignore,
                        true,
                        true,
                        false,
                        check_default_group,
                    )
                };
                match cull {
                    FastCull::Culled => continue,
                    FastCull::Candidate(_) => {
                        // `fast_cull_part` already proved `pos +- ext` overlaps `[low, high]`.
                        if !in_root_fast(&world, id, root, &mut membership, &mut root_work)? {
                            continue;
                        }
                        if !filtered_in_world(&world, id, class_name, &cf_filter)? {
                            continue;
                        }
                        matched.push(id);
                        if empty {
                            break;
                        }
                    }
                    FastCull::Fallback => {
                        if !in_root_fast(&world, id, root, &mut membership, &mut root_work)?
                            || !filtered_in_world(&world, id, class_name, &cf_filter)?
                        {
                            continue;
                        }
                        if part_class == PartClass::Terrain {
                            if terrain_voxels::terrain_overlaps_aabb(ctx, &world, id, query_aabb)? {
                                matched.push(id);
                                if empty {
                                    break;
                                }
                            }
                            continue;
                        }
                        let s = point(&world::get_property_from_world(&world, id, "Size")?)?;
                        let cf = read_frame(&world::get_property_from_world(&world, id, "CFrame")?)?;
                        let ext = obb_world_extents(
                            &cf.rotation,
                            [s[0] * 0.5, s[1] * 0.5, s[2] * 0.5],
                            false,
                        );
                        if query_aabb.overlaps_center_extents(cf.position, ext) {
                            matched.push(id);
                            if empty {
                                break;
                            }
                        }
                    }
                }
            }
            if !empty && matched.len() > 1 {
                matched.sort_unstable();
            }
            if !empty && limit > 0 && matched.len() > limit {
                matched.truncate(limit);
            }
            matched.into_iter().map(str::to_owned).collect()
        }
    };

    if empty {
        return Ok(single_return(Value::Boolean(hits.is_empty())));
    }
    let t = lua.create_table_with_capacity(hits.len(), 0)?;
    for (i, id) in hits.iter().enumerate() {
        t.raw_set(i + 1, world::instance(lua, ctx, id)?)?
    }
    Ok(single_return(Value::Table(t)))
}
fn reg_find(lua: &Lua, ctx: &WorldRef, id: &str, args: MultiValue) -> mlua::Result<MultiValue> {
    region_query(lua, ctx, id, "FindPartsInRegion3", args)
}
fn reg_find_lower(
    lua: &Lua,
    ctx: &WorldRef,
    id: &str,
    args: MultiValue,
) -> mlua::Result<MultiValue> {
    region_query(lua, ctx, id, "findPartsInRegion3", args)
}
fn reg_ignore(lua: &Lua, ctx: &WorldRef, id: &str, args: MultiValue) -> mlua::Result<MultiValue> {
    region_query(lua, ctx, id, "FindPartsInRegion3WithIgnoreList", args)
}
fn reg_white(lua: &Lua, ctx: &WorldRef, id: &str, args: MultiValue) -> mlua::Result<MultiValue> {
    region_query(lua, ctx, id, "FindPartsInRegion3WithWhiteList", args)
}
fn reg_empty(lua: &Lua, ctx: &WorldRef, id: &str, args: MultiValue) -> mlua::Result<MultiValue> {
    region_query(lua, ctx, id, "IsRegion3Empty", args)
}
fn reg_empty_ignore(
    lua: &Lua,
    ctx: &WorldRef,
    id: &str,
    args: MultiValue,
) -> mlua::Result<MultiValue> {
    region_query(lua, ctx, id, "IsRegion3EmptyWithIgnoreList", args)
}
fn closest_point(
    _lua: &Lua,
    ctx: &WorldRef,
    id: &str,
    args: MultiValue,
) -> mlua::Result<MultiValue> {
    let args: Vec<Value> = args.into_iter().collect();
    if args.len() != 1 {
        return Err(err("GetClosestPointOnSurface expects one Vector3"));
    }
    let p = read_vec(&args[0])?;
    let class = ctx
        .borrow()
        .nodes
        .get(id)
        .map(|n| n.class_name.clone())
        .unwrap_or_default();
    if !world::is_a(ctx, id, "BasePart") {
        return Err(err("GetClosestPointOnSurface requires a BasePart"));
    }
    let size = point(&world::get_property(ctx, id, "Size")?)?;
    let shape = if class == "WedgePart" {
        3
    } else if class == "CornerWedgePart" {
        4
    } else if class == "VehicleSeat" {
        1
    } else if class == "Part" {
        let v = world::get_property(ctx, id, "Shape")?;
        v.get("$enum")
            .and_then(|e| e.get("value"))
            .and_then(Json::as_i64)
            .unwrap_or(-1)
    } else {
        1
    };
    let frame = read_frame(&world::get_property(ctx, id, "CFrame")?)?;
    let d = [
        p[0] - frame.position[0],
        p[1] - frame.position[1],
        p[2] - frame.position[2],
    ];
    let local = mul_t(frame.rotation, d);
    let half = [size[0] * 0.5, size[1] * 0.5, size[2] * 0.5];
    let closest = closest_primitive(local, half, shape)?;
    let outside = closest != local;
    let result = if !outside {
        p
    } else {
        [
            frame.rotation[0] * closest[0]
                + frame.rotation[1] * closest[1]
                + frame.rotation[2] * closest[2]
                + frame.position[0],
            frame.rotation[3] * closest[0]
                + frame.rotation[4] * closest[1]
                + frame.rotation[5] * closest[2]
                + frame.position[1],
            frame.rotation[6] * closest[0]
                + frame.rotation[7] * closest[1]
                + frame.rotation[8] * closest[2]
                + frame.position[2],
        ]
    };
    Ok(MultiValue::from_vec(vec![Value::Vector(Vector::new(
        result[0] as f32,
        result[1] as f32,
        result[2] as f32,
    ))]))
}

fn get_mass(_lua: &Lua, ctx: &WorldRef, id: &str, _args: MultiValue) -> mlua::Result<MultiValue> {
    Ok(MultiValue::from_vec(vec![Value::Number(part_mass_properties::read(ctx, id)?)]))
}
fn mass_center_report_current(ctx: &WorldRef, id: &str) -> bool {
    let received = {
        let w = ctx.borrow();
        w.nodes.get(id).is_some_and(|n| n.server_owned
            && !["Size", "Shape"].iter().any(|key| n.local_overrides.contains_key(*key)))
    };
    let revision = world::get_property_revision(ctx, id, "CenterOfMass").unwrap_or(0);
    received && ["Size", "Shape"].iter()
        .all(|key| world::get_property_revision(ctx, id, key).unwrap_or(0) <= revision)
}

fn mass_assembly_members(ctx: &WorldRef, id: &str) -> mlua::Result<Vec<String>> {
    super::joint_graph::Graph::build(ctx, super::joint_graph::Scope::Rigid)?.connected(id, true)
}

pub(crate) fn mass_assembly_root(ctx: &WorldRef, members: &[String], id: &str) -> mlua::Result<String> {
    let mut candidates = members.to_vec();
    candidates.push(id.to_owned());
    if candidates.len() < 2 {
        return Ok(id.to_owned());
    }
    let mut best: Option<(bool, bool, i64, f64)> = None;
    let mut selected = std::collections::HashSet::new();
    for candidate in &candidates {
        let anchored = world::get_property(ctx, candidate, "Anchored")?
            .as_bool()
            .ok_or_else(|| err("assembly root Anchored is unavailable"))?;
        let massless = world::get_property(ctx, candidate, "Massless")?
            .as_bool()
            .ok_or_else(|| err("assembly root Massless is unavailable"))?;
        let raw_priority = world::get_property(ctx, candidate, "RootPriority")?
            .as_f64()
            .ok_or_else(|| err("assembly RootPriority is unavailable"))?;
        if !raw_priority.is_finite()
            || raw_priority.fract() != 0.
            || !(-127.0..=127.0).contains(&raw_priority)
        {
            return Err(err("invalid assembly RootPriority"));
        }
        let priority = raw_priority as i64;
        let size = point(&world::get_property(ctx, candidate, "Size")?)?;
        if size.iter().any(|value| *value <= 0.) {
            return Err(err("assembly root Size must be positive"));
        }
        let mut area = (size[0] * size[1])
            .max(size[1] * size[2])
            .max(size[0] * size[2]);
        let (name, class) = {
            let world = ctx.borrow();
            let node = world
                .nodes
                .get(candidate)
                .ok_or_else(|| err("assembly root part is unavailable"))?;
            (node.name.clone(), node.class_name.clone())
        };
        let multiplier = if class == "VehicleSeat" || world::is_a(ctx, candidate, "Seat") {
            20.
        } else if name == "HumanoidRootPart" {
            10.
        } else if name == "Torso" {
            5.
        } else {
            1.
        };
        area = (area * 50.).floor() * multiplier;
        if !area.is_finite() {
            return Err(err("assembly root sort size exceeds finite range"));
        }
        let score = (anchored, !massless, priority, area);
        match best {
            None => {
                best = Some(score);
                selected.insert(candidate.clone());
            }
            Some(old) if score > old => {
                best = Some(score);
                selected.clear();
                selected.insert(candidate.clone());
            }
            Some(old) if score == old => {
                selected.insert(candidate.clone());
            }
            _ => {}
        }
    }
    world::ordered_ids(ctx)
        .into_iter()
        .find(|candidate| selected.contains(candidate))
        .ok_or_else(|| err("assembly root is unavailable"))
}

fn mass_local_center(ctx: &WorldRef, id: &str) -> mlua::Result<[f64; 3]> {
    if mass_center_report_current(ctx, id) {
        if let Ok(value) = world::get_property(ctx, id, "CenterOfMass") {
            if !value.is_null() { return part_velocity::motion_vector(&value, "CenterOfMass"); }
        }
    }
    let size = part_mass_properties::size(ctx, id)?;
    let shape = part_mass_properties::shape(ctx, id)?;
    match shape {
        3 => Ok([0., -size[1] / 6., size[2] / 6.]),
        4 => Ok([size[0] / 8., -size[1] / 4., -size[2] / 8.]),
        0..=2 => Ok([0.; 3]),
        _ => Err(err("unknown primitive shape")),
    }
}

fn mass_world_center(ctx: &WorldRef, id: &str) -> mlua::Result<[f64; 3]> {
    let local = mass_local_center(ctx, id)?;
    let frame = read_frame(&world::get_property(ctx, id, "CFrame")?)?;
    Ok([
        frame.position[0]
            + frame.rotation[0] * local[0]
            + frame.rotation[1] * local[1]
            + frame.rotation[2] * local[2],
        frame.position[1]
            + frame.rotation[3] * local[0]
            + frame.rotation[4] * local[1]
            + frame.rotation[5] * local[2],
        frame.position[2]
            + frame.rotation[6] * local[0]
            + frame.rotation[7] * local[1]
            + frame.rotation[8] * local[2],
    ])
}

fn mass_assembly_authored(ctx: &WorldRef, id: &str, members: &[String], center: bool) -> bool {
    let component = members
        .iter()
        .cloned()
        .chain(std::iter::once(id.to_owned()))
        .collect::<std::collections::HashSet<_>>();
    let world = ctx.borrow();
    if component.iter().any(|part| {
        world.nodes.get(part).is_some_and(|node| {
            !node.server_owned
                || [
                    "Size",
                    "Shape",
                    "Material",
                    "MaterialVariant",
                    "CustomPhysicalProperties",
                    "Massless",
                    "Anchored",
                    "RootPriority",
                    "Name",
                ]
                .iter()
                .any(|key| node.local_overrides.contains_key(*key))
                || (center && node.local_overrides.contains_key("CFrame"))
        })
    }) {
        return true;
    }
    let has_parent_change = |start: &str, world: &std::cell::Ref<world::World>| {
        let mut current = Some(start.to_owned());
        let mut seen = std::collections::HashSet::new();
        while let Some(node_id) = current {
            if !seen.insert(node_id.clone()) {
                return true;
            }
            let Some(node) = world.nodes.get(&node_id) else {
                return false;
            };
            if node.local_overrides.contains_key("Parent") {
                return true;
            }
            current = node.parent.clone();
        }
        false
    };
    if component.iter().any(|part| has_parent_change(part, &world)) {
        return true;
    }
    for node in world.nodes.matching_class(|class| matches!(class, "Weld" | "Snap" | "ManualWeld" | "Motor" | "Motor6D" | "WeldConstraint")) {
        if !matches!(
            node.class_name.as_str(),
            "Weld" | "Snap" | "ManualWeld" | "Motor" | "Motor6D" | "WeldConstraint"
        ) {
            continue;
        }
        if node.destroyed && world.assembly_history.received_removed(&node.id) { continue; }
        let touched = !node.server_owned
            || node.destroyed
            || ["Part0", "Part1", "Enabled", "Parent"]
                .iter()
                .any(|key| node.local_overrides.contains_key(*key))
            || has_parent_change(&node.id, &world);
        if !touched {
            continue;
        }
        let ref_hits = |value: Option<&Json>| {
            value
                .and_then(|value| value.get("$ref"))
                .and_then(Json::as_str)
                .is_some_and(|target| component.contains(target))
        };
        for key in ["Part0", "Part1"] {
            // Check both current local endpoints and the received endpoints.
            // Retargeting a joint also invalidates the assembly it detached from.
            let received = node.projected.as_ref()
                .and_then(|p| p.property(key).ok().flatten())
                .or_else(|| node.properties.get(key).cloned());
            if ref_hits(node.local_overrides.get(key)) || ref_hits(received.as_ref()) {
                return true;
            }
        }
    }
    false
}

fn mass_assembly_report_current(ctx: &WorldRef, id: &str, members: &[String], key: &str) -> mlua::Result<bool> {
    let revision = world::get_property_revision(ctx, id, key).unwrap_or(0);
    if !ctx.borrow().assembly_history.current(id, revision) { return Ok(false); }
    for part in members.iter().map(String::as_str).chain(std::iter::once(id)) {
        if !part_mass_properties::assembly_inputs_current(ctx, part, revision)? {
            return Ok(false);
        }
        if ["Anchored", "Massless", "RootPriority", "Name"].iter()
            .any(|field| world::get_property_revision(ctx, part, field).unwrap_or(0) > revision) {
            return Ok(false);
        }
        if key == "AssemblyCenterOfMass" && ["CenterOfMass", "CFrame", "Position", "Orientation", "Rotation", "ReplicationPV"].iter()
            .any(|field| world::get_property_revision(ctx, part, field).unwrap_or(0) > revision) {
            return Ok(false);
        }
    }
    Ok(true)
}
fn validate_assembly_report(value: Json, center: bool) -> mlua::Result<Json> {
    if center {
        part_velocity::motion_vector(&value, "AssemblyCenterOfMass")?;
    } else if value != json!({"$number":"inf"}) && !value.as_f64()
        .is_some_and(|n| n.is_finite() && n >= 0. && n <= f32::MAX as f64) {
        return Err(err("received AssemblyMass must be finite and nonnegative or positive infinity"));
    }
    Ok(value)
}

fn mass_assembly_value(ctx: &WorldRef, id: &str, key: &str) -> mlua::Result<Json> {
    let is_center = key == "AssemblyCenterOfMass";
    let members = mass_assembly_members(ctx, id)?;
    if let Ok(value) = world::get_property(ctx, id, key) {
        if !value.is_null() && !mass_assembly_authored(ctx, id, &members, is_center)
            && mass_assembly_report_current(ctx, id, &members, key)? {
            return validate_assembly_report(value, is_center);
        }
    }
    let mut component = members.clone();
    component.push(id.to_owned());
    let root = mass_assembly_root(ctx, &members, id)?;
    for part in &component {
        if world::get_property(ctx, part, "Anchored")?
            .as_bool()
            .ok_or_else(|| err("assembly Anchored state is unavailable"))?
        {
            if is_center {
                return Ok(json!({"$vector3":mass_world_center(ctx, part)?}));
            }
            return Ok(json!({"$number":"inf"}));
        }
    }
    let mut total = 0.;
    let mut weighted = [0.; 3];
    for part in &component {
        if part != &root
            && world::get_property(ctx, part, "Massless")?
                .as_bool()
                .ok_or_else(|| err("assembly Massless state is unavailable"))?
        {
            continue;
        }
        let mass = part_mass_properties::read(ctx, part)?;
        total += mass;
        if is_center {
            let center = mass_world_center(ctx, part)?;
            for axis in 0..3 {
                weighted[axis] += mass * center[axis];
            }
        }
    }
    if !total.is_finite() || total <= 0. || total > f32::MAX as f64 {
        return Err(err("assembly mass exceeds finite range"));
    }
    if !is_center {
        return Ok(json!(total));
    }
    for value in &mut weighted {
        *value /= total;
        if !value.is_finite() || value.abs() > f32::MAX as f64 {
            return Err(err("assembly center exceeds finite range"));
        }
    }
    Ok(json!({"$vector3":weighted}))
}
fn mass_getter(lua: &Lua, ctx: &WorldRef, id: &str, key: &str) -> mlua::Result<Option<Value>> {
    if !world::is_a(ctx, id, "BasePart") {
        return Ok(None);
    }
    if key == "AssemblyMass" || key == "AssemblyCenterOfMass" {
        return Ok(Some(values::from_json(
            lua,
            &mass_assembly_value(ctx, id, key)?,
        )?));
    }
    if key == "CenterOfMass" {
        let local = mass_local_center(ctx, id)?;
        return Ok(Some(Value::Vector(Vector::new(local[0] as f32, local[1] as f32, local[2] as f32))));
    }
    if key == "CurrentPhysicalProperties" {
        return Ok(Some(values::from_json(lua,&part_mass_properties::effective(ctx,id)?)?));
    }
    if key == "Mass" {
        return Ok(Some(Value::Number(part_mass_properties::read(ctx, id)?)));
    }
    Ok(None)
}

#[derive(Clone)]
struct GroupRow {
    id: u8,
    mask: u32,
    name: String,
}
#[derive(Clone)]
struct GroupTable {
    rows: Vec<GroupRow>,
    complete: bool,
}
fn next_collision_byte(bytes: &[u8], p: &mut usize) -> mlua::Result<u8> {
    let v = *bytes
        .get(*p)
        .ok_or_else(|| err("truncated CollisionGroupData"))?;
    *p += 1;
    Ok(v)
}
fn group_table(ctx: &WorldRef, root: &str) -> mlua::Result<GroupTable> {
    group_table_in_world(&ctx.borrow(), root)
}

fn group_table_in_world(world: &world::World, root: &str) -> mlua::Result<GroupTable> {
    let mut candidate = Some(root.to_owned());
    let mut resolved = None;
    while let Some(id) = candidate {
        if world.nodes.class_name(&id).is_some_and(|c| {
            c == "Workspace"
                || c == "WorldModel"
                || world::class_chain(c)
                    .iter()
                    .any(|base| base == "Workspace" || base == "WorldModel")
        }) {
            resolved = Some(id);
            break;
        }
        candidate = world.nodes.parent(&id).flatten();
    }
    let workspace_id = world.services.get("Workspace").cloned();
    let root = resolved.unwrap_or_else(|| workspace_id.clone().unwrap_or_else(|| root.to_owned()));
    let read_group_prop = |target: &str| {
        if let Ok(v) = world::get_property_from_world(world, target, "CollisionGroupData") {
            Some((v, false))
        } else if let Ok(v) = world::get_property_from_world(world, target, "CollisionGroups") {
            Some((v, true))
        } else {
            None
        }
    };
    let (raw, legacy) = if let Some(found) = read_group_prop(&root)
        .or_else(|| workspace_id.as_deref().and_then(read_group_prop))
    {
        found
    } else {
        return Ok(GroupTable {
            rows: vec![GroupRow {
                id: 0,
                mask: u32::MAX,
                name: "Default".into(),
            }],
            complete: false,
        });
    };
    let bytes = if legacy {
        Vec::new()
    } else if let Some(data) = raw.as_str() {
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
    let mut rows = Vec::new();
    if legacy {
        let s = raw.as_str().unwrap();
        if s.is_empty() {
            rows.push(GroupRow {
                id: 0,
                mask: u32::MAX,
                name: "Default".into(),
            })
        } else {
            for row in s.split('\\') {
                let mut x = row.split('^');
                let name = x.next().unwrap_or("");
                let id = x
                    .next()
                    .ok_or_else(|| err("malformed legacy CollisionGroups"))?
                    .parse::<u8>()
                    .map_err(|_| err("invalid collision group id"))?;
                let mask = x
                    .next()
                    .ok_or_else(|| err("malformed legacy CollisionGroups"))?
                    .parse::<i64>()
                    .map_err(|_| err("invalid collision mask"))?;
                if x.next().is_some()
                    || id >= 32
                    || mask < i32::MIN as i64
                    || mask > u32::MAX as i64
                {
                    return Err(err("invalid legacy CollisionGroups"));
                }
                rows.push(GroupRow {
                    id,
                    mask: mask as u32,
                    name: name.into(),
                })
            }
        }
    } else if bytes.is_empty() {
        rows.push(GroupRow {
            id: 0,
            mask: u32::MAX,
            name: "Default".into(),
        })
    } else {
        let mut p = 0;
        if next_collision_byte(&bytes, &mut p)? != 1 {
            return Err(err("unsupported CollisionGroupData version"));
        }
        let n = next_collision_byte(&bytes, &mut p)? as usize;
        if n == 0 || n > 32 {
            return Err(err("invalid collision group count"));
        }
        for _ in 0..n {
            let id = next_collision_byte(&bytes, &mut p)?;
            if next_collision_byte(&bytes, &mut p)? != 4 {
                return Err(err("unsupported collision mask width"));
            }
            let mut mask = 0u32;
            for shift in (0..32).step_by(8) {
                mask |= (next_collision_byte(&bytes, &mut p)? as u32) << shift
            }
            let len = next_collision_byte(&bytes, &mut p)? as usize;
            let end = p + len;
            if end > bytes.len() {
                return Err(err("truncated collision group name"));
            }
            let name = std::str::from_utf8(&bytes[p..end])
                .map_err(|_| err("collision group name must be UTF-8"))?
                .to_owned();
            p = end;
            rows.push(GroupRow { id, mask, name })
        }
        if p != bytes.len() {
            return Err(err("trailing CollisionGroupData bytes"));
        }
    }
    let mut ids = 0u32;
    let mut names = std::collections::HashSet::new();
    for r in &rows {
        if r.id >= 32
            || ids & (1 << r.id) != 0
            || !names.insert(r.name.clone())
            || (r.id == 0) != (r.name == "Default")
        {
            return Err(err("duplicate or out-of-range collision group ID/name"));
        }
        ids |= 1 << r.id
    }
    if ids & 1 == 0 {
        return Err(err("collision group data lacks Default"));
    }
    rows.sort_by_key(|r| r.id);
    Ok(GroupTable {
        rows,
        complete: true,
    })
}
fn can_collide_with(
    _lua: &Lua,
    ctx: &WorldRef,
    id: &str,
    args: MultiValue,
) -> mlua::Result<MultiValue> {
    let v = args
        .into_iter()
        .next()
        .ok_or_else(|| err("CanCollideWith requires another BasePart"))?;
    if !world::instance_belongs_to(&v, ctx) {
        return Err(err("CanCollideWith requires two live BaseParts"));
    }
    let other = world::instance_id(&v).unwrap();
    if !world::is_a(ctx, id, "BasePart") || !world::is_a(ctx, &other, "BasePart") {
        return Err(err("CanCollideWith requires two live BaseParts"));
    }
    let a = world::get_property(ctx, id, "CanCollide")?
        .as_bool()
        .ok_or_else(|| err("part CanCollide is unavailable"))?;
    let b = world::get_property(ctx, &other, "CanCollide")?
        .as_bool()
        .ok_or_else(|| err("part CanCollide is unavailable"))?;
    if !a || !b {
        return Ok(MultiValue::from_vec(vec![Value::Boolean(false)]));
    }
    let group = |id: &str| {
        world::get_property(ctx, id, "CollisionGroup")
            .ok()
            .and_then(|v| v.as_str().map(ToOwned::to_owned))
            .unwrap_or_else(|| "Default".into())
    };
    let g1 = group(id);
    let g2 = group(&other);
    let t = group_table(ctx, id)?;
    if !t.complete && (g1 != "Default" || g2 != "Default") {
        return Err(err("collision group matrix is unavailable"));
    }
    let d = t.rows.iter().find(|r| r.id == 0).unwrap();
    let a = t.rows.iter().find(|r| r.name == g1).unwrap_or(d);
    let b = t.rows.iter().find(|r| r.name == g2).unwrap_or(d);
    Ok(MultiValue::from_vec(vec![Value::Boolean(
        a.mask & (1u32 << b.id) != 0 && b.mask & (1u32 << a.id) != 0,
    )]))
}
fn collision_group_id_getter(
    _lua: &Lua,
    ctx: &WorldRef,
    id: &str,
    key: &str,
) -> mlua::Result<Option<Value>> {
    if key != "CollisionGroupId" || !world::is_a(ctx, id, "BasePart") {
        return Ok(None);
    }
    let name = world::get_property(ctx, id, "CollisionGroup")
        .ok()
        .and_then(|v| v.as_str().map(ToOwned::to_owned))
        .unwrap_or_else(|| "Default".into());
    if name == "Default" {
        return Ok(Some(Value::Integer(0)));
    }
    let t = group_table(ctx, id)?;
    if !t.complete {
        return Err(err("collision group definitions are unavailable"));
    }
    Ok(Some(Value::Integer(
        t.rows
            .iter()
            .find(|r| r.name == name)
            .map(|r| r.id as i64)
            .unwrap_or(-1),
    )))
}
fn no_collision_constraints(
    lua: &Lua,
    ctx: &WorldRef,
    id: &str,
    _args: MultiValue,
) -> mlua::Result<MultiValue> {
    if !world::is_a(ctx, id, "BasePart") {
        return Err(err("GetNoCollisionConstraints requires a BasePart"));
    }
    let found: Vec<String> = {
        let world = ctx.borrow();
        let mut root = Some(id.to_owned());
        let mut worldroot = None;
        while let Some(cur) = root {
            if world.nodes.class_name(&cur).is_some_and(|c| {
                c == "Workspace"
                    || c == "WorldModel"
                    || world::class_chain(c)
                        .iter()
                        .any(|base| base == "Workspace" || base == "WorldModel")
            }) {
                worldroot = Some(cur);
                break;
            }
            root = world.nodes.parent(&cur).flatten();
        }
        let mut found = Vec::new();
        if let Some(worldroot) = worldroot {
            if world.nodes.len() > MAX_CANDIDATES {
                return Err(err("ray query geometry work limit exceeded"));
            }
            let mut membership = std::collections::HashMap::new();
            membership.insert(worldroot.clone(), true);
            let mut root_work = 0usize;
            for cid in world.nodes.matching_class_ids(|c| {
                c == "NoCollisionConstraint"
                    || world::class_chain(c)
                        .iter()
                        .any(|b| b == "NoCollisionConstraint")
            }) {
                if cid == worldroot
                    || !in_root_fast(&world, cid, &worldroot, &mut membership, &mut root_work)?
                {
                    continue;
                }
                let enabled = world::get_property_from_world(&world, cid, "Enabled").ok();
                let a = world::get_property_from_world(&world, cid, "Part0")
                    .ok()
                    .and_then(|v| v.get("$ref").and_then(Json::as_str).map(ToOwned::to_owned));
                let b = world::get_property_from_world(&world, cid, "Part1")
                    .ok()
                    .and_then(|v| v.get("$ref").and_then(Json::as_str).map(ToOwned::to_owned));
                if a.as_deref() != Some(id) && b.as_deref() != Some(id) {
                    continue;
                }
                if a.is_none() || b.is_none() {
                    return Err(err("NoCollisionConstraint endpoint is unavailable"));
                }
                let enabled = enabled
                    .and_then(|v| v.as_bool())
                    .ok_or_else(|| err("NoCollisionConstraint.Enabled is unavailable"))?;
                if enabled {
                    found.push(cid.to_owned());
                }
            }
            if found.len() > 1 {
                found.sort_unstable();
            }
        }
        found
    };
    let t = lua.create_table_with_capacity(found.len(), 0)?;
    for (i, id) in found.iter().enumerate() {
        t.raw_set(i + 1, world::instance(lua, ctx, id)?)?
    }
    Ok(single_return(Value::Table(t)))
}

fn collision_api(
    lua: &Lua,
    ctx: &WorldRef,
    receiver: &str,
    method: &str,
    args: MultiValue,
) -> mlua::Result<MultiValue> {
    let vals: Vec<Value> = args.into_iter().collect();
    let is_service = ctx
        .borrow()
        .nodes
        .get(receiver)
        .is_some_and(|n| n.class_name == "PhysicsService");
    let root = if is_service {
        ctx.borrow()
            .services
            .get("Workspace")
            .cloned()
            .ok_or_else(|| err("Workspace collision state is unavailable"))?
    } else {
        receiver.to_owned()
    };
    if !is_service && !world::is_a(ctx, &root, "WorldRoot") {
        return Err(err(
            "collision group method requires a live WorldRoot or PhysicsService",
        ));
    }
    if matches!(
        method,
        "RegisterCollisionGroup"
            | "CreateCollisionGroup"
            | "UnregisterCollisionGroup"
            | "RemoveCollisionGroup"
            | "RenameCollisionGroup"
            | "CollisionGroupSetCollidable"
    ) {
        return Err(err(
            "collision group definitions can only be changed by the server",
        ));
    }
    if method == "GetMaxCollisionGroups" {
        return Ok(MultiValue::from_vec(vec![Value::Integer(32)]));
    }
    let t = group_table(ctx, &root)?;
    let name = |i: usize| -> mlua::Result<String> {
        match vals.get(i) {
            Some(Value::String(s)) => s
                .to_str()
                .map(|s| s.to_string())
                .map_err(|_| err("invalid collision group name")),
            _ => Err(err("collision group name requires a string")),
        }
    };
    let out = match method {
        "GetRegisteredCollisionGroups" | "GetCollisionGroups" => {
            if !t.complete {
                return Err(err("collision group definitions are unavailable"));
            }
            let arr = lua.create_table_with_capacity(t.rows.len(), 0)?;
            for (i, r) in t.rows.iter().enumerate() {
                let row = lua.create_table()?;
                row.set("name", r.name.clone())?;
                row.set(
                    "mask",
                    if r.mask & 0x80000000 != 0 {
                        r.mask as i64 - 0x1_0000_0000i64
                    } else {
                        r.mask as i64
                    },
                )?;
                if method == "GetCollisionGroups" {
                    row.set("id", r.id)?
                }
                arr.raw_set(i + 1, row)?
            }
            Value::Table(arr)
        }
        "CollisionGroupsAreCollidable" => {
            let a = name(0)?;
            let b = name(1)?;
            if !t.complete && (a != "Default" || b != "Default") {
                return Err(err("collision group matrix is unavailable"));
            }
            let d = t.rows.iter().find(|r| r.id == 0).unwrap();
            let a = t.rows.iter().find(|r| r.name == a).unwrap_or(d);
            let b = t.rows.iter().find(|r| r.name == b).unwrap_or(d);
            Value::Boolean(a.mask & (1u32 << b.id) != 0 && b.mask & (1u32 << a.id) != 0)
        }
        "IsCollisionGroupRegistered" | "GetCollisionGroupId" => {
            let n = name(0)?;
            if n != "Default" && !t.complete {
                return Err(err("collision group definitions are unavailable"));
            }
            let r = t.rows.iter().find(|r| r.name == n);
            if method == "IsCollisionGroupRegistered" {
                Value::Boolean(r.is_some())
            } else {
                Value::Integer(
                    r.ok_or_else(|| err("collision group is not registered"))?
                        .id as i64,
                )
            }
        }
        "GetCollisionGroupName" => {
            let n = match vals.first() {
                Some(Value::Integer(i)) if (0..32).contains(i) => *i as u8,
                _ => return Err(err("collision group ID must be from 0 to 31")),
            };
            if n != 0 && !t.complete {
                return Err(err("collision group definitions are unavailable"));
            }
            Value::String(
                lua.create_string(
                    t.rows
                        .iter()
                        .find(|r| r.id == n)
                        .map(|r| r.name.as_str())
                        .unwrap_or(""),
                )?,
            )
        }
        "CollisionGroupContainsPart" | "SetPartCollisionGroup" => {
            let setter = method == "SetPartCollisionGroup";
            let (part, n) = if setter {
                (vals.first().ok_or_else(|| err("part expected"))?, name(1)?)
            } else {
                (vals.get(1).ok_or_else(|| err("part expected"))?, name(0)?)
            };
            if !world::instance_belongs_to(part, ctx) {
                return Err(err("collision membership requires a live BasePart"));
            }
            let id = world::instance_id(part).unwrap();
            if !world::is_a(ctx, &id, "BasePart") {
                return Err(err("collision membership requires a live BasePart"));
            }
            if n != "Default" && !t.complete {
                return Err(err("collision group definitions are unavailable"));
            }
            if !t.rows.iter().any(|r| r.name == n) {
                return Err(err("collision group is not registered"));
            }
            if setter {
                world::set_property(lua, ctx, &id, "CollisionGroup", Json::String(n.into()))?;
                Value::Nil
            } else {
                let actual = world::get_property(ctx, &id, "CollisionGroup")
                    .ok()
                    .and_then(|v| v.as_str().map(ToOwned::to_owned))
                    .unwrap_or_else(|| "Default".into());
                Value::Boolean(actual == n)
            }
        }
        _ => return Err(err(format!("unknown collision group method {method}"))),
    };
    Ok(MultiValue::from_vec(if matches!(out, Value::Nil) {
        vec![]
    } else {
        vec![out]
    }))
}

macro_rules! group_methods {($(($fn:ident,$method:literal)),* $(,)?)=>{$(fn $fn(lua:&Lua,ctx:&WorldRef,id:&str,args:MultiValue)->mlua::Result<MultiValue>{collision_api(lua,ctx,id,$method,args)})*}}
group_methods!(
    (g_max, "GetMaxCollisionGroups"),
    (g_registered, "GetRegisteredCollisionGroups"),
    (g_collidable, "CollisionGroupsAreCollidable"),
    (g_is_registered, "IsCollisionGroupRegistered"),
    (g_get_id, "GetCollisionGroupId"),
    (g_get_name, "GetCollisionGroupName"),
    (g_get_groups, "GetCollisionGroups"),
    (g_contains, "CollisionGroupContainsPart"),
    (g_set_part, "SetPartCollisionGroup"),
    (g_register, "RegisterCollisionGroup"),
    (g_create, "CreateCollisionGroup"),
    (g_unregister, "UnregisterCollisionGroup"),
    (g_remove, "RemoveCollisionGroup"),
    (g_rename, "RenameCollisionGroup"),
    (g_set_collidable, "CollisionGroupSetCollidable")
);

pub(crate) mod terrain_voxels {
    use super::*;
    use std::collections::HashMap;

    const CELL_SIZE: f64 = 4.0;
    const HALF_CELL: f64 = 2.0;
    const MAX_TERRAIN_CELLS: usize = 65_536;
    const MAX_READ_WRITE_CELLS: usize = 32_768;
    const MAX_EDIT_SCAN_CELLS: i64 = 262_144;
    pub(crate) const MATERIAL_AIR: i32 = 1792;
    pub(crate) const MATERIAL_WATER: i32 = 2048;

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub(crate) struct Voxel {
        pub material: i32,
        pub occupancy: u8,
    }

    #[derive(Default)]
    pub(crate) struct TerrainGrid {
        cells: HashMap<[i32; 3], Voxel>,
        bounds_min: [i32; 3],
        bounds_max: [i32; 3],
        bounds_dirty: bool,
    }

    impl TerrainGrid {
        #[inline]
        fn is_empty(&self) -> bool {
            self.cells.is_empty()
        }

        #[inline]
        fn len(&self) -> usize {
            self.cells.len()
        }

        fn clear(&mut self) {
            self.cells.clear();
            self.cells.shrink_to(0);
            self.bounds_min = [0; 3];
            self.bounds_max = [0; 3];
            self.bounds_dirty = false;
        }

        fn set_voxel(&mut self, cell: [i32; 3], material: i32, occupancy: u8) -> mlua::Result<()> {
            if material == MATERIAL_AIR || occupancy == 0 {
                if self.cells.remove(&cell).is_some() {
                    if self.cells.is_empty() {
                        self.bounds_min = [0; 3];
                        self.bounds_max = [0; 3];
                        self.bounds_dirty = false;
                    } else if (0..3)
                        .any(|i| cell[i] == self.bounds_min[i] || cell[i] == self.bounds_max[i])
                    {
                        self.bounds_dirty = true;
                    }
                }
                return Ok(());
            }
            let was_empty = self.cells.is_empty();
            if let Some(existing) = self.cells.get_mut(&cell) {
                existing.material = material;
                existing.occupancy = occupancy;
                return Ok(());
            }
            if self.cells.len() >= MAX_TERRAIN_CELLS {
                return Err(err("Terrain sparse voxel cell limit (65536) exceeded"));
            }
            self.cells.insert(
                cell,
                Voxel {
                    material,
                    occupancy,
                },
            );
            if was_empty {
                self.bounds_min = cell;
                self.bounds_max = cell;
                self.bounds_dirty = false;
            } else if !self.bounds_dirty {
                for i in 0..3 {
                    self.bounds_min[i] = self.bounds_min[i].min(cell[i]);
                    self.bounds_max[i] = self.bounds_max[i].max(cell[i]);
                }
            }
            Ok(())
        }

        fn fill_voxel(&mut self, cell: [i32; 3], material: i32, occupancy: u8) -> mlua::Result<()> {
            if material == MATERIAL_AIR {
                return self.set_voxel(cell, MATERIAL_AIR, 0);
            }
            if occupancy == 0 {
                return Ok(());
            }
            let merged = self
                .cells
                .get(&cell)
                .map_or(occupancy, |old| old.occupancy.max(occupancy));
            self.set_voxel(cell, material, merged)
        }

        fn refresh_bounds_if_dirty(&mut self) {
            if !self.bounds_dirty {
                return;
            }
            self.bounds_dirty = false;
            let mut iter = self.cells.keys();
            let Some(&first) = iter.next() else {
                self.bounds_min = [0; 3];
                self.bounds_max = [0; 3];
                return;
            };
            let mut lo = first;
            let mut hi = first;
            for &c in iter {
                for i in 0..3 {
                    lo[i] = lo[i].min(c[i]);
                    hi[i] = hi[i].max(c[i]);
                }
            }
            self.bounds_min = lo;
            self.bounds_max = hi;
        }
    }

    struct TerrainWorldEntry {
        world: Weak<RefCell<world::World>>,
        grids: HashMap<String, TerrainGrid>,
    }

    thread_local! {
        static TERRAIN_STORE: RefCell<HashMap<usize, TerrainWorldEntry>> =
            RefCell::new(HashMap::new());
    }

    #[cfg(test)]
    pub(crate) fn debug_store_world_count() -> usize {
        TERRAIN_STORE.with(|store| store.borrow().len())
    }

    fn with_grid<R>(
        ctx: &WorldRef,
        terrain_id: &str,
        f: impl FnOnce(Option<&TerrainGrid>) -> R,
    ) -> R {
        let key = Rc::as_ptr(ctx) as usize;
        TERRAIN_STORE.with(|store| {
            let guard = store.borrow();
            let Some(entry) = guard.get(&key) else {
                return f(None);
            };
            if entry.world.strong_count() == 0 || !std::ptr::eq(entry.world.as_ptr(), Rc::as_ptr(ctx))
            {
                return f(None);
            }
            f(entry.grids.get(terrain_id).filter(|g| !g.is_empty()))
        })
    }

    fn mutate_grid<R>(
        ctx: &WorldRef,
        terrain_id: &str,
        create_if_missing: bool,
        f: impl FnOnce(&mut TerrainGrid) -> mlua::Result<R>,
    ) -> mlua::Result<Option<R>> {
        let key = Rc::as_ptr(ctx) as usize;
        TERRAIN_STORE.with(|store| {
            let mut guard = store.borrow_mut();
            let valid_existing = guard.get(&key).is_some_and(|entry| {
                entry.world.strong_count() > 0 && std::ptr::eq(entry.world.as_ptr(), Rc::as_ptr(ctx))
            });
            if !valid_existing {
                guard.remove(&key);
                if !create_if_missing {
                    if guard.is_empty() {
                        guard.shrink_to(0);
                    }
                    return Ok(None);
                }
                guard.retain(|_, entry| entry.world.strong_count() > 0);
                guard.insert(
                    key,
                    TerrainWorldEntry {
                        world: Rc::downgrade(ctx),
                        grids: HashMap::new(),
                    },
                );
            }
            let entry = guard.get_mut(&key).unwrap();
            if !create_if_missing && !entry.grids.contains_key(terrain_id) {
                if entry.grids.is_empty() {
                    guard.remove(&key);
                    if guard.is_empty() {
                        guard.shrink_to(0);
                    }
                }
                return Ok(None);
            }
            let grid = entry.grids.entry(terrain_id.to_owned()).or_default();
            let res = f(grid);
            if grid.is_empty() {
                grid.clear();
                entry.grids.remove(terrain_id);
                entry.grids.shrink_to_fit();
            } else {
                grid.refresh_bounds_if_dirty();
                if grid.cells.capacity() > grid.cells.len().saturating_mul(4).max(64) {
                    grid.cells.shrink_to_fit();
                }
            }
            if entry.grids.is_empty() {
                guard.remove(&key);
                if guard.is_empty() {
                    guard.shrink_to(0);
                }
            }
            res.map(Some)
        })
    }

    pub(crate) fn terrain_has_sparse_voxels(ctx: &WorldRef, terrain_id: &str) -> bool {
        with_grid(ctx, terrain_id, |g| g.is_some())
    }

    #[inline]
    fn aabb_cell_bounds(query_min: [f64; 3], query_max: [f64; 3]) -> Option<([i32; 3], [i32; 3])> {
        let mut lo = [0i32; 3];
        let mut hi = [0i32; 3];
        for i in 0..3 {
            if !query_min[i].is_finite() || !query_max[i].is_finite() || query_min[i] > query_max[i]
            {
                return None;
            }
            let (c0, c1) = if query_max[i] - query_min[i] <= 2e-9 {
                let c = (query_min[i] / CELL_SIZE).floor();
                (c, c)
            } else {
                (
                    ((query_min[i] + 1e-9) / CELL_SIZE).floor(),
                    ((query_max[i] - 1e-9) / CELL_SIZE).floor(),
                )
            };
            lo[i] = c0.clamp(i32::MIN as f64 + 1.0, i32::MAX as f64 - 1.0) as i32;
            hi[i] = c1.clamp(i32::MIN as f64 + 1.0, i32::MAX as f64 - 1.0) as i32;
            if lo[i] > hi[i] {
                return None;
            }
        }
        Some((lo, hi))
    }

    fn for_each_cell_in_grid_aabb(
        grid: &TerrainGrid,
        query_min: [f64; 3],
        query_max: [f64; 3],
        mut visit: impl FnMut([i32; 3], Voxel) -> bool,
    ) {
        let Some((mut lo, mut hi)) = aabb_cell_bounds(query_min, query_max) else {
            return;
        };
        for i in 0..3 {
            lo[i] = lo[i].max(grid.bounds_min[i]);
            hi[i] = hi[i].min(grid.bounds_max[i]);
            if lo[i] > hi[i] {
                return;
            }
        }
        let nx = (hi[0] as i64 - lo[0] as i64 + 1) as u128;
        let ny = (hi[1] as i64 - lo[1] as i64 + 1) as u128;
        let nz = (hi[2] as i64 - lo[2] as i64 + 1) as u128;
        let range_vol = nx.saturating_mul(ny).saturating_mul(nz);
        if range_vol <= grid.len() as u128 {
            for cx in lo[0]..=hi[0] {
                for cy in lo[1]..=hi[1] {
                    for cz in lo[2]..=hi[2] {
                        let cell = [cx, cy, cz];
                        if let Some(&v) = grid.cells.get(&cell) {
                            if !visit(cell, v) {
                                return;
                            }
                        }
                    }
                }
            }
        } else {
            for (&cell, &v) in &grid.cells {
                if cell[0] >= lo[0]
                    && cell[0] <= hi[0]
                    && cell[1] >= lo[1]
                    && cell[1] <= hi[1]
                    && cell[2] >= lo[2]
                    && cell[2] <= hi[2]
                    && !visit(cell, v)
                {
                    return;
                }
            }
        }
    }

    /// Return `(min, max)` world-space `[f64; 3]` AABBs of solid (non-Air, non-Water)
    /// `4x4x4`-stud `Terrain` cells overlapping `[query_min, query_max]`, up to `limit`.
    pub(crate) fn terrain_solid_aabb_near(
        ctx: &WorldRef,
        terrain_id: Option<&str>,
        query_min: [f64; 3],
        query_max: [f64; 3],
        limit: usize,
    ) -> Vec<([f64; 3], [f64; 3])> {
        if limit == 0 {
            return Vec::new();
        }
        let key = Rc::as_ptr(ctx) as usize;
        TERRAIN_STORE.with(|store| {
            let guard = store.borrow();
            let Some(entry) = guard.get(&key) else {
                return Vec::new();
            };
            if entry.world.strong_count() == 0 || !std::ptr::eq(entry.world.as_ptr(), Rc::as_ptr(ctx))
            {
                return Vec::new();
            }
            let mut out = Vec::new();
            let mut collect_from = |grid: &TerrainGrid| -> bool {
                if grid.is_empty() || out.len() >= limit {
                    return out.len() >= limit;
                }
                for_each_cell_in_grid_aabb(grid, query_min, query_max, |cell, voxel| {
                    if voxel.occupancy > 0
                        && voxel.material != MATERIAL_AIR
                        && voxel.material != MATERIAL_WATER
                    {
                        let min = [
                            cell[0] as f64 * CELL_SIZE,
                            cell[1] as f64 * CELL_SIZE,
                            cell[2] as f64 * CELL_SIZE,
                        ];
                        let max = [min[0] + CELL_SIZE, min[1] + CELL_SIZE, min[2] + CELL_SIZE];
                        out.push((min, max));
                        if out.len() >= limit {
                            return false;
                        }
                    }
                    true
                });
                out.len() >= limit
            };
            if let Some(tid) = terrain_id {
                if let Some(grid) = entry.grids.get(tid) {
                    let _ = collect_from(grid);
                }
            } else {
                for grid in entry.grids.values() {
                    if collect_from(grid) {
                        break;
                    }
                }
            }
            out
        })
    }

    pub(super) fn terrain_cells_in_aabb(
        ctx: &WorldRef,
        terrain_id: &str,
        query_min: [f64; 3],
        query_max: [f64; 3],
        ignore_water: bool,
        work: &mut usize,
    ) -> mlua::Result<Vec<([f64; 3], i32)>> {
        let mut cells = Vec::new();
        with_grid(ctx, terrain_id, |opt_grid| {
            let Some(grid) = opt_grid else {
                return;
            };
            let pad_min = [query_min[0] - 1e-6, query_min[1] - 1e-6, query_min[2] - 1e-6];
            let pad_max = [query_max[0] + 1e-6, query_max[1] + 1e-6, query_max[2] + 1e-6];
            for_each_cell_in_grid_aabb(grid, pad_min, pad_max, |cell, voxel| {
                if voxel.occupancy > 0
                    && voxel.material != MATERIAL_AIR
                    && !(ignore_water && voxel.material == MATERIAL_WATER)
                {
                    let center = [
                        cell[0] as f64 * CELL_SIZE + HALF_CELL,
                        cell[1] as f64 * CELL_SIZE + HALF_CELL,
                        cell[2] as f64 * CELL_SIZE + HALF_CELL,
                    ];
                    cells.push((center, voxel.material));
                }
                true
            });
        });
        *work = (*work).saturating_add(cells.len());
        if *work > 1_000_000 {
            return Err(err("spatial query geometry work limit exceeded"));
        }
        Ok(cells)
    }

    pub(super) fn terrain_overlaps_sphere(
        ctx: &WorldRef,
        world: &world::World,
        terrain_id: &str,
        center: [f64; 3],
        eff_r: f64,
        query_aabb: WorldAabb,
    ) -> mlua::Result<bool> {
        let eff_r_sq = eff_r * eff_r;
        let hit_sparse = with_grid(ctx, terrain_id, |opt_grid| {
            let Some(grid) = opt_grid else {
                return false;
            };
            let mut found = false;
            let pad_min = [
                query_aabb.low[0] - 1e-6,
                query_aabb.low[1] - 1e-6,
                query_aabb.low[2] - 1e-6,
            ];
            let pad_max = [
                query_aabb.high[0] + 1e-6,
                query_aabb.high[1] + 1e-6,
                query_aabb.high[2] + 1e-6,
            ];
            for_each_cell_in_grid_aabb(grid, pad_min, pad_max, |cell, voxel| {
                if voxel.occupancy > 0
                    && voxel.material != MATERIAL_AIR
                    && voxel.material != MATERIAL_WATER
                {
                    let c = [
                        cell[0] as f64 * CELL_SIZE + HALF_CELL,
                        cell[1] as f64 * CELL_SIZE + HALF_CELL,
                        cell[2] as f64 * CELL_SIZE + HALF_CELL,
                    ];
                    if sphere_box_rot(center, eff_r_sq, c, &IDENTITY_ROT, true, [HALF_CELL; 3]) {
                        found = true;
                        return false;
                    }
                }
                true
            });
            found
        });
        if hit_sparse {
            return Ok(true);
        }
        if let Ok(data) = world::get_property_from_world(world, terrain_id, "CollisionGeometry") {
            if data.get("kind").and_then(Json::as_str) == Some("voxel_grid") {
                let mut work = 0usize;
                for (c, half, _) in voxel_grid_cells(&data, true, &mut work)? {
                    if sphere_box_rot(center, eff_r_sq, c, &IDENTITY_ROT, true, half) {
                        return Ok(true);
                    }
                }
            }
        }
        Ok(false)
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn terrain_overlaps_box(
        ctx: &WorldRef,
        world: &world::World,
        terrain_id: &str,
        shape: &CFrameValue,
        ah: [f64; 3],
        shape_is_identity: bool,
        shape_axes: [[f64; 3]; 3],
        query_aabb: WorldAabb,
    ) -> mlua::Result<bool> {
        let id_axes = [[1.0, 0.0, 0.0], [0.0, 1.0, 0.0], [0.0, 0.0, 1.0]];
        let hit_sparse = with_grid(ctx, terrain_id, |opt_grid| {
            let Some(grid) = opt_grid else {
                return false;
            };
            let mut found = false;
            let pad_min = [
                query_aabb.low[0] - 1e-6,
                query_aabb.low[1] - 1e-6,
                query_aabb.low[2] - 1e-6,
            ];
            let pad_max = [
                query_aabb.high[0] + 1e-6,
                query_aabb.high[1] + 1e-6,
                query_aabb.high[2] + 1e-6,
            ];
            for_each_cell_in_grid_aabb(grid, pad_min, pad_max, |cell, voxel| {
                if voxel.occupancy > 0
                    && voxel.material != MATERIAL_AIR
                    && voxel.material != MATERIAL_WATER
                {
                    let c = [
                        cell[0] as f64 * CELL_SIZE + HALF_CELL,
                        cell[1] as f64 * CELL_SIZE + HALF_CELL,
                        cell[2] as f64 * CELL_SIZE + HALF_CELL,
                    ];
                    let overlaps = if shape_is_identity {
                        (c[0] - shape.position[0]).abs() <= ah[0] + HALF_CELL
                            && (c[1] - shape.position[1]).abs() <= ah[1] + HALF_CELL
                            && (c[2] - shape.position[2]).abs() <= ah[2] + HALF_CELL
                    } else {
                        boxes_overlap_with_axes(
                            shape.position,
                            shape_axes,
                            ah,
                            c,
                            id_axes,
                            [HALF_CELL; 3],
                        )
                    };
                    if overlaps {
                        found = true;
                        return false;
                    }
                }
                true
            });
            found
        });
        if hit_sparse {
            return Ok(true);
        }
        if let Ok(data) = world::get_property_from_world(world, terrain_id, "CollisionGeometry") {
            if data.get("kind").and_then(Json::as_str) == Some("voxel_grid") {
                let mut work = 0usize;
                for (c, half, _) in voxel_grid_cells(&data, true, &mut work)? {
                    let overlaps = if shape_is_identity {
                        (c[0] - shape.position[0]).abs() <= ah[0] + half[0]
                            && (c[1] - shape.position[1]).abs() <= ah[1] + half[1]
                            && (c[2] - shape.position[2]).abs() <= ah[2] + half[2]
                    } else {
                        boxes_overlap_with_axes(shape.position, shape_axes, ah, c, id_axes, half)
                    };
                    if overlaps {
                        return Ok(true);
                    }
                }
            }
        }
        Ok(false)
    }

    pub(super) fn terrain_overlaps_aabb(
        ctx: &WorldRef,
        world: &world::World,
        terrain_id: &str,
        query_aabb: WorldAabb,
    ) -> mlua::Result<bool> {
        if !terrain_solid_aabb_near(ctx, Some(terrain_id), query_aabb.low, query_aabb.high, 1)
            .is_empty()
        {
            return Ok(true);
        }
        if let Ok(data) = world::get_property_from_world(world, terrain_id, "CollisionGeometry") {
            if data.get("kind").and_then(Json::as_str) == Some("voxel_grid") {
                let mut work = 0usize;
                for (c, half, _) in voxel_grid_cells(&data, true, &mut work)? {
                    if query_aabb.overlaps_center_extents(c, half) {
                        return Ok(true);
                    }
                }
            }
        }
        Ok(false)
    }

    /// 3D Amanatides-Woo DDA voxel raycast over the sparse `4x4x4`-stud `TerrainGrid`.
    pub(super) fn raycast_terrain_grid(
        ctx: &WorldRef,
        terrain_id: &str,
        origin: [f64; 3],
        direction: [f64; 3],
        limit: f64,
        ignore_water: bool,
        work: &mut usize,
    ) -> mlua::Result<Option<(f64, [f64; 3], Json)>> {
        with_grid(ctx, terrain_id, |opt_grid| {
            let Some(grid) = opt_grid else {
                return Ok(None);
            };
            let grid_low = [
                grid.bounds_min[0] as f64 * CELL_SIZE,
                grid.bounds_min[1] as f64 * CELL_SIZE,
                grid.bounds_min[2] as f64 * CELL_SIZE,
            ];
            let grid_high = [
                (grid.bounds_max[0] as i64 + 1) as f64 * CELL_SIZE,
                (grid.bounds_max[1] as i64 + 1) as f64 * CELL_SIZE,
                (grid.bounds_max[2] as i64 + 1) as f64 * CELL_SIZE,
            ];

            let mut t_min = 0.0_f64;
            let mut t_max = limit;
            for i in 0..3 {
                if direction[i].abs() < 1e-15 {
                    if origin[i] < grid_low[i] - 1e-9 || origin[i] > grid_high[i] + 1e-9 {
                        return Ok(None);
                    }
                } else {
                    let inv = 1.0 / direction[i];
                    let mut t1 = (grid_low[i] - origin[i]) * inv;
                    let mut t2 = (grid_high[i] - origin[i]) * inv;
                    if t1 > t2 {
                        std::mem::swap(&mut t1, &mut t2);
                    }
                    t_min = t_min.max(t1);
                    t_max = t_max.min(t2);
                    if t_min > t_max + 1e-9 {
                        return Ok(None);
                    }
                }
            }

            let t_start = t_min.max(0.0);
            let start_pos = [
                origin[0] + direction[0] * t_start,
                origin[1] + direction[1] * t_start,
                origin[2] + direction[2] * t_start,
            ];

            let mut cur = [0i32; 3];
            let mut step = [0i32; 3];
            let mut t_max_axis = [f64::INFINITY; 3];
            let mut t_delta = [f64::INFINITY; 3];
            for i in 0..3 {
                let raw = (start_pos[i] / CELL_SIZE).floor() as i64;
                cur[i] = raw.clamp(grid.bounds_min[i] as i64, grid.bounds_max[i] as i64) as i32;
                if direction[i] > 1e-15 {
                    step[i] = 1;
                    let next_bound = (cur[i] as i64 + 1) as f64 * CELL_SIZE;
                    t_max_axis[i] = ((next_bound - origin[i]) / direction[i]).max(t_start);
                    t_delta[i] = CELL_SIZE / direction[i];
                } else if direction[i] < -1e-15 {
                    step[i] = -1;
                    let next_bound = cur[i] as f64 * CELL_SIZE;
                    t_max_axis[i] = ((next_bound - origin[i]) / direction[i]).max(t_start);
                    t_delta[i] = -CELL_SIZE / direction[i];
                }
            }

            let mut best: Option<(f64, [f64; 3], i32)> = None;
            let mut cur_t_enter = t_start;
            loop {
                *work = (*work).saturating_add(1);
                if *work > 1_000_000 {
                    return Err(err("ray query geometry work limit exceeded"));
                }
                if cur_t_enter > limit + 1e-9
                    || best.is_some_and(|(bt, _, _)| cur_t_enter > bt + 1e-9)
                {
                    break;
                }
                if let Some(&voxel) = grid.cells.get(&cur) {
                    if voxel.occupancy > 0
                        && voxel.material != MATERIAL_AIR
                        && !(ignore_water && voxel.material == MATERIAL_WATER)
                    {
                        let center = [
                            cur[0] as f64 * CELL_SIZE + HALF_CELL,
                            cur[1] as f64 * CELL_SIZE + HALF_CELL,
                            cur[2] as f64 * CELL_SIZE + HALF_CELL,
                        ];
                        let cur_lim = best.map_or(limit, |(bt, _, _)| bt);
                        if let Some((t, n)) = ray_box(
                            origin,
                            direction,
                            &CFrameValue::new(center, IDENTITY_ROT),
                            [HALF_CELL; 3],
                            cur_lim,
                        ) {
                            if best.is_none_or(|(bt, _, _)| t < bt) {
                                best = Some((t, n, voxel.material));
                            }
                        }
                    }
                }

                let axis = if t_max_axis[0] <= t_max_axis[1] && t_max_axis[0] <= t_max_axis[2] {
                    0
                } else if t_max_axis[1] <= t_max_axis[2] {
                    1
                } else {
                    2
                };
                if !t_max_axis[axis].is_finite() {
                    break;
                }
                cur_t_enter = t_max_axis[axis];
                cur[axis] = match cur[axis].checked_add(step[axis]) {
                    Some(next) => next,
                    None => break,
                };
                t_max_axis[axis] += t_delta[axis];
                if cur[axis] < grid.bounds_min[axis] || cur[axis] > grid.bounds_max[axis] {
                    break;
                }
            }

            Ok(best.map(|(t, n, mat)| {
                (
                    t,
                    n,
                    json!({"$enum": {"type": "Material", "value": mat}}),
                )
            }))
        })
    }

    fn ensure_terrain_receiver(ctx: &WorldRef, id: &str) -> mlua::Result<()> {
        if !world::is_a(ctx, id, "Terrain") {
            return Err(err("Terrain expected"));
        }
        Ok(())
    }

    fn read_vec3_arg(v: &Value, label: &str) -> mlua::Result<[f64; 3]> {
        let Value::Vector(vec) = v else {
            return Err(err(format!("{label} expects a Vector3")));
        };
        let out = [vec.x() as f64, vec.y() as f64, vec.z() as f64];
        if !out.iter().all(|x| x.is_finite()) {
            return Err(err(format!("{label} requires finite coordinates")));
        }
        Ok(out)
    }

    fn read_num_arg(v: &Value, label: &str) -> mlua::Result<f64> {
        let n = match v {
            Value::Number(n) => *n,
            Value::Integer(n) => *n as f64,
            _ => return Err(err(format!("{label} expects a number"))),
        };
        if !n.is_finite() {
            return Err(err(format!("{label} requires a finite number")));
        }
        Ok(n)
    }

    fn read_material_arg(v: &Value, label: &str) -> mlua::Result<i32> {
        let Value::UserData(ud) = v else {
            return Err(err(format!("{label} expects an Enum.Material")));
        };
        if !super::super::enums::enum_item_matches(ud, "Material")? {
            return Err(err(format!("{label} expects an Enum.Material")));
        }
        super::super::enums::enum_item_value(ud)
    }

    fn check_resolution_four(v: &Value, label: &str) -> mlua::Result<()> {
        let res = read_num_arg(v, "resolution")?;
        if (res - CELL_SIZE).abs() > 0.0 {
            return Err(err(format!("{label} resolution must be 4")));
        }
        Ok(())
    }

    fn world_to_cell_coords(p: [f64; 3]) -> mlua::Result<[i32; 3]> {
        let mut out = [0i32; 3];
        for i in 0..3 {
            let c = (p[i] / CELL_SIZE).floor();
            if !(-1_000_000_000.0..=1_000_000_000.0).contains(&c) {
                return Err(err("Terrain cell coordinate out of range"));
            }
            out[i] = c as i32;
        }
        Ok(out)
    }

    fn cell_is_solid(grid: Option<&TerrainGrid>, cell: [i32; 3]) -> bool {
        grid.and_then(|g| g.cells.get(&cell)).is_some_and(|v| {
            v.occupancy > 0 && v.material != MATERIAL_AIR && v.material != MATERIAL_WATER
        })
    }

    fn cell_is_empty(grid: Option<&TerrainGrid>, cell: [i32; 3]) -> bool {
        grid.and_then(|g| g.cells.get(&cell))
            .is_none_or(|v| v.occupancy == 0 || v.material == MATERIAL_AIR)
    }

    fn world_to_cell_prefer(
        ctx: &WorldRef,
        terrain_id: &str,
        pos: [f64; 3],
        prefer_solid: bool,
    ) -> mlua::Result<[i32; 3]> {
        let base = world_to_cell_coords(pos)?;
        Ok(with_grid(ctx, terrain_id, |opt_grid| {
            let matches_pref = |c: [i32; 3]| {
                if prefer_solid {
                    cell_is_solid(opt_grid, c)
                } else {
                    cell_is_empty(opt_grid, c)
                }
            };
            if matches_pref(base) {
                return base;
            }
            // Check neighboring boundary cells when `pos` lies on or within 0.25 studs
            // of one or more `4.0`-stud grid planes, preferring face neighbors first.
            const BOUNDARY_STUDS: f64 = 0.25;
            let mut axis_nudge: [Option<(i32, f64)>; 3] = [None; 3];
            for i in 0..3 {
                let u = pos[i] / CELL_SIZE;
                let frac = u - u.floor();
                let dist_lo = frac * CELL_SIZE;
                let dist_hi = (1.0 - frac) * CELL_SIZE;
                if dist_lo <= BOUNDARY_STUDS {
                    axis_nudge[i] = Some((-1, dist_lo));
                } else if dist_hi <= BOUNDARY_STUDS {
                    axis_nudge[i] = Some((1, dist_hi));
                }
            }
            let mut candidates: Vec<([i32; 3], usize, f64)> = Vec::new();
            for mask in 1u8..8u8 {
                let mut cell = base;
                let mut axes_changed = 0usize;
                let mut dist_sq = 0.0_f64;
                let mut ok = true;
                for i in 0..3 {
                    if mask & (1 << i) != 0 {
                        if let Some((delta, dist)) = axis_nudge[i] {
                            cell[i] = cell[i].saturating_add(delta);
                            axes_changed += 1;
                            dist_sq += dist * dist;
                        } else {
                            ok = false;
                            break;
                        }
                    }
                }
                if ok {
                    candidates.push((cell, axes_changed, dist_sq));
                }
            }
            candidates.sort_by(|a, b| a.1.cmp(&b.1).then_with(|| a.2.total_cmp(&b.2)));
            for (cand, _, _) in candidates {
                if matches_pref(cand) {
                    return cand;
                }
            }
            base
        }))
    }

    fn world_to_cell(_lua: &Lua, ctx: &WorldRef, id: &str, args: MultiValue) -> mlua::Result<MultiValue> {
        ensure_terrain_receiver(ctx, id)?;
        if args.len() != 1 {
            return Err(err("WorldToCell expects one Vector3"));
        }
        let p = read_vec3_arg(args.front().unwrap(), "WorldToCell")?;
        let c = world_to_cell_coords(p)?;
        Ok(single_return(Value::Vector(Vector::new(
            c[0] as f32,
            c[1] as f32,
            c[2] as f32,
        ))))
    }

    fn world_to_cell_prefer_solid(
        _lua: &Lua,
        ctx: &WorldRef,
        id: &str,
        args: MultiValue,
    ) -> mlua::Result<MultiValue> {
        ensure_terrain_receiver(ctx, id)?;
        if args.len() != 1 {
            return Err(err("WorldToCellPreferSolid expects one Vector3"));
        }
        let p = read_vec3_arg(args.front().unwrap(), "WorldToCellPreferSolid")?;
        let c = world_to_cell_prefer(ctx, id, p, true)?;
        Ok(single_return(Value::Vector(Vector::new(
            c[0] as f32,
            c[1] as f32,
            c[2] as f32,
        ))))
    }

    fn world_to_cell_prefer_empty(
        _lua: &Lua,
        ctx: &WorldRef,
        id: &str,
        args: MultiValue,
    ) -> mlua::Result<MultiValue> {
        ensure_terrain_receiver(ctx, id)?;
        if args.len() != 1 {
            return Err(err("WorldToCellPreferEmpty expects one Vector3"));
        }
        let p = read_vec3_arg(args.front().unwrap(), "WorldToCellPreferEmpty")?;
        let c = world_to_cell_prefer(ctx, id, p, false)?;
        Ok(single_return(Value::Vector(Vector::new(
            c[0] as f32,
            c[1] as f32,
            c[2] as f32,
        ))))
    }

    fn cell_to_world(_lua: &Lua, ctx: &WorldRef, id: &str, args: MultiValue) -> mlua::Result<MultiValue> {
        ensure_terrain_receiver(ctx, id)?;
        if args.len() != 3 {
            return Err(err("CellToWorld expects x, y, z numbers"));
        }
        let mut iter = args.into_iter();
        let x = read_num_arg(&iter.next().unwrap(), "x")?.trunc();
        let y = read_num_arg(&iter.next().unwrap(), "y")?.trunc();
        let z = read_num_arg(&iter.next().unwrap(), "z")?.trunc();
        Ok(single_return(Value::Vector(Vector::new(
            (x * CELL_SIZE) as f32,
            (y * CELL_SIZE) as f32,
            (z * CELL_SIZE) as f32,
        ))))
    }

    fn cell_center_to_world(
        _lua: &Lua,
        ctx: &WorldRef,
        id: &str,
        args: MultiValue,
    ) -> mlua::Result<MultiValue> {
        ensure_terrain_receiver(ctx, id)?;
        if args.len() != 3 {
            return Err(err("CellCenterToWorld expects x, y, z numbers"));
        }
        let mut iter = args.into_iter();
        let x = read_num_arg(&iter.next().unwrap(), "x")?.trunc();
        let y = read_num_arg(&iter.next().unwrap(), "y")?.trunc();
        let z = read_num_arg(&iter.next().unwrap(), "z")?.trunc();
        Ok(single_return(Value::Vector(Vector::new(
            (x * CELL_SIZE + HALF_CELL) as f32,
            (y * CELL_SIZE + HALF_CELL) as f32,
            (z * CELL_SIZE + HALF_CELL) as f32,
        ))))
    }

    fn checked_scan_bounds(world_min: [f64; 3], world_max: [f64; 3]) -> mlua::Result<Option<([i32; 3], [i32; 3])>> {
        let mut lo = [0i32; 3];
        let mut hi = [0i32; 3];
        for i in 0..3 {
            if world_max[i] <= world_min[i] + 1e-9 {
                return Ok(None);
            }
            let c0 = ((world_min[i] + 1e-6) / CELL_SIZE).floor();
            let c1 = ((world_max[i] - 1e-6) / CELL_SIZE).floor();
            if !(-1_000_000_000.0..=1_000_000_000.0).contains(&c0)
                || !(-1_000_000_000.0..=1_000_000_000.0).contains(&c1)
            {
                return Err(err("Terrain fill bounds exceed supported coordinate range"));
            }
            lo[i] = c0 as i32;
            hi[i] = (c1 as i32).max(lo[i]);
        }
        let nx = hi[0] as i64 - lo[0] as i64 + 1;
        let ny = hi[1] as i64 - lo[1] as i64 + 1;
        let nz = hi[2] as i64 - lo[2] as i64 + 1;
        let vol = nx
            .checked_mul(ny)
            .and_then(|v| v.checked_mul(nz))
            .ok_or_else(|| err("Terrain fill volume exceeds limit"))?;
        if vol > MAX_EDIT_SCAN_CELLS {
            return Err(err("Terrain fill volume exceeds 262144-cell edit limit"));
        }
        Ok(Some((lo, hi)))
    }

    const SUB_OFFSETS: [f64; 4] = [0.5, 1.5, 2.5, 3.5];

    fn fill_block(lua: &Lua, ctx: &WorldRef, id: &str, args: MultiValue) -> mlua::Result<MultiValue> {
        ensure_terrain_receiver(ctx, id)?;
        if args.len() != 3 {
            return Err(err("FillBlock expects cframe, size, and material"));
        }
        let mut iter = args.into_iter();
        let cf = part_queries::finite_cframe_arg(lua, &iter.next().unwrap())?;
        let size = read_vec3_arg(&iter.next().unwrap(), "size")?;
        let mat = read_material_arg(&iter.next().unwrap(), "FillBlock")?;
        if size.iter().any(|&v| v < 0.0) {
            return Err(err("FillBlock size must be non-negative"));
        }
        if size.iter().any(|&v| v == 0.0) {
            return Ok(MultiValue::new());
        }
        let is_id = cf.rotation == IDENTITY_ROT;
        let half = [size[0] * 0.5, size[1] * 0.5, size[2] * 0.5];
        let ext = obb_world_extents(&cf.rotation, half, is_id);
        let world_min = [
            cf.position[0] - ext[0],
            cf.position[1] - ext[1],
            cf.position[2] - ext[2],
        ];
        let world_max = [
            cf.position[0] + ext[0],
            cf.position[1] + ext[1],
            cf.position[2] + ext[2],
        ];
        let Some((lo, hi)) = checked_scan_bounds(world_min, world_max)? else {
            return Ok(MultiValue::new());
        };
        let obb_axes = axes(&cf);
        let id_axes = [[1.0, 0.0, 0.0], [0.0, 1.0, 0.0], [0.0, 0.0, 1.0]];
        let shrunk_half = [
            (half[0] - 1e-7).max(0.0),
            (half[1] - 1e-7).max(0.0),
            (half[2] - 1e-7).max(0.0),
        ];

        mutate_grid(ctx, id, mat != MATERIAL_AIR, |grid| {
            for cx in lo[0]..=hi[0] {
                let x0 = cx as f64 * CELL_SIZE;
                for cy in lo[1]..=hi[1] {
                    let y0 = cy as f64 * CELL_SIZE;
                    for cz in lo[2]..=hi[2] {
                        let z0 = cz as f64 * CELL_SIZE;
                        let occ = if is_id {
                            let ox = (world_max[0].min(x0 + CELL_SIZE) - world_min[0].max(x0)).max(0.0);
                            let oy = (world_max[1].min(y0 + CELL_SIZE) - world_min[1].max(y0)).max(0.0);
                            let oz = (world_max[2].min(z0 + CELL_SIZE) - world_min[2].max(z0)).max(0.0);
                            let frac = (ox * oy * oz) / 64.0;
                            if frac <= 1e-9 {
                                continue;
                            }
                            (frac * 255.0).round().clamp(1.0, 255.0) as u8
                        } else {
                            let cell_center = [x0 + HALF_CELL, y0 + HALF_CELL, z0 + HALF_CELL];
                            if !boxes_overlap_with_axes(
                                cf.position,
                                obb_axes,
                                shrunk_half,
                                cell_center,
                                id_axes,
                                [HALF_CELL; 3],
                            ) {
                                continue;
                            }
                            let mut hits = 0u32;
                            for sx in SUB_OFFSETS {
                                for sy in SUB_OFFSETS {
                                    for sz in SUB_OFFSETS {
                                        let d = [
                                            x0 + sx - cf.position[0],
                                            y0 + sy - cf.position[1],
                                            z0 + sz - cf.position[2],
                                        ];
                                        let loc = mul_t(cf.rotation, d);
                                        if loc[0].abs() <= half[0] + 1e-9
                                            && loc[1].abs() <= half[1] + 1e-9
                                            && loc[2].abs() <= half[2] + 1e-9
                                        {
                                            hits += 1;
                                        }
                                    }
                                }
                            }
                            if hits == 0 {
                                let approx = (size[0].min(CELL_SIZE)
                                    * size[1].min(CELL_SIZE)
                                    * size[2].min(CELL_SIZE))
                                    / 64.0;
                                (approx * 255.0).ceil().clamp(1.0, 255.0) as u8
                            } else {
                                ((hits as f64 / 64.0) * 255.0).round().clamp(1.0, 255.0) as u8
                            }
                        };
                        grid.fill_voxel([cx, cy, cz], mat, occ)?;
                    }
                }
            }
            Ok(())
        })?;
        Ok(MultiValue::new())
    }

    fn fill_ball(_lua: &Lua, ctx: &WorldRef, id: &str, args: MultiValue) -> mlua::Result<MultiValue> {
        ensure_terrain_receiver(ctx, id)?;
        if args.len() != 3 {
            return Err(err("FillBall expects center, radius, and material"));
        }
        let mut iter = args.into_iter();
        let center = read_vec3_arg(&iter.next().unwrap(), "center")?;
        let radius = read_num_arg(&iter.next().unwrap(), "radius")?;
        let mat = read_material_arg(&iter.next().unwrap(), "FillBall")?;
        if radius < 0.0 {
            return Err(err("FillBall radius must be non-negative"));
        }
        if radius == 0.0 {
            return Ok(MultiValue::new());
        }
        let world_min = [center[0] - radius, center[1] - radius, center[2] - radius];
        let world_max = [center[0] + radius, center[1] + radius, center[2] + radius];
        let Some((lo, hi)) = checked_scan_bounds(world_min, world_max)? else {
            return Ok(MultiValue::new());
        };
        let r_sq = radius * radius;
        mutate_grid(ctx, id, mat != MATERIAL_AIR, |grid| {
            for cx in lo[0]..=hi[0] {
                let x0 = cx as f64 * CELL_SIZE;
                let x1 = x0 + CELL_SIZE;
                let dx_min = (center[0] - center[0].clamp(x0, x1)).powi(2);
                let dx_max = (center[0] - x0).abs().max((center[0] - x1).abs()).powi(2);
                for cy in lo[1]..=hi[1] {
                    let y0 = cy as f64 * CELL_SIZE;
                    let y1 = y0 + CELL_SIZE;
                    let dy_min = (center[1] - center[1].clamp(y0, y1)).powi(2);
                    if dx_min + dy_min >= r_sq - 1e-9 {
                        continue;
                    }
                    let dy_max = (center[1] - y0).abs().max((center[1] - y1).abs()).powi(2);
                    for cz in lo[2]..=hi[2] {
                        let z0 = cz as f64 * CELL_SIZE;
                        let z1 = z0 + CELL_SIZE;
                        let dz_min = (center[2] - center[2].clamp(z0, z1)).powi(2);
                        if dx_min + dy_min + dz_min >= r_sq - 1e-9 {
                            continue;
                        }
                        let dz_max = (center[2] - z0).abs().max((center[2] - z1).abs()).powi(2);
                        let occ = if dx_max + dy_max + dz_max <= r_sq {
                            255
                        } else {
                            let mut hits = 0u32;
                            for sx in SUB_OFFSETS {
                                let dxs = (x0 + sx - center[0]).powi(2);
                                for sy in SUB_OFFSETS {
                                    let dys = (y0 + sy - center[1]).powi(2);
                                    for sz in SUB_OFFSETS {
                                        let dzs = (z0 + sz - center[2]).powi(2);
                                        if dxs + dys + dzs <= r_sq {
                                            hits += 1;
                                        }
                                    }
                                }
                            }
                            if hits == 0 {
                                let vol = (4.0 / 3.0) * std::f64::consts::PI * radius.powi(3);
                                ((vol / 64.0) * 255.0).ceil().clamp(1.0, 255.0) as u8
                            } else {
                                ((hits as f64 / 64.0) * 255.0).round().clamp(1.0, 255.0) as u8
                            }
                        };
                        grid.fill_voxel([cx, cy, cz], mat, occ)?;
                    }
                }
            }
            Ok(())
        })?;
        Ok(MultiValue::new())
    }

    fn fill_cylinder(lua: &Lua, ctx: &WorldRef, id: &str, args: MultiValue) -> mlua::Result<MultiValue> {
        ensure_terrain_receiver(ctx, id)?;
        if args.len() != 4 {
            return Err(err("FillCylinder expects cframe, height, radius, and material"));
        }
        let mut iter = args.into_iter();
        let cf = part_queries::finite_cframe_arg(lua, &iter.next().unwrap())?;
        let height = read_num_arg(&iter.next().unwrap(), "height")?;
        let radius = read_num_arg(&iter.next().unwrap(), "radius")?;
        let mat = read_material_arg(&iter.next().unwrap(), "FillCylinder")?;
        if height < 0.0 || radius < 0.0 {
            return Err(err("FillCylinder height and radius must be non-negative"));
        }
        if height == 0.0 || radius == 0.0 {
            return Ok(MultiValue::new());
        }
        let is_id = cf.rotation == IDENTITY_ROT;
        let half_h = height * 0.5;
        let half = [radius, half_h, radius];
        let ext = obb_world_extents(&cf.rotation, half, is_id);
        let world_min = [
            cf.position[0] - ext[0],
            cf.position[1] - ext[1],
            cf.position[2] - ext[2],
        ];
        let world_max = [
            cf.position[0] + ext[0],
            cf.position[1] + ext[1],
            cf.position[2] + ext[2],
        ];
        let Some((lo, hi)) = checked_scan_bounds(world_min, world_max)? else {
            return Ok(MultiValue::new());
        };
        let r_sq = radius * radius;
        let obb_axes = axes(&cf);
        let id_axes = [[1.0, 0.0, 0.0], [0.0, 1.0, 0.0], [0.0, 0.0, 1.0]];

        mutate_grid(ctx, id, mat != MATERIAL_AIR, |grid| {
            for cx in lo[0]..=hi[0] {
                let x0 = cx as f64 * CELL_SIZE;
                for cy in lo[1]..=hi[1] {
                    let y0 = cy as f64 * CELL_SIZE;
                    for cz in lo[2]..=hi[2] {
                        let z0 = cz as f64 * CELL_SIZE;
                        if !is_id {
                            let c = [x0 + HALF_CELL, y0 + HALF_CELL, z0 + HALF_CELL];
                            if !boxes_overlap_with_axes(
                                cf.position,
                                obb_axes,
                                half,
                                c,
                                id_axes,
                                [HALF_CELL; 3],
                            ) {
                                continue;
                            }
                        }
                        let mut hits = 0u32;
                        for sx in SUB_OFFSETS {
                            for sy in SUB_OFFSETS {
                                for sz in SUB_OFFSETS {
                                    let d = [
                                        x0 + sx - cf.position[0],
                                        y0 + sy - cf.position[1],
                                        z0 + sz - cf.position[2],
                                    ];
                                    let loc = if is_id { d } else { mul_t(cf.rotation, d) };
                                    if loc[1].abs() <= half_h + 1e-9
                                        && loc[0] * loc[0] + loc[2] * loc[2] <= r_sq + 1e-9
                                    {
                                        hits += 1;
                                    }
                                }
                            }
                        }
                        if hits > 0 {
                            let occ = ((hits as f64 / 64.0) * 255.0).round().clamp(1.0, 255.0) as u8;
                            grid.fill_voxel([cx, cy, cz], mat, occ)?;
                        }
                    }
                }
            }
            Ok(())
        })?;
        Ok(MultiValue::new())
    }

    fn fill_wedge(lua: &Lua, ctx: &WorldRef, id: &str, args: MultiValue) -> mlua::Result<MultiValue> {
        ensure_terrain_receiver(ctx, id)?;
        if args.len() != 3 {
            return Err(err("FillWedge expects cframe, size, and material"));
        }
        let mut iter = args.into_iter();
        let cf = part_queries::finite_cframe_arg(lua, &iter.next().unwrap())?;
        let size = read_vec3_arg(&iter.next().unwrap(), "size")?;
        let mat = read_material_arg(&iter.next().unwrap(), "FillWedge")?;
        if size.iter().any(|&v| v < 0.0) {
            return Err(err("FillWedge size must be non-negative"));
        }
        if size.iter().any(|&v| v == 0.0) {
            return Ok(MultiValue::new());
        }
        let is_id = cf.rotation == IDENTITY_ROT;
        let half = [size[0] * 0.5, size[1] * 0.5, size[2] * 0.5];
        let ext = obb_world_extents(&cf.rotation, half, is_id);
        let world_min = [
            cf.position[0] - ext[0],
            cf.position[1] - ext[1],
            cf.position[2] - ext[2],
        ];
        let world_max = [
            cf.position[0] + ext[0],
            cf.position[1] + ext[1],
            cf.position[2] + ext[2],
        ];
        let Some((lo, hi)) = checked_scan_bounds(world_min, world_max)? else {
            return Ok(MultiValue::new());
        };
        let obb_axes = axes(&cf);
        let id_axes = [[1.0, 0.0, 0.0], [0.0, 1.0, 0.0], [0.0, 0.0, 1.0]];

        mutate_grid(ctx, id, mat != MATERIAL_AIR, |grid| {
            for cx in lo[0]..=hi[0] {
                let x0 = cx as f64 * CELL_SIZE;
                for cy in lo[1]..=hi[1] {
                    let y0 = cy as f64 * CELL_SIZE;
                    for cz in lo[2]..=hi[2] {
                        let z0 = cz as f64 * CELL_SIZE;
                        if !is_id {
                            let c = [x0 + HALF_CELL, y0 + HALF_CELL, z0 + HALF_CELL];
                            if !boxes_overlap_with_axes(
                                cf.position,
                                obb_axes,
                                half,
                                c,
                                id_axes,
                                [HALF_CELL; 3],
                            ) {
                                continue;
                            }
                        }
                        let mut hits = 0u32;
                        for sx in SUB_OFFSETS {
                            for sy in SUB_OFFSETS {
                                for sz in SUB_OFFSETS {
                                    let d = [
                                        x0 + sx - cf.position[0],
                                        y0 + sy - cf.position[1],
                                        z0 + sz - cf.position[2],
                                    ];
                                    let loc = if is_id { d } else { mul_t(cf.rotation, d) };
                                    if loc[0].abs() <= half[0] + 1e-9
                                        && loc[1].abs() <= half[1] + 1e-9
                                        && loc[2].abs() <= half[2] + 1e-9
                                        && loc[1] * half[2] - loc[2] * half[1] <= 1e-9
                                    {
                                        hits += 1;
                                    }
                                }
                            }
                        }
                        if hits > 0 {
                            let occ = ((hits as f64 / 64.0) * 255.0).round().clamp(1.0, 255.0) as u8;
                            grid.fill_voxel([cx, cy, cz], mat, occ)?;
                        }
                    }
                }
            }
            Ok(())
        })?;
        Ok(MultiValue::new())
    }

    fn parse_region_cells(
        v: &Value,
        label: &str,
        require_nonempty: bool,
        max_cells: usize,
    ) -> mlua::Result<([i32; 3], [usize; 3])> {
        let (low, high) = misc_values::region3_bounds(v)
            .ok_or_else(|| err(format!("{label} expects a Region3")))?;
        if !low.iter().chain(high.iter()).all(|x| x.is_finite())
            || (0..3).any(|i| low[i] > high[i])
        {
            return Err(err(format!("{label} requires finite ordered Region3 bounds")));
        }
        let mut c_min = [0i32; 3];
        let mut dims = [0usize; 3];
        for i in 0..3 {
            let c0 = (low[i] / CELL_SIZE).floor();
            let c1 = (high[i] / CELL_SIZE).ceil();
            if !(-1_000_000_000.0..=1_000_000_000.0).contains(&c0)
                || !(-1_000_000_000.0..=1_000_000_000.0).contains(&c1)
            {
                return Err(err(format!("{label} Region3 exceeds cell coordinate limits")));
            }
            let lo = c0 as i32;
            let hi = c1 as i32;
            c_min[i] = lo;
            dims[i] = (hi - lo).max(0) as usize;
        }
        if require_nonempty && dims.contains(&0) {
            return Err(err(format!(
                "{label} Region3 must have positive volume"
            )));
        }
        let total = dims[0]
            .checked_mul(dims[1])
            .and_then(|n| n.checked_mul(dims[2]))
            .ok_or_else(|| err(format!("{label} Region3 exceeds voxel count limit")))?;
        if total > max_cells {
            return Err(err(format!(
                "{label} Region3 exceeds maximum volume of {max_cells} cells"
            )));
        }
        Ok((c_min, dims))
    }

    fn fill_region(_lua: &Lua, ctx: &WorldRef, id: &str, args: MultiValue) -> mlua::Result<MultiValue> {
        ensure_terrain_receiver(ctx, id)?;
        if args.len() != 3 {
            return Err(err("FillRegion expects region, resolution, and material"));
        }
        let mut iter = args.into_iter();
        let reg_val = iter.next().unwrap();
        let res_val = iter.next().unwrap();
        let mat = read_material_arg(&iter.next().unwrap(), "FillRegion")?;
        check_resolution_four(&res_val, "FillRegion")?;
        let (c_min, dims) =
            parse_region_cells(&reg_val, "FillRegion", false, MAX_EDIT_SCAN_CELLS as usize)?;
        if dims.contains(&0) {
            return Ok(MultiValue::new());
        }
        mutate_grid(ctx, id, mat != MATERIAL_AIR, |grid| {
            for ix in 0..dims[0] {
                for iy in 0..dims[1] {
                    for iz in 0..dims[2] {
                        let cell = [
                            c_min[0] + ix as i32,
                            c_min[1] + iy as i32,
                            c_min[2] + iz as i32,
                        ];
                        grid.set_voxel(cell, mat, 255)?;
                    }
                }
            }
            Ok(())
        })?;
        Ok(MultiValue::new())
    }

    fn replace_material(
        _lua: &Lua,
        ctx: &WorldRef,
        id: &str,
        args: MultiValue,
    ) -> mlua::Result<MultiValue> {
        ensure_terrain_receiver(ctx, id)?;
        if args.len() != 4 {
            return Err(err(
                "ReplaceMaterial expects region, resolution, sourceMaterial, and targetMaterial",
            ));
        }
        let mut iter = args.into_iter();
        let reg_val = iter.next().unwrap();
        let res_val = iter.next().unwrap();
        let src_mat = read_material_arg(&iter.next().unwrap(), "sourceMaterial")?;
        let dst_mat = read_material_arg(&iter.next().unwrap(), "targetMaterial")?;
        check_resolution_four(&res_val, "ReplaceMaterial")?;
        let (c_min, dims) =
            parse_region_cells(&reg_val, "ReplaceMaterial", false, MAX_EDIT_SCAN_CELLS as usize)?;
        if dims.contains(&0) || src_mat == dst_mat {
            return Ok(MultiValue::new());
        }
        let c_max_excl = [
            c_min[0] + dims[0] as i32,
            c_min[1] + dims[1] as i32,
            c_min[2] + dims[2] as i32,
        ];
        mutate_grid(ctx, id, src_mat == MATERIAL_AIR && dst_mat != MATERIAL_AIR, |grid| {
            if src_mat == MATERIAL_AIR {
                for ix in 0..dims[0] {
                    for iy in 0..dims[1] {
                        for iz in 0..dims[2] {
                            let cell = [
                                c_min[0] + ix as i32,
                                c_min[1] + iy as i32,
                                c_min[2] + iz as i32,
                            ];
                            if !grid.cells.contains_key(&cell) {
                                grid.set_voxel(cell, dst_mat, 255)?;
                            }
                        }
                    }
                }
            } else if dst_mat == MATERIAL_AIR {
                let vol = dims[0] * dims[1] * dims[2];
                if vol <= grid.len() {
                    for ix in 0..dims[0] {
                        for iy in 0..dims[1] {
                            for iz in 0..dims[2] {
                                let cell = [
                                    c_min[0] + ix as i32,
                                    c_min[1] + iy as i32,
                                    c_min[2] + iz as i32,
                                ];
                                if grid.cells.get(&cell).is_some_and(|v| v.material == src_mat) {
                                    grid.set_voxel(cell, MATERIAL_AIR, 0)?;
                                }
                            }
                        }
                    }
                } else {
                    let to_remove: Vec<[i32; 3]> = grid
                        .cells
                        .iter()
                        .filter(|&(c, v)| {
                            v.material == src_mat
                                && c[0] >= c_min[0]
                                && c[0] < c_max_excl[0]
                                && c[1] >= c_min[1]
                                && c[1] < c_max_excl[1]
                                && c[2] >= c_min[2]
                                && c[2] < c_max_excl[2]
                        })
                        .map(|(&c, _)| c)
                        .collect();
                    for c in to_remove {
                        grid.set_voxel(c, MATERIAL_AIR, 0)?;
                    }
                }
            } else {
                let vol = dims[0] * dims[1] * dims[2];
                if vol <= grid.len() {
                    for ix in 0..dims[0] {
                        for iy in 0..dims[1] {
                            for iz in 0..dims[2] {
                                let cell = [
                                    c_min[0] + ix as i32,
                                    c_min[1] + iy as i32,
                                    c_min[2] + iz as i32,
                                ];
                                if let Some(v) = grid.cells.get_mut(&cell) {
                                    if v.material == src_mat {
                                        v.material = dst_mat;
                                    }
                                }
                            }
                        }
                    }
                } else {
                    for (c, v) in &mut grid.cells {
                        if v.material == src_mat
                            && c[0] >= c_min[0]
                            && c[0] < c_max_excl[0]
                            && c[1] >= c_min[1]
                            && c[1] < c_max_excl[1]
                            && c[2] >= c_min[2]
                            && c[2] < c_max_excl[2]
                        {
                            v.material = dst_mat;
                        }
                    }
                }
            }
            Ok(())
        })?;
        Ok(MultiValue::new())
    }

    fn read_voxels(lua: &Lua, ctx: &WorldRef, id: &str, args: MultiValue) -> mlua::Result<MultiValue> {
        ensure_terrain_receiver(ctx, id)?;
        if args.len() != 2 {
            return Err(err("ReadVoxels expects region and resolution"));
        }
        let mut iter = args.into_iter();
        let reg_val = iter.next().unwrap();
        let res_val = iter.next().unwrap();
        check_resolution_four(&res_val, "ReadVoxels")?;
        let (c_min, dims) =
            parse_region_cells(&reg_val, "ReadVoxels", true, MAX_READ_WRITE_CELLS)?;
        let (nx, ny, nz) = (dims[0], dims[1], dims[2]);

        let air_val = Value::UserData(super::super::enums::enum_item(lua, "Material", "Air")?);
        let mut mat_cache: Vec<(i32, Value)> = vec![(MATERIAL_AIR, air_val.clone())];

        let size_vec = Vector::new(nx as f32, ny as f32, nz as f32);
        let materials = lua.create_table_with_capacity(nx, 1)?;
        let occupancies = lua.create_table_with_capacity(nx, 1)?;
        materials.raw_set("Size", Value::Vector(size_vec))?;
        occupancies.raw_set("Size", Value::Vector(size_vec))?;

        with_grid(ctx, id, |opt_grid| -> mlua::Result<()> {
            for ix in 0..nx {
                let mat_x = lua.create_table_with_capacity(ny, 0)?;
                let occ_x = lua.create_table_with_capacity(ny, 0)?;
                for iy in 0..ny {
                    let mat_xy = lua.create_table_with_capacity(nz, 0)?;
                    let occ_xy = lua.create_table_with_capacity(nz, 0)?;
                    for iz in 0..nz {
                        let cell = [
                            c_min[0] + ix as i32,
                            c_min[1] + iy as i32,
                            c_min[2] + iz as i32,
                        ];
                        if let Some(&v) = opt_grid.and_then(|g| g.cells.get(&cell)) {
                            let mv = if let Some((_, cached)) =
                                mat_cache.iter().find(|(code, _)| *code == v.material)
                            {
                                cached.clone()
                            } else {
                                let decoded = values::from_json(
                                    lua,
                                    &json!({"$enum": {"type": "Material", "value": v.material}}),
                                )?;
                                mat_cache.push((v.material, decoded.clone()));
                                decoded
                            };
                            mat_xy.raw_set(iz + 1, mv)?;
                            occ_xy.raw_set(iz + 1, f64::from(v.occupancy) / 255.0)?;
                        } else {
                            mat_xy.raw_set(iz + 1, air_val.clone())?;
                            occ_xy.raw_set(iz + 1, 0.0_f64)?;
                        }
                    }
                    mat_x.raw_set(iy + 1, mat_xy)?;
                    occ_x.raw_set(iy + 1, occ_xy)?;
                }
                materials.raw_set(ix + 1, mat_x)?;
                occupancies.raw_set(ix + 1, occ_x)?;
            }
            Ok(())
        })?;

        Ok(MultiValue::from_vec(vec![
            Value::Table(materials),
            Value::Table(occupancies),
        ]))
    }

    fn write_voxels(
        _lua: &Lua,
        ctx: &WorldRef,
        id: &str,
        args: MultiValue,
    ) -> mlua::Result<MultiValue> {
        ensure_terrain_receiver(ctx, id)?;
        if args.len() != 4 {
            return Err(err(
                "WriteVoxels expects region, resolution, materials, and occupancies",
            ));
        }
        let mut iter = args.into_iter();
        let reg_val = iter.next().unwrap();
        let res_val = iter.next().unwrap();
        let mats_val = iter.next().unwrap();
        let occs_val = iter.next().unwrap();
        check_resolution_four(&res_val, "WriteVoxels")?;
        let (c_min, dims) =
            parse_region_cells(&reg_val, "WriteVoxels", true, MAX_READ_WRITE_CELLS)?;
        let (nx, ny, nz) = (dims[0], dims[1], dims[2]);
        let Value::Table(mats_tbl) = mats_val else {
            return Err(err("WriteVoxels materials must be a 3D table"));
        };
        let Value::Table(occs_tbl) = occs_val else {
            return Err(err("WriteVoxels occupancies must be a 3D table"));
        };

        let mut parsed = Vec::with_capacity(nx * ny * nz);
        let mut any_non_air = false;
        for ix in 0..nx {
            let Value::Table(mx) = mats_tbl.raw_get::<Value>(ix + 1)? else {
                return Err(err("WriteVoxels materials dimension mismatch"));
            };
            let Value::Table(ox) = occs_tbl.raw_get::<Value>(ix + 1)? else {
                return Err(err("WriteVoxels occupancies dimension mismatch"));
            };
            for iy in 0..ny {
                let Value::Table(mxy) = mx.raw_get::<Value>(iy + 1)? else {
                    return Err(err("WriteVoxels materials dimension mismatch"));
                };
                let Value::Table(oxy) = ox.raw_get::<Value>(iy + 1)? else {
                    return Err(err("WriteVoxels occupancies dimension mismatch"));
                };
                for iz in 0..nz {
                    let mv: Value = mxy.raw_get(iz + 1)?;
                    let ov: Value = oxy.raw_get(iz + 1)?;
                    let mat = read_material_arg(&mv, "WriteVoxels material")?;
                    let occ_f = read_num_arg(&ov, "WriteVoxels occupancy")?.clamp(0.0, 1.0);
                    let occ = if mat == MATERIAL_AIR {
                        0
                    } else {
                        (occ_f * 255.0).round() as u8
                    };
                    if mat != MATERIAL_AIR && occ > 0 {
                        any_non_air = true;
                    }
                    parsed.push(([c_min[0] + ix as i32, c_min[1] + iy as i32, c_min[2] + iz as i32], mat, occ));
                }
            }
        }

        mutate_grid(ctx, id, any_non_air, |grid| {
            for (cell, mat, occ) in parsed {
                grid.set_voxel(cell, mat, occ)?;
            }
            Ok(())
        })?;
        Ok(MultiValue::new())
    }

    fn clear_voxels(
        _lua: &Lua,
        ctx: &WorldRef,
        id: &str,
        args: MultiValue,
    ) -> mlua::Result<MultiValue> {
        ensure_terrain_receiver(ctx, id)?;
        if !args.is_empty() {
            return Err(err("Clear expects no arguments"));
        }
        mutate_grid(ctx, id, false, |grid| {
            grid.clear();
            Ok(())
        })?;
        Ok(MultiValue::new())
    }

    fn count_cells(
        _lua: &Lua,
        ctx: &WorldRef,
        id: &str,
        args: MultiValue,
    ) -> mlua::Result<MultiValue> {
        ensure_terrain_receiver(ctx, id)?;
        if !args.is_empty() {
            return Err(err("CountCells expects no arguments"));
        }
        let count = with_grid(ctx, id, |opt_grid| opt_grid.map_or(0usize, TerrainGrid::len));
        Ok(single_return(Value::Integer(count as i64)))
    }

    fn terrain_workspace_getter(
        lua: &Lua,
        ctx: &WorldRef,
        id: &str,
        key: &str,
    ) -> mlua::Result<Option<Value>> {
        if key != "Terrain" || !world::is_a(ctx, id, "Workspace") {
            return Ok(None);
        }
        let existing = {
            let w = ctx.borrow();
            w.nodes
                .class_ids("Terrain")
                .into_iter()
                .find(|tid| {
                    w.nodes.is_live(tid) && w.nodes.live_parent_str(tid).as_deref() == Some(id)
                })
                .or_else(|| {
                    world::get_property_from_world(&w, id, "Terrain")
                        .ok()
                        .and_then(|v| v.get("$ref").and_then(Json::as_str).map(str::to_owned))
                        .filter(|tid| w.nodes.is_live(tid))
                })
        };
        if let Some(tid) = existing {
            return world::instance(lua, ctx, &tid).map(Some);
        }
        let terrain_id = format!("__terrain__:{id}");
        {
            let mut w = ctx.borrow_mut();
            if !w.nodes.is_live(id) {
                return Err(err("Workspace is destroyed"));
            }
            if !w.nodes.is_live(&terrain_id) {
                let mut props = serde_json::Map::new();
                props.insert("Anchored".into(), json!(true));
                props.insert("CanCollide".into(), json!(true));
                props.insert("CanQuery".into(), json!(true));
                props.insert("CanTouch".into(), json!(true));
                props.insert(
                    "Material".into(),
                    json!({"$enum": {"type": "Material", "name": "Plastic", "value": 256}}),
                );
                let node = world::Node {
                    id: terrain_id.clone(),
                    class_name: "Terrain".into(),
                    name: "Terrain".into(),
                    parent: Some(id.to_owned()),
                    destroyed: false,
                    server_owned: true,
                    received_creation_complete: true,
                    attributes_known: true,
                    collection_tags_known: true,
                    projected: None,
                    data: world::NodeData {
                        properties: props.into(),
                        local_overrides: Default::default(),
                        attributes: serde_json::Map::new().into(),
                        revisions: Default::default(),
                        local_revision: 0,
                        collection_tags: Vec::new(),
                    }
                    .pack(),
                };
                w.nodes.insert(terrain_id.clone(), node);
            }
        }
        world::instance(lua, ctx, &terrain_id).map(Some)
    }

    pub(super) fn install(ctx: &WorldRef) {
        world::register_keyed_getter(ctx, "Terrain", terrain_workspace_getter);
        world::register_keyed_setter(ctx, "Terrain", |_, ctx, id, _, _| {
            if world::is_a(ctx, id, "Workspace") {
                return Err(err("Terrain is read-only"));
            }
            Ok(false)
        });
        for (name, method) in [
            ("WorldToCell", world_to_cell as world::Method),
            ("WorldToCellPreferSolid", world_to_cell_prefer_solid),
            ("WorldToCellPreferEmpty", world_to_cell_prefer_empty),
            ("CellToWorld", cell_to_world),
            ("CellCenterToWorld", cell_center_to_world),
            ("FillBlock", fill_block),
            ("FillBall", fill_ball),
            ("FillCylinder", fill_cylinder),
            ("FillWedge", fill_wedge),
            ("FillRegion", fill_region),
            ("ReplaceMaterial", replace_material),
            ("ReadVoxels", read_voxels),
            ("WriteVoxels", write_voxels),
            ("Clear", clear_voxels),
            ("CountCells", count_cells),
        ] {
            world::register_method(ctx, "Terrain", name, method);
        }
    }
}

#[allow(unused_imports)]
pub(crate) use terrain_voxels::{terrain_has_sparse_voxels, terrain_solid_aabb_near};

pub fn install(_lua: &Lua, ctx: &WorldRef) -> mlua::Result<()> {
    part_queries::install(ctx);
    part_velocity::install(ctx);
    assembly_inertia::install(ctx);
    part_grounded::install(ctx);
    terrain_voxels::install(ctx);
    for root in ["WorldRoot", "Workspace", "WorldModel"] {
        world::register_method(ctx, root, "Raycast", raycast);
        world::register_method(ctx, root, "GetPartBoundsInBox", |lua, ctx, id, args| {
            overlap_query(lua, ctx, id, "GetPartBoundsInBox", args)
        });
        world::register_method(ctx, root, "GetPartBoundsInRadius", |lua, ctx, id, args| {
            overlap_query(lua, ctx, id, "GetPartBoundsInRadius", args)
        });
        for (name, method) in [
            ("FindPartOnRay", find_part_on_ray as world::Method),
            ("findPartOnRay", find_part_on_ray_lower),
            ("FindPartOnRayWithIgnoreList", find_part_on_ray_with_ignore_list),
            ("FindPartOnRayWithWhitelist", find_part_on_ray_with_whitelist),
            ("FindPartOnRayWithWhiteList", find_part_on_ray_with_whitelist),
            ("FindPartsInRegion3", reg_find as world::Method),
            ("findPartsInRegion3", reg_find_lower as world::Method),
            (
                "FindPartsInRegion3WithIgnoreList",
                reg_ignore as world::Method,
            ),
            (
                "FindPartsInRegion3WithWhiteList",
                reg_white as world::Method,
            ),
            ("IsRegion3Empty", reg_empty as world::Method),
            (
                "IsRegion3EmptyWithIgnoreList",
                reg_empty_ignore as world::Method,
            ),
        ] {
            world::register_method(ctx, root, name, method);
        }
    }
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
        "Terrain",
    ] {
        world::register_method(ctx, class, "GetClosestPointOnSurface", closest_point);
        world::register_method(ctx, class, "GetMass", get_mass);
    }
    world::register_keyed_getter(ctx, "Mass", mass_getter);
    world::register_keyed_getter(ctx, "CurrentPhysicalProperties", mass_getter);
    world::register_keyed_setter(ctx, "CurrentPhysicalProperties", |_,ctx,id,_,_| {
        if world::is_a(ctx,id,"BasePart") { return Err(err("CurrentPhysicalProperties is read-only")); }
        Ok(false)
    });
    world::register_keyed_setter(ctx, "CustomPhysicalProperties", |lua,ctx,id,key,value| {
        if !world::is_a(ctx,id,"BasePart") && !world::is_a(ctx,id,"MaterialVariant") { return Ok(false); }
        if !matches!(value,Value::Nil) && !matches!(&value, Value::UserData(ud)
            if ud.is::<crate::engine_physical_properties::PhysicalPropertiesValue>()) {
            return Err(err("CustomPhysicalProperties requires PhysicalProperties or nil"));
        }
        world::set_property(lua,ctx,id,key,values::to_json(lua,&value)?)?;
        Ok(true)
    });
    world::register_keyed_getter(ctx, "CenterOfMass", mass_getter);
    world::register_keyed_getter(ctx, "AssemblyMass", mass_getter);
    world::register_keyed_getter(ctx, "AssemblyCenterOfMass", mass_getter);
    for key in ["Mass", "CenterOfMass", "AssemblyMass", "AssemblyCenterOfMass"] {
        world::register_keyed_setter(ctx, key, |_,ctx,id,key,_| {
            if world::is_a(ctx,id,"BasePart") { return Err(err(format!("{key} is read-only"))); }
            Ok(false)
        });
    }
    world::register_keyed_getter(ctx, "CollisionGroupId", collision_group_id_getter);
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
    ] {
        world::register_method(ctx, class, "CanCollideWith", can_collide_with);
        world::register_method(
            ctx,
            class,
            "GetNoCollisionConstraints",
            no_collision_constraints,
        );
    }
    for root in ["Workspace", "WorldModel"] {
        for (name, method) in [
            ("GetMaxCollisionGroups", g_max as world::Method),
            ("GetRegisteredCollisionGroups", g_registered),
            ("CollisionGroupsAreCollidable", g_collidable),
            ("IsCollisionGroupRegistered", g_is_registered),
            ("RegisterCollisionGroup", g_register),
            ("UnregisterCollisionGroup", g_unregister),
            ("RenameCollisionGroup", g_rename),
            ("CollisionGroupSetCollidable", g_set_collidable),
        ] {
            world::register_method(ctx, root, name, method)
        }
    }
    for (name, method) in [
        ("GetMaxCollisionGroups", g_max as world::Method),
        ("GetCollisionGroups", g_get_groups),
        ("GetCollisionGroupId", g_get_id),
        ("GetCollisionGroupName", g_get_name),
        ("CollisionGroupContainsPart", g_contains),
        ("SetPartCollisionGroup", g_set_part),
        ("CreateCollisionGroup", g_create),
        ("RemoveCollisionGroup", g_remove),
    ] {
        world::register_method(ctx, "PhysicsService", name, method)
    }
    Ok(())
}

#[cfg(test)]
mod spatial_broadphase_tests {
    use super::world::{World, WorldRef};
    use crate::{
        engine_world_projection::ProjectionContext,
        engine_world_view::SharedWorldView,
        rust_host::install_bindings,
    };
    use rove_client_core::{
        schema::{ClassDesc, PropertyDesc, Schema},
        world::WorldStore,
    };
    use serde_json::json;
    use std::{cell::RefCell, collections::HashMap, rc::Rc};

    fn test_schema() -> Schema {
        Schema {
            version: 3,
            flags: 0,
            enums: vec![],
            classes: vec![
                ClassDesc {
                    id: 0,
                    name: "DataModel".into(),
                    properties: vec![],
                    events: vec![],
                    isr_properties: vec![],
                    unknown_u16: 0,
                },
                ClassDesc {
                    id: 1,
                    name: "Workspace".into(),
                    properties: vec![],
                    events: vec![],
                    isr_properties: vec![],
                    unknown_u16: 0,
                },
                ClassDesc {
                    id: 2,
                    name: "Part".into(),
                    properties: vec![0, 1],
                    events: vec![],
                    isr_properties: vec![],
                    unknown_u16: 0,
                },
            ],
            properties: vec![
                PropertyDesc {
                    id: 0,
                    class: 2,
                    name: "CFrame".into(),
                    type_id: 27,
                    enum_id: None,
                    lr_type: None,
                },
                PropertyDesc {
                    id: 1,
                    class: 2,
                    name: "Size".into(),
                    type_id: 22,
                    enum_id: None,
                    lr_type: None,
                },
            ],
            events: vec![],
            strings: vec![String::new()],
            names: vec![],
            lr_types: vec![],
            parent_property_id: 2,
            decoded_bytes: 0,
        }
    }

    #[test]
    fn spatial_queries_cull_shared_parts_without_materializing_nodes() -> mlua::Result<()> {
        let mut nodes = vec![
            json!({"id":"game","class_name":"DataModel","name":"game","parent":null}),
            json!({"id":"ws","class_name":"Workspace","name":"Workspace","parent":"game","properties":{
                "CollisionGroups":"Default^0^1\\Ghost^1^2"
            }}),
            json!({"id":"folder","class_name":"Folder","name":"MapParts","parent":"ws"}),
        ];
        // 2,500 untouched projected parts scattered far from the origin, plus
        // two target parts near x = 8 and x = 14 along +X.
        for i in 0..2500 {
            let x = 200.0 + (i % 50) as f64 * 10.0;
            let z = 200.0 + (i / 50) as f64 * 10.0;
            nodes.push(json!({
                "id": format!("far_{i:04}"),
                "class_name": "Part",
                "name": "FarPart",
                "parent": "folder",
                "properties": {
                    "CFrame": {"position": [x, 0.0, z], "rotation_id": 2},
                    "Size": {"$vector3": [2.0, 2.0, 2.0]},
                    "Material": {"$enum": {"type": "Material", "value": 256}},
                    "CanCollide": true,
                    "CanQuery": true
                }
            }));
        }
        nodes.push(json!({
            "id": "near_a",
            "class_name": "Part",
            "name": "NearA",
            "parent": "folder",
            "properties": {
                "CFrame": {"position": [8.0, 0.0, 0.0], "rotation_id": 2},
                "Size": {"$vector3": [2.0, 4.0, 4.0]},
                "Material": {"$enum": {"type": "Material", "value": 256}},
                "CanCollide": true,
                "CanQuery": true
            }
        }));
        nodes.push(json!({
            "id": "near_b",
            "class_name": "Part",
            "name": "NearB",
            "parent": "folder",
            "properties": {
                "CFrame": {"position": [14.0, 0.0, 0.0], "rotation_id": 2},
                "Size": {"$vector3": [2.0, 4.0, 4.0]},
                "Material": {"$enum": {"type": "Material", "value": 1088}},
                "CanCollide": true,
                "CanQuery": true
            }
        }));

        let store = WorldStore::from_snapshot(&json!({"version":1,"sequence":1,"nodes":nodes})).unwrap();
        let context = ProjectionContext::new(&test_schema(), HashMap::new()).unwrap();
        let view = SharedWorldView::projected(store.view(), context);
        let world: WorldRef = Rc::new(RefCell::new(
            World::from_snapshot(
                &json!({"version":1,"sequence":1,"services":{"Workspace":"ws"},"nodes":[]}),
                Some(&view),
            )
            .unwrap(),
        ));
        let lua = mlua::Lua::new();
        install_bindings(&lua, &world)?;

        let materialized_before = world.borrow().nodes.materialized_count();
        assert!(
            materialized_before < 32,
            "2,500+ shared projected parts must start unmaterialized (got {materialized_before})"
        );

        let ok: bool = lua
            .load(
                r#"
                local r = workspace:Raycast(Vector3.zero, Vector3.new(100, 0, 0))
                assert(r ~= nil and r.Instance.Name == "NearA" and math.abs(r.Distance - 7.0) < 1e-6)

                local b = workspace:Blockcast(CFrame.identity, Vector3.new(2, 2, 2), Vector3.new(100, 0, 0))
                assert(b ~= nil and b.Instance.Name == "NearA" and math.abs(b.Distance - 6.0) < 1e-6)

                local s = workspace:Spherecast(Vector3.zero, 1.0, Vector3.new(100, 0, 0))
                assert(s ~= nil and s.Instance.Name == "NearA" and math.abs(s.Distance - 6.0) < 1e-6)

                local inBox = workspace:GetPartBoundsInBox(CFrame.new(11, 0, 0), Vector3.new(10, 4, 4))
                assert(#inBox == 2)

                local inRad = workspace:GetPartBoundsInRadius(Vector3.new(8, 0, 0), 2.5)
                assert(#inRad == 1 and inRad[1].Name == "NearA")

                local reg = Region3.new(Vector3.new(6, -3, -3), Vector3.new(10, 3, 3))
                assert(#workspace:FindPartsInRegion3(reg) == 1)
                assert(workspace:IsRegion3Empty(reg) == false)
                assert(workspace:IsRegion3Empty(Region3.new(Vector3.new(-50, -50, -50), Vector3.new(-40, -40, -40))) == true)
                return true
            "#,
            )
            .eval()?;
        assert!(ok);

        // Neither the 2,500 culled parts nor the 2 hit projected parts should
        // be permanently expanded into resident Node wrappers!
        assert_eq!(
            world.borrow().nodes.materialized_count(),
            materialized_before,
            "spatial queries must not materialize untouched shared world records"
        );
        Ok(())
    }

    #[test]
    fn large_filter_sets_and_all_five_shapes_preserve_exact_hits() -> mlua::Result<()> {
        let (lua, _world) = super::tests_helper_spatial_world();
        let ok: bool = lua
            .load(
                r#"
                local excluded = {}
                for i = 1, 16 do
                    local decoy = Instance.new("Part", workspace)
                    decoy.Anchored = true
                    decoy.Size = Vector3.new(2, 4, 4)
                    decoy.CFrame = CFrame.new(2 + i * 0.5, 0, 0)
                    table.insert(excluded, decoy)
                end

                -- Test all 5 primitive shapes behind the 16-entry (>8 HashSet) exclusion wall
                local shapes = {
                    Enum.PartType.Ball,
                    Enum.PartType.Block,
                    Enum.PartType.Cylinder,
                    Enum.PartType.Wedge,
                    Enum.PartType.CornerWedge,
                }
                local params = RaycastParams.new()
                params.FilterType = Enum.RaycastFilterType.Exclude
                params.FilterDescendantsInstances = excluded

                local overlapParams = OverlapParams.new()
                overlapParams.FilterType = Enum.RaycastFilterType.Exclude
                overlapParams.FilterDescendantsInstances = excluded

                local probe = Instance.new("Part", workspace)
                probe.Anchored = true
                probe.Size = Vector3.new(2, 2, 2)
                probe.CFrame = CFrame.new(20, 0, 0)
                table.insert(excluded, probe)
                params.FilterDescendantsInstances = excluded
                overlapParams.FilterDescendantsInstances = excluded

                for _, sh in ipairs(shapes) do
                    local target = Instance.new("Part", workspace)
                    target.Anchored = true
                    target.Shape = sh
                    target.Size = Vector3.new(4, 4, 4)
                    target.CFrame = CFrame.new(20, -1, 0) * CFrame.Angles(0, math.pi / 6, 0)

                    local r = workspace:Raycast(Vector3.new(0, -1, 0), Vector3.new(30, 0, 0), params)
                    assert(r ~= nil and r.Instance == target)
                    assert(math.abs(r.Normal.Magnitude - 1.0) < 1e-4)

                    local b = workspace:Blockcast(CFrame.new(0, -1, 0), Vector3.new(1, 1, 1), Vector3.new(30, 0, 0), params)
                    assert(b ~= nil and b.Instance == target)

                    local s = workspace:Spherecast(Vector3.new(0, -1, 0), 0.5, Vector3.new(30, 0, 0), params)
                    assert(s ~= nil and s.Instance == target)

                    probe.CFrame = CFrame.new(20, -1, 0)
                    local parts = workspace:GetPartsInPart(probe, overlapParams)
                    assert(#parts == 1 and parts[1] == target)

                    target:Destroy()
                end
                return true
            "#,
            )
            .eval()?;
        assert!(ok);
        Ok(())
    }
}

#[cfg(test)]
fn tests_helper_spatial_world() -> (mlua::Lua, WorldRef) {
    let snapshot = serde_json::json!({
        "version": 1,
        "sequence": 0,
        "services": {"Workspace": "ws"},
        "nodes": [
            {"id": "game", "class_name": "DataModel", "name": "game", "parent": null},
            {"id": "ws", "class_name": "Workspace", "name": "Workspace", "parent": "game", "server_owned": true, "properties": {}}
        ]
    });
    let world: WorldRef = std::rc::Rc::new(std::cell::RefCell::new(
        world::World::from_snapshot(&snapshot, None).unwrap(),
    ));
    let lua = mlua::Lua::new();
    super::install_bindings(&lua, &world).unwrap();
    (lua, world)
}
