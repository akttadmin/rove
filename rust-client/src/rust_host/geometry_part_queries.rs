//! Occupied-volume queries and generalized part sweeps. No scene-wide mesh
//! cache: retain the source and one candidate, with a shared work budget.
use super::*;
use std::collections::{HashMap, HashSet};

type V3 = [f64; 3];
const CONTACT_EPS: f64 = 1e-8;
const WORK_LIMIT: usize = 1_000_000;
const MAX_SIDE: f64 = 512.0;
const MAX_SWEEP: f64 = 1024.0;

fn charge(work: &mut usize, n: usize) -> mlua::Result<()> {
    *work = work.saturating_add(n);
    if *work > WORK_LIMIT {
        return Err(err("spatial query geometry work limit exceeded"));
    }
    Ok(())
}

pub(super) fn validate_root_in_world(
    world: &world::World,
    root: &str,
    label: &str,
) -> mlua::Result<()> {
    let valid = world.nodes.is_live(root)
        && world.nodes.class_name(root).is_some_and(|c| {
            c == "Workspace"
                || c == "WorldModel"
                || world::class_chain(c)
                    .iter()
                    .any(|base| base == "Workspace" || base == "WorldModel")
        });
    if !valid {
        return Err(err(format!("{label} requires a live WorldRoot")));
    }
    Ok(())
}

pub(super) fn validate_root(ctx: &WorldRef, root: &str, label: &str) -> mlua::Result<()> {
    validate_root_in_world(&ctx.borrow(), root, label)
}

fn source_id(ctx: &WorldRef, value: &Value) -> mlua::Result<String> {
    if !world::instance_belongs_to(value, ctx) {
        return Err(err(
            "query part belongs to another world or is not an Instance",
        ));
    }
    let id = world::instance_id(value).ok_or_else(|| err("BasePart expected"))?;
    let valid = {
        let w = ctx.borrow();
        w.nodes.is_live(&id)
            && w.nodes
                .class_name(&id)
                .is_some_and(|c| !matches!(part_class_info(c), PartClass::NotPart | PartClass::Terrain))
    };
    if !valid {
        return Err(err(
            "query source must be a live BasePart without Terrain geometry",
        ));
    }
    Ok(id)
}

#[derive(Clone, Copy)]
struct Bounds {
    low: V3,
    high: V3,
}
impl Bounds {
    fn from_support(support: impl Fn(V3) -> V3) -> Self {
        let mut result = Self {
            low: [0.; 3],
            high: [0.; 3],
        };
        for axis in 0..3 {
            let mut v = [0.; 3];
            v[axis] = 1.;
            result.high[axis] = support(v)[axis];
            result.low[axis] = support(scale3(v, -1.))[axis];
        }
        result
    }
    #[inline]
    fn to_aabb(self, margin: f64) -> WorldAabb {
        WorldAabb {
            low: [
                self.low[0] - margin,
                self.low[1] - margin,
                self.low[2] - margin,
            ],
            high: [
                self.high[0] + margin,
                self.high[1] + margin,
                self.high[2] + margin,
            ],
        }
    }
    #[inline]
    fn overlaps(self, other: Self, margin: f64) -> bool {
        (0..3)
            .all(|i| self.low[i] <= other.high[i] + margin && other.low[i] <= self.high[i] + margin)
    }
    #[inline]
    fn contains(self, p: V3, margin: f64) -> bool {
        (0..3).all(|i| p[i] >= self.low[i] - margin && p[i] <= self.high[i] + margin)
    }
    #[inline]
    fn swept_to(
        self,
        center: V3,
        direction: V3,
        full_length: f64,
        limit: f64,
        gradient: f64,
        margin: f64,
    ) -> Self {
        let end_scale = if full_length > 0. {
            1. + gradient * (limit / full_length)
        } else {
            1.
        };
        let mut result = self;
        for i in 0..3 {
            let lo = center[i] + direction[i] * limit + (self.low[i] - center[i]) * end_scale;
            let hi = center[i] + direction[i] * limit + (self.high[i] - center[i]) * end_scale;
            result.low[i] = self.low[i].min(lo) - margin;
            result.high[i] = self.high[i].max(hi) + margin;
        }
        result
    }
}

struct Primitive {
    frame: CFrameValue,
    half: V3,
    kind: i64,
}
struct Mesh {
    vertices: Vec<V3>,
    faces: Vec<[usize; 3]>,
    closed: bool,
}
enum Geometry {
    Primitive(Primitive),
    Mesh(Mesh),
}
struct Body {
    geometry: Geometry,
    center: V3,
    bounds: Bounds,
}

#[derive(Clone, Copy)]
enum Piece<'a> {
    Primitive(&'a Primitive),
    Triangle([V3; 3]),
}
impl Piece<'_> {
    fn support(self, axis: V3) -> V3 {
        match self {
            Self::Primitive(p) => primitive_world_support(&p.frame, p.half, p.kind, axis),
            Self::Triangle(v) => *v
                .iter()
                .max_by(|a, b| dot3(**a, axis).total_cmp(&dot3(**b, axis)))
                .unwrap(),
        }
    }
    fn bounds(self) -> Bounds {
        Bounds::from_support(|v| self.support(v))
    }
}

fn finite_frame(value: &Json) -> mlua::Result<CFrameValue> {
    let frame = read_frame(value)?;
    if frame.position.iter().any(|v| v.abs() > f32::MAX as f64) {
        return Err(err(
            "spatial query CFrame must fit finite Vector3 coordinates",
        ));
    }
    Ok(frame)
}

pub(super) fn finite_cframe_arg(lua: &Lua, value: &Value) -> mlua::Result<CFrameValue> {
    let Value::UserData(ud) = value else {
        return Err(err("CFrame expected"));
    };
    let Ok(cf) = ud.borrow::<CFrameValue>() else {
        return Err(err("CFrame expected"));
    };
    if cf.rotation_known {
        if !cf.position.iter().all(|v| v.is_finite()) {
            return Err(err("ray query needs a rigid part rotation"));
        }
        validate_rotation(&cf.rotation)?;
        if cf.position.iter().any(|v| v.abs() > f32::MAX as f64) {
            return Err(err(
                "spatial query CFrame must fit finite Vector3 coordinates",
            ));
        }
        return Ok(CFrameValue::new(cf.position, cf.rotation));
    }
    drop(cf);
    finite_frame(&values::to_json(lua, value)?)
}

impl Body {
    fn primitive(frame: CFrameValue, half: V3, kind: i64) -> Self {
        let center = frame.position;
        let is_id = frame.rotation == IDENTITY_ROT;
        let primitive = Primitive { frame, half, kind };
        let bounds = if kind == 1 || (kind == 0 && is_id) {
            let ext = obb_world_extents(&primitive.frame.rotation, half, is_id);
            Bounds {
                low: sub3(center, ext),
                high: add3(center, ext),
            }
        } else {
            Piece::Primitive(&primitive).bounds()
        };
        Self {
            center,
            bounds,
            geometry: Geometry::Primitive(primitive),
        }
    }
    #[inline]
    fn from_part_pose(pose: PartPose) -> Self {
        let center = pose.pos;
        let half = pose.half();
        let primitive = Primitive {
            frame: pose.cframe(),
            half,
            kind: pose.shape,
        };
        let bounds = if pose.shape == 1 || (pose.shape == 0 && pose.is_identity) {
            Bounds {
                low: sub3(center, pose.ext),
                high: add3(center, pose.ext),
            }
        } else {
            Piece::Primitive(&primitive).bounds()
        };
        Self {
            center,
            bounds,
            geometry: Geometry::Primitive(primitive),
        }
    }
    fn load(
        ctx: &WorldRef,
        id: &str,
        pose: Option<CFrameValue>,
        size: Option<V3>,
        work: &mut usize,
    ) -> mlua::Result<Self> {
        charge(work, 1)?;
        let frame = finite_frame(&world::get_property(ctx, id, "CFrame")?)?;
        let original_size = point(&world::get_property(ctx, id, "Size")?)?;
        let actual_frame = pose.unwrap_or_else(|| frame.clone());
        let actual_size = size.unwrap_or(original_size);
        if world::is_a(ctx, id, "TriangleMeshPart") {
            let data = world::get_property(ctx, id, "CollisionGeometry")
                .map_err(|_| err("decoded collision geometry is unavailable for this mesh"))?;
            if data.get("kind").and_then(Json::as_str) != Some("triangle_mesh") {
                return Err(err(
                    "spatial query requires decoded triangle_mesh collision geometry",
                ));
            }
            let raw = data
                .get("vertices")
                .and_then(Json::as_array)
                .filter(|v| !v.is_empty() && v.len() <= 65_536)
                .ok_or_else(|| err("decoded collision mesh vertex count is invalid"))?;
            charge(work, raw.len())?;
            let mut body = Self::mesh(
                mesh_world_points(ctx, id, raw)?,
                &data,
                actual_frame.position,
                work,
            )?;
            let Geometry::Mesh(mesh) = &mut body.geometry else {
                unreachable!()
            };
            for p in &mut mesh.vertices {
                let mut local = mul_t(frame.rotation, sub3(*p, frame.position));
                for i in 0..3 {
                    local[i] *= actual_size[i] / original_size[i];
                }
                *p = add3(
                    actual_frame.position,
                    [
                        dot3(
                            [
                                actual_frame.rotation[0],
                                actual_frame.rotation[1],
                                actual_frame.rotation[2],
                            ],
                            local,
                        ),
                        dot3(
                            [
                                actual_frame.rotation[3],
                                actual_frame.rotation[4],
                                actual_frame.rotation[5],
                            ],
                            local,
                        ),
                        dot3(
                            [
                                actual_frame.rotation[6],
                                actual_frame.rotation[7],
                                actual_frame.rotation[8],
                            ],
                            local,
                        ),
                    ],
                );
                if p.iter()
                    .any(|n| !n.is_finite() || n.abs() > f32::MAX as f64)
                {
                    return Err(err("mesh override exceeds finite Vector3 coordinates"));
                }
            }
            // Overrides may flatten a valid mesh to a plane, line or point.
            // Validate the receipt before transforming it, then retain these
            // collapsed convex pieces without pretending they enclose volume.
            if actual_size.contains(&0.) {
                mesh.closed = false;
            }
            body.bounds = vertex_bounds(&mesh.vertices);
            Ok(body)
        } else {
            let class = ctx
                .borrow()
                .nodes
                .class_name(id)
                .map(str::to_owned)
                .unwrap_or_default();
            let kind = match class.as_str() {
                "Part" => match world::get_property(ctx, id, "Shape") {
                    Ok(shape) => shape
                        .get("$enum")
                        .and_then(|v| v.get("value"))
                        .or_else(|| Some(&shape))
                        .and_then(Json::as_i64)
                        .ok_or_else(|| err("part Shape is unavailable"))?,
                    Err(_) => 1,
                },
                "WedgePart" => 3,
                "CornerWedgePart" => 4,
                "Seat" | "VehicleSeat" | "SpawnLocation" | "TrussPart" => 1,
                _ => {
                    return Err(err(format!(
                        "collision geometry is unavailable for {class}"
                    )))
                }
            };
            if !(0..=4).contains(&kind) {
                return Err(err("unsupported primitive Shape"));
            }
            Ok(Self::primitive(
                actual_frame,
                scale3(actual_size, 0.5),
                kind,
            ))
        }
    }
    fn mesh(vertices: Vec<V3>, data: &Json, center: V3, work: &mut usize) -> mlua::Result<Self> {
        let raw = data
            .get("triangles")
            .and_then(Json::as_array)
            .filter(|v| !v.is_empty() && v.len() <= 131_072)
            .ok_or_else(|| err("decoded collision mesh triangle count is invalid"))?;
        charge(work, raw.len() * 3)?;
        let key = |v: V3| v.map(|x| if x == 0. { 0 } else { x.to_bits() });
        let mut edges: HashMap<([u64; 3], [u64; 3]), usize> = HashMap::new();
        let mut faces = Vec::with_capacity(raw.len());
        let mut used = vec![false; vertices.len()];
        for face in raw {
            let ids = face
                .as_array()
                .filter(|v| v.len() == 3)
                .ok_or_else(|| err("collision triangle requires three indices"))?;
            let mut indices = [0; 3];
            for i in 0..3 {
                indices[i] = ids[i]
                    .as_u64()
                    .filter(|v| *v < vertices.len() as u64)
                    .ok_or_else(|| err("collision triangle index out of range"))?
                    as usize;
                used[indices[i]] = true;
            }
            let a = sub3(vertices[indices[1]], vertices[indices[0]]);
            let b = sub3(vertices[indices[2]], vertices[indices[0]]);
            if length3(cross(a, b)) <= 1e-12 {
                return Err(err("decoded mesh has a degenerate triangle"));
            }
            for i in 0..3 {
                let a = key(vertices[indices[i]]);
                let b = key(vertices[indices[(i + 1) % 3]]);
                *edges
                    .entry(if a < b { (a, b) } else { (b, a) })
                    .or_default() += 1;
            }
            faces.push(indices);
        }
        let closed = edges.values().all(|n| *n == 2);
        // Unreferenced vertices do not occupy space or establish containment.
        let mut remap = vec![0; vertices.len()];
        let mut next_index = 0;
        let vertices: Vec<_> = vertices
            .into_iter()
            .enumerate()
            .filter_map(|(i, p)| {
                if !used[i] {
                    return None;
                }
                remap[i] = next_index;
                next_index += 1;
                Some(p)
            })
            .collect();
        for face in &mut faces {
            *face = face.map(|i| remap[i]);
        }
        let bounds = vertex_bounds(&vertices);
        Ok(Self {
            center,
            bounds,
            geometry: Geometry::Mesh(Mesh {
                vertices,
                faces,
                closed,
            }),
        })
    }
    fn piece_count(&self) -> usize {
        match &self.geometry {
            Geometry::Primitive(_) => 1,
            Geometry::Mesh(m) => m.faces.len(),
        }
    }
    fn piece(&self, index: usize) -> Piece<'_> {
        match &self.geometry {
            Geometry::Primitive(p) => Piece::Primitive(p),
            Geometry::Mesh(m) => Piece::Triangle(m.faces[index].map(|i| m.vertices[i])),
        }
    }
    fn contains(&self, p: V3, work: &mut usize) -> mlua::Result<bool> {
        if !self.bounds.contains(p, CONTACT_EPS) {
            return Ok(false);
        }
        match &self.geometry {
            Geometry::Primitive(_) => {
                let witness = cast_distance(
                    |axis| CastVertex {
                        delta: sub3(p, self.piece(0).support(scale3(axis, -1.))),
                        target: p,
                    },
                    work,
                )?;
                Ok(witness.distance <= CONTACT_EPS)
            }
            Geometry::Mesh(m) if m.closed => {
                // Odd/even containment preserves cavities and disconnected
                // shells. Three directions avoid an edge-aligned parity ray.
                let mut inside = 0;
                for axis in [[1., 0.371, 0.529], [0.193, 1., 0.617], [0.419, 0.283, 1.]] {
                    let mut hits = Vec::new();
                    charge(work, m.faces.len())?;
                    for face in &m.faces {
                        if let Some((t, _)) = ray_triangle(
                            p,
                            axis,
                            m.vertices[face[0]],
                            m.vertices[face[1]],
                            m.vertices[face[2]],
                            f64::MAX,
                        ) {
                            if t <= CONTACT_EPS {
                                return Ok(true);
                            }
                            hits.push(t);
                        }
                    }
                    hits.sort_by(f64::total_cmp);
                    hits.dedup_by(|a, b| (*a - *b).abs() <= 1e-9 * a.abs().max(b.abs()).max(1.));
                    inside += usize::from(hits.len() % 2 == 1);
                }
                Ok(inside >= 2)
            }
            Geometry::Mesh(_) => Ok(false), // Open receipts describe surfaces.
        }
    }
}

fn cross(a: V3, b: V3) -> V3 {
    [
        a[1] * b[2] - a[2] * b[1],
        a[2] * b[0] - a[0] * b[2],
        a[0] * b[1] - a[1] * b[0],
    ]
}

fn vertex_bounds(vertices: &[V3]) -> Bounds {
    let mut bounds = Bounds {
        low: [f64::INFINITY; 3],
        high: [f64::NEG_INFINITY; 3],
    };
    for p in vertices {
        for i in 0..3 {
            bounds.low[i] = bounds.low[i].min(p[i]);
            bounds.high[i] = bounds.high[i].max(p[i]);
        }
    }
    bounds
}

fn sphere_core(piece: Piece<'_>) -> Option<(V3, f64)> {
    match piece {
        Piece::Primitive(p)
            if p.kind == 0
                && (p.half[0] - p.half[1]).abs() <= 1e-12
                && (p.half[1] - p.half[2]).abs() <= 1e-12 =>
        {
            Some((p.frame.position, p.half[0]))
        }
        _ => None,
    }
}

fn piece_distance(ap: Piece<'_>, bp: Piece<'_>, work: &mut usize) -> mlua::Result<f64> {
    let sa = sphere_core(ap);
    let sb = sphere_core(bp);
    let r_sum = sa.map_or(0., |(_, r)| r) + sb.map_or(0., |(_, r)| r);
    let nearest = cast_distance(
        |axis| {
            let moving = sa.map_or_else(|| ap.support(axis), |(c, _)| c);
            let target = sb.map_or_else(|| bp.support(scale3(axis, -1.)), |(c, _)| c);
            CastVertex {
                delta: sub3(moving, target),
                target,
            }
        },
        work,
    )?;
    Ok((nearest.distance - r_sum).max(0.))
}

fn overlap(a: &Body, b: &Body, tolerance: f64, work: &mut usize) -> mlua::Result<bool> {
    if !a.bounds.overlaps(b.bounds, tolerance + CONTACT_EPS) {
        return Ok(false);
    }
    for i in 0..a.piece_count() {
        let ap = a.piece(i);
        let ab = ap.bounds();
        for j in 0..b.piece_count() {
            charge(work, 1)?;
            let bp = b.piece(j);
            if !ab.overlaps(bp.bounds(), tolerance + CONTACT_EPS) {
                continue;
            }
            if piece_distance(ap, bp, work)? <= tolerance + CONTACT_EPS {
                return Ok(true);
            }
        }
    }
    // Intersecting surfaces miss the case where a closed mesh completely contains
    // the other body inside its shell without any triangle intersection.
    for (source, target) in [(a, b), (b, a)] {
        if !matches!(&target.geometry, Geometry::Mesh(m) if m.closed) {
            continue;
        }
        match &source.geometry {
            Geometry::Primitive(_) => {
                if target.contains(source.center, work)? {
                    return Ok(true);
                }
            }
            Geometry::Mesh(m) => {
                for p in &m.vertices {
                    charge(work, 1)?;
                    if target.contains(*p, work)? {
                        return Ok(true);
                    }
                }
            }
        }
    }
    Ok(false)
}

#[derive(Clone, Copy)]
struct Motion {
    direction: V3,
    length: f64,
    gradient: f64,
    margin: f64,
    center: V3,
}
impl Motion {
    fn core_support(self, piece: Piece<'_>, is_sphere: bool, axis: V3, travel: f64) -> V3 {
        let translated = add3(self.center, scale3(self.direction, travel));
        if is_sphere {
            return translated;
        }
        let radial = sub3(piece.support(axis), self.center);
        add3(
            translated,
            scale3(radial, 1. + self.gradient * travel / self.length),
        )
    }
}

fn sweep_pair(
    moving: Piece<'_>,
    target: Piece<'_>,
    motion: Motion,
    limit: f64,
    work: &mut usize,
) -> mlua::Result<Option<ConvexHit>> {
    let moving_sphere = sphere_core(moving);
    let target_sphere = sphere_core(target);
    let is_moving_sphere = moving_sphere.is_some();
    let mr0 = moving_sphere.map_or(0., |(_, r)| r);
    let tr = target_sphere.map_or(0., |(_, r)| r);
    let dr_move = mr0 * motion.gradient / motion.length;
    let (mut travel, mut previous) = (0., [0.; 3]);
    for _ in 0..128 {
        let r_move = mr0 * (1. + motion.gradient * travel / motion.length) + motion.margin;
        let r_sum = r_move + tr;
        let support = |axis| {
            let target_pt =
                target_sphere.map_or_else(|| target.support(scale3(axis, -1.)), |(c, _)| c);
            CastVertex {
                delta: sub3(
                    motion.core_support(moving, is_moving_sphere, axis, travel),
                    target_pt,
                ),
                target: target_pt,
            }
        };
        let closest = cast_distance(support, work)?;
        if closest.distance <= r_sum + CONTACT_EPS {
            let normal = if r_sum > 0. && closest.distance > 1e-12 {
                scale3(closest.delta, 1. / closest.distance)
            } else {
                previous
            };
            let point = if tr > 0. {
                add3(closest.target, scale3(normal, tr))
            } else {
                closest.target
            };
            return Ok(Some(ConvexHit {
                distance: travel,
                point,
                normal,
            }));
        }
        let normal = scale3(closest.delta, 1. / closest.distance);
        let core_radial = if is_moving_sphere {
            [0.; 3]
        } else {
            sub3(moving.support(scale3(normal, -1.)), motion.center)
        };
        let closing = -dot3(
            normal,
            add3(
                motion.direction,
                scale3(core_radial, motion.gradient / motion.length),
            ),
        ) + dr_move;
        if closing <= 0. {
            return Ok(None);
        }
        let core_gap = dot3(support(scale3(normal, -1.)).delta, normal);
        let gap = core_gap - r_sum;
        if travel == limit {
            return Ok(None);
        }
        let next = travel + gap / closing;
        if next - limit > 1e-10 * limit.max(1.) {
            return Ok(None);
        }
        if next <= travel {
            return Err(err("shape sweep could not advance"));
        }
        travel = next.min(limit);
        previous = normal;
    }
    Err(err("shape sweep did not converge"))
}

fn sweep(
    a: &Body,
    b: &Body,
    motion: Motion,
    limit: f64,
    work: &mut usize,
) -> mlua::Result<Option<ConvexHit>> {
    if !a
        .bounds
        .swept_to(
            motion.center,
            motion.direction,
            motion.length,
            limit,
            motion.gradient,
            motion.margin,
        )
        .overlaps(b.bounds, CONTACT_EPS)
    {
        return Ok(None);
    }
    // Ignore the whole initially intersecting part, including later faces of
    // a concave mesh. Otherwise casting out of a hollow part reports its exit.
    if overlap(a, b, motion.margin, work)? {
        return Ok(None);
    }
    let mut best: Option<ConvexHit> = None;
    for i in 0..a.piece_count() {
        let ap = a.piece(i);
        let cur_limit = best.as_ref().map_or(limit, |h| h.distance);
        let swept = ap.bounds().swept_to(
            motion.center,
            motion.direction,
            motion.length,
            cur_limit,
            motion.gradient,
            motion.margin,
        );
        for j in 0..b.piece_count() {
            charge(work, 1)?;
            let bp = b.piece(j);
            if !swept.overlaps(bp.bounds(), CONTACT_EPS) {
                continue;
            }
            if let Some(hit) = sweep_pair(
                ap,
                bp,
                motion,
                best.as_ref().map_or(limit, |h| h.distance),
                work,
            )? {
                if hit.distance > 0. && best.as_ref().is_none_or(|h| hit.distance < h.distance) {
                    best = Some(hit)
                }
            }
        }
    }
    Ok(best)
}

fn params(
    ctx: &WorldRef,
    value: Option<&Value>,
    want_overlap: bool,
) -> mlua::Result<(Filter, usize, f64)> {
    let Some(value) = value.filter(|v| !matches!(v, Value::Nil)) else {
        return Ok((Filter::default(), 0, 0.));
    };
    let name = if want_overlap {
        "OverlapParams"
    } else {
        "RaycastParams"
    };
    let config = misc_values::query_config(value).ok_or_else(|| err(format!("{name} expected")))?;
    if config.overlap != want_overlap {
        return Err(err(format!("{name} expected")));
    }
    if !misc_values::query_params_belongs_to(value, ctx) {
        return Err(err(format!("{name} belongs to another world")));
    }
    Ok((
        query_filter(&config),
        config.max_parts as usize,
        config.tolerance,
    ))
}

fn get_parts(lua: &Lua, ctx: &WorldRef, root: &str, args: MultiValue) -> mlua::Result<MultiValue> {
    let arg_len = args.len();
    if !(1..=2).contains(&arg_len) {
        return Err(err(
            "GetPartsInPart expects a BasePart and optional OverlapParams",
        ));
    }
    let mut iter = args.into_iter();
    let arg0 = iter.next().unwrap();
    let arg1 = iter.next();

    validate_root(ctx, root, "spatial query")?;
    let id = source_id(ctx, &arg0)?;
    {
        let w = ctx.borrow();
        let mut root_memo = HashMap::new();
        root_memo.insert(root.to_owned(), true);
        if !in_root_fast(&w, &id, root, &mut root_memo, &mut 0)? {
            return Err(err(
                "GetPartsInPart source must belong to the queried WorldRoot",
            ));
        }
    }
    let (filter, max_parts, tolerance) = params(ctx, arg1.as_ref(), true)?;
    let mut work = 0;
    let source = Body::load(ctx, &id, None, None, &mut work)?;
    let query_aabb = source.bounds.to_aabb(tolerance + CONTACT_EPS);

    let out: Vec<String> = {
        let world = ctx.borrow();
        if world.nodes.len() > MAX_CANDIDATES {
            return Err(err("ray query geometry work limit exceeded"));
        }
        let groups = if filter.brute_force {
            None
        } else {
            Some(group_table_in_world(&world, root)?)
        };
        let cf = CompiledFilter::new(&filter, groups.as_ref())?;
        if cf.impossible {
            Vec::new()
        } else {
            let check_default_group = cf.needs_default_group_check;
            let force_fallback_for_group = cf.blocks_fast_cull();
            let mut membership = HashMap::new();
            membership.insert(root.to_owned(), true);
            let mut root_work = 0usize;
            let mut matched: Vec<&str> = Vec::new();

            for candidate in world.nodes.ids() {
                if candidate == root || candidate == id || !world.nodes.is_live(candidate) {
                    continue;
                }
                let Some(class_name) = world.nodes.class_name(candidate) else {
                    continue;
                };
                let part_class = part_class_info(class_name);
                if matches!(part_class, PartClass::NotPart | PartClass::Terrain) {
                    continue;
                }
                let cull = if force_fallback_for_group {
                    FastCull::Fallback
                } else {
                    fast_cull_part(
                        &world,
                        candidate,
                        class_name,
                        part_class,
                        query_aabb,
                        ShapeMode::Strict,
                        false,
                        false,
                        true,
                        check_default_group,
                    )
                };
                match cull {
                    FastCull::Culled => continue,
                    FastCull::Candidate(pose) => {
                        if !in_root_fast(&world, candidate, root, &mut membership, &mut root_work)?
                            || !filtered_in_world(&world, candidate, class_name, &cf)?
                        {
                            continue;
                        }
                        charge(&mut work, 1)?;
                        let target = Body::from_part_pose(pose);
                        if overlap(&source, &target, tolerance, &mut work)? {
                            matched.push(candidate);
                        }
                    }
                    FastCull::Fallback => {
                        if !in_root_fast(&world, candidate, root, &mut membership, &mut root_work)?
                            || !filtered_in_world(&world, candidate, class_name, &cf)?
                        {
                            continue;
                        }
                        let target = Body::load(ctx, candidate, None, None, &mut work)?;
                        if overlap(&source, &target, tolerance, &mut work)? {
                            matched.push(candidate);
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

    let table = lua.create_table_with_capacity(out.len(), 0)?;
    for (index, id) in out.into_iter().enumerate() {
        table.raw_set(index + 1, world::instance(lua, ctx, &id)?)?;
    }
    Ok(single_return(Value::Table(table)))
}

const DEFAULT_OVERLAP_IGNORED: f64 = 1e-4;
const MAX_TOUCH_PARTS: usize = 4096;

fn are_parts_touching_others(
    _lua: &Lua,
    ctx: &WorldRef,
    root: &str,
    args: MultiValue,
) -> mlua::Result<MultiValue> {
    let args: Vec<_> = args.into_iter().collect();
    if !(1..=2).contains(&args.len()) {
        return Err(err(
            "ArePartsTouchingOthers expects an array of Instances and optional overlapIgnored",
        ));
    }
    validate_root(ctx, root, "ArePartsTouchingOthers")?;
    let Value::Table(table) = &args[0] else {
        return Err(err("ArePartsTouchingOthers requires an array of Instances"));
    };
    let overlap_ignored = match args.get(1) {
        None | Some(Value::Nil) => DEFAULT_OVERLAP_IGNORED,
        Some(Value::Number(n)) => *n,
        Some(Value::Integer(n)) => *n as f64,
        Some(_) => return Err(err("overlapIgnored requires a number")),
    };
    if !overlap_ignored.is_finite() || overlap_ignored < 0. {
        return Err(err("overlapIgnored must be finite and non-negative"));
    }

    let len = table.raw_len();
    if len > MAX_TOUCH_PARTS {
        return Err(err("ArePartsTouchingOthers partList exceeds 4096 entries"));
    }
    let mut pair_count = 0usize;
    for pair in table.clone().pairs::<Value, Value>() {
        let (key, _) = pair?;
        pair_count += 1;
        let index = match key {
            Value::Integer(v) => v as f64,
            Value::Number(v) => v,
            _ => return Err(err("ArePartsTouchingOthers requires a dense array of Instances")),
        };
        if pair_count > MAX_TOUCH_PARTS
            || !index.is_finite()
            || index.fract() != 0.
            || index < 1.
            || index > len as f64
        {
            return Err(err("ArePartsTouchingOthers requires a dense array of Instances"));
        }
    }
    if pair_count != len {
        return Err(err("ArePartsTouchingOthers partList cannot contain holes"));
    }

    let mut work = 0usize;
    let mut membership = HashMap::new();
    membership.insert(root.to_owned(), true);
    let mut part_set = HashSet::with_capacity(len);
    let mut source_ids = Vec::new();
    for i in 1..=len {
        let item: Value = table.raw_get(i)?;
        if !world::instance_belongs_to(&item, ctx) {
            return Err(err(
                "ArePartsTouchingOthers requires Instances belonging to this world",
            ));
        }
        let id = world::instance_id(&item)
            .ok_or_else(|| err("ArePartsTouchingOthers requires Instances"))?;
        if !part_set.insert(id.clone()) {
            continue;
        }
        let valid_part = {
            let w = ctx.borrow();
            w.nodes.is_live(&id)
                && w.nodes
                    .class_name(&id)
                    .is_some_and(|c| !matches!(part_class_info(c), PartClass::NotPart | PartClass::Terrain))
                && in_root_fast(&w, &id, root, &mut membership, &mut work)?
        };
        if valid_part {
            source_ids.push(id);
        }
    }
    if source_ids.is_empty() {
        return Ok(single_return(Value::Boolean(false)));
    }

    let mut union_low = [f64::INFINITY; 3];
    let mut union_high = [f64::NEG_INFINITY; 3];
    let mut sources = Vec::with_capacity(source_ids.len());
    for id in &source_ids {
        let orig_size = point(&world::get_property(ctx, id, "Size")?)?;
        let unshrunk = Body::load(ctx, id, None, None, &mut work)?;
        for k in 0..3 {
            union_low[k] = union_low[k].min(unshrunk.bounds.low[k]);
            union_high[k] = union_high[k].max(unshrunk.bounds.high[k]);
        }
        let default_shrunk = if overlap_ignored > 0.
            && orig_size.iter().all(|s| *s > overlap_ignored)
        {
            let shrunk = orig_size.map(|s| (s - overlap_ignored).max(0.));
            Some(Body::load(ctx, id, None, Some(shrunk), &mut work)?)
        } else {
            None
        };
        sources.push((id.as_str(), orig_size, unshrunk, default_shrunk));
    }
    let pad = if overlap_ignored > 0. { 0. } else { CONTACT_EPS };
    let union_aabb = WorldAabb {
        low: [union_low[0] - pad, union_low[1] - pad, union_low[2] - pad],
        high: [
            union_high[0] + pad,
            union_high[1] + pad,
            union_high[2] + pad,
        ],
    };

    let world = ctx.borrow();
    if world.nodes.len() > MAX_CANDIDATES {
        return Err(err("ray query geometry work limit exceeded"));
    }
    let mut root_work = 0usize;
    for candidate in world.nodes.ids() {
        if candidate == root || part_set.contains(candidate) || !world.nodes.is_live(candidate) {
            continue;
        }
        let Some(class_name) = world.nodes.class_name(candidate) else {
            continue;
        };
        let part_class = part_class_info(class_name);
        if matches!(part_class, PartClass::NotPart | PartClass::Terrain) {
            continue;
        }
        let cull = fast_cull_part(
            &world,
            candidate,
            class_name,
            part_class,
            union_aabb,
            ShapeMode::Strict,
            false,
            false,
            true,
            false,
        );
        let (cand_size, cand_unshrunk) = match cull {
            FastCull::Culled => continue,
            FastCull::Candidate(pose) => {
                if !in_root_fast(&world, candidate, root, &mut membership, &mut root_work)? {
                    continue;
                }
                charge(&mut work, 1)?;
                (pose.size, Body::from_part_pose(pose))
            }
            FastCull::Fallback => {
                if !in_root_fast(&world, candidate, root, &mut membership, &mut root_work)? {
                    continue;
                }
                let s = point(&world::get_property_from_world(&world, candidate, "Size")?)?;
                let b = Body::load(ctx, candidate, None, None, &mut work)?;
                (s, b)
            }
        };
        let mut cand_default_shrunk: Option<Body> = None;

        for (_, src_size, src_unshrunk, src_default_shrunk) in &sources {
            // Along any world axis k, if the minimum translation separating the
            // two unshrunk AABBs is <= overlap_ignored (or < -CONTACT_EPS when
            // overlap_ignored == 0), they cannot penetrate past tolerance.
            let mut min_axis_penetration = f64::INFINITY;
            for k in 0..3 {
                let d1 = cand_unshrunk.bounds.high[k] - src_unshrunk.bounds.low[k];
                let d2 = src_unshrunk.bounds.high[k] - cand_unshrunk.bounds.low[k];
                min_axis_penetration = min_axis_penetration.min(d1.min(d2));
            }
            if overlap_ignored > 0. {
                if min_axis_penetration <= overlap_ignored {
                    continue;
                }
            } else if min_axis_penetration < -CONTACT_EPS {
                continue;
            }

            if overlap_ignored == 0. {
                if overlap(src_unshrunk, &cand_unshrunk, 0., &mut work)? {
                    return Ok(single_return(Value::Boolean(true)));
                }
                continue;
            }

            if let Some(src_shrunk) = src_default_shrunk {
                if cand_size.iter().all(|s| *s > overlap_ignored) {
                    if cand_default_shrunk.is_none() {
                        let shrunk = cand_size.map(|s| (s - overlap_ignored).max(0.));
                        cand_default_shrunk =
                            Some(Body::load(ctx, candidate, None, Some(shrunk), &mut work)?);
                    }
                    let tgt_shrunk = cand_default_shrunk.as_ref().unwrap();
                    if overlap_beyond(
                        src_unshrunk,
                        &cand_unshrunk,
                        src_shrunk,
                        tgt_shrunk,
                        overlap_ignored,
                        &mut work,
                    )? {
                        return Ok(single_return(Value::Boolean(true)));
                    }
                    continue;
                }
            }

            // One or both parts have an axis <= overlap_ignored: redistribute
            // the total shrink budget of 2 * overlap_ignored on sizes (= overlap_ignored
            // on half-extents) across both parts before testing overlap.
            let mut size_a = *src_size;
            let mut size_b = cand_size;
            for i in 0..3 {
                let take_a = size_a[i].min(overlap_ignored);
                let take_b = size_b[i].min(2. * overlap_ignored - take_a);
                let rem = (2. * overlap_ignored - take_a - take_b).max(0.);
                let extra_a = (size_a[i] - take_a).min(rem);
                size_a[i] = (size_a[i] - take_a - extra_a).max(0.);
                size_b[i] = (size_b[i] - take_b).max(0.);
            }
            let body_a = Body::load(
                ctx,
                src_ids_for(src_unshrunk, &sources),
                None,
                Some(size_a),
                &mut work,
            )?;
            let body_b = Body::load(ctx, candidate, None, Some(size_b), &mut work)?;
            if overlap_beyond(
                src_unshrunk,
                &cand_unshrunk,
                &body_a,
                &body_b,
                overlap_ignored,
                &mut work,
            )? {
                return Ok(single_return(Value::Boolean(true)));
            }
        }
    }
    Ok(single_return(Value::Boolean(false)))
}

fn piece_normals(piece: Piece<'_>) -> ([V3; 5], usize) {
    let to_world = |rot: [f64; 9], local: V3| -> Option<V3> {
        let w = [
            rot[0] * local[0] + rot[1] * local[1] + rot[2] * local[2],
            rot[3] * local[0] + rot[4] * local[1] + rot[5] * local[2],
            rot[6] * local[0] + rot[7] * local[1] + rot[8] * local[2],
        ];
        let len = length3(w);
        (len > 1e-12).then(|| scale3(w, 1. / len))
    };
    let mut out = [[0.; 3]; 5];
    let mut count = 0usize;
    match piece {
        Piece::Primitive(p) => {
            for axis in axes(&p.frame) {
                let len = length3(axis);
                if len > 1e-12 {
                    out[count] = scale3(axis, 1. / len);
                    count += 1;
                }
            }
            if p.kind == 3 && p.half[1] > 1e-9 && p.half[2] > 1e-9 {
                if let Some(n) = to_world(p.frame.rotation, [0., 1. / p.half[1], -1. / p.half[2]]) {
                    out[count] = n;
                    count += 1;
                }
            } else if p.kind == 4 && p.half[0] > 1e-9 && p.half[1] > 1e-9 && p.half[2] > 1e-9 {
                if let Some(n) = to_world(p.frame.rotation, [-1. / p.half[0], 1. / p.half[1], 0.]) {
                    out[count] = n;
                    count += 1;
                }
                if let Some(n) = to_world(p.frame.rotation, [0., 1. / p.half[1], 1. / p.half[2]]) {
                    out[count] = n;
                    count += 1;
                }
            }
        }
        Piece::Triangle(v) => {
            let n = cross(sub3(v[1], v[0]), sub3(v[2], v[0]));
            let len = length3(n);
            if len > 1e-12 {
                out[count] = scale3(n, 1. / len);
                count += 1;
            }
        }
    }
    (out, count)
}

fn separated_within(ap: Piece<'_>, bp: Piece<'_>, limit: f64) -> bool {
    let check = |u: V3| {
        dot3(u, sub3(ap.support(u), bp.support(scale3(u, -1.)))) <= limit + CONTACT_EPS
    };
    let (na, ca) = piece_normals(ap);
    let (nb, cb) = piece_normals(bp);
    for &n in na[..ca].iter().chain(&nb[..cb]) {
        if check(n) || check(scale3(n, -1.)) {
            return true;
        }
    }
    false
}

fn overlap_beyond(
    unshrunk_a: &Body,
    unshrunk_b: &Body,
    shrunk_a: &Body,
    shrunk_b: &Body,
    overlap_ignored: f64,
    work: &mut usize,
) -> mlua::Result<bool> {
    if !shrunk_a.bounds.overlaps(shrunk_b.bounds, CONTACT_EPS) {
        return Ok(false);
    }
    for i in 0..shrunk_a.piece_count() {
        let sap = shrunk_a.piece(i);
        let sab = sap.bounds();
        for j in 0..shrunk_b.piece_count() {
            charge(work, 1)?;
            let sbp = shrunk_b.piece(j);
            if !sab.overlaps(sbp.bounds(), CONTACT_EPS) {
                continue;
            }
            if piece_distance(sap, sbp, work)? <= CONTACT_EPS
                && !separated_within(unshrunk_a.piece(i), unshrunk_b.piece(j), overlap_ignored)
            {
                return Ok(true);
            }
        }
    }
    for (source, target) in [(shrunk_a, shrunk_b), (shrunk_b, shrunk_a)] {
        if !matches!(&target.geometry, Geometry::Mesh(m) if m.closed) {
            continue;
        }
        match &source.geometry {
            Geometry::Primitive(_) => {
                if target.contains(source.center, work)? {
                    return Ok(true);
                }
            }
            Geometry::Mesh(m) => {
                for p in &m.vertices {
                    charge(work, 1)?;
                    if target.contains(*p, work)? {
                        return Ok(true);
                    }
                }
            }
        }
    }
    Ok(false)
}

fn src_ids_for<'a>(
    target: &Body,
    sources: &[(&'a str, V3, Body, Option<Body>)],
) -> &'a str {
    sources
        .iter()
        .find_map(|(id, _, body, _)| std::ptr::eq(body, target).then_some(*id))
        .expect("source body comes from sources slice")
}

#[allow(clippy::too_many_arguments)]
fn sweep_world(
    lua: &Lua,
    ctx: &WorldRef,
    root: &str,
    source: &Body,
    exclude_id: Option<&str>,
    direction: V3,
    length: f64,
    filter: &Filter,
    require_terrain_geometry: bool,
    mut work: usize,
) -> mlua::Result<MultiValue> {
    if length == 0. {
        return Ok(single_return(Value::Nil));
    }
    let motion = Motion {
        direction: scale3(direction, 1. / length),
        length,
        gradient: filter.size_gradient,
        margin: filter.margin,
        center: source.center,
    };

    let best_owned: Option<(ConvexHit, String, Json)> = {
        let world = ctx.borrow();
        if world.nodes.len() > MAX_CANDIDATES {
            return Err(err("ray query geometry work limit exceeded"));
        }
        let groups = if filter.brute_force {
            None
        } else {
            Some(group_table_in_world(&world, root)?)
        };
        let cf = CompiledFilter::new(filter, groups.as_ref())?;
        if cf.impossible {
            None
        } else {
            let check_default_group = cf.needs_default_group_check;
            let force_fallback_for_group = cf.blocks_fast_cull();
            let mut cur_limit = length;
            let mut swept_aabb = source
                .bounds
                .swept_to(
                    motion.center,
                    motion.direction,
                    motion.length,
                    cur_limit,
                    motion.gradient,
                    motion.margin,
                )
                .to_aabb(CONTACT_EPS);

            let mut membership = HashMap::new();
            membership.insert(root.to_owned(), true);
            let mut root_work = 0usize;
            let mut best: Option<(ConvexHit, &str, Json)> = None;
            let better =
                |distance: f64, id: &str, best: &Option<(ConvexHit, &str, Json)>| -> bool {
                    match best {
                        None => true,
                        Some((h, best_id, _)) => {
                            distance < h.distance
                                || (distance == h.distance && id < *best_id)
                        }
                    }
                };

            for candidate in world.nodes.ids() {
                if candidate == root
                    || exclude_id == Some(candidate)
                    || !world.nodes.is_live(candidate)
                {
                    continue;
                }
                let Some(class_name) = world.nodes.class_name(candidate) else {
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
                        candidate,
                        class_name,
                        part_class,
                        swept_aabb,
                        ShapeMode::Strict,
                        false,
                        false,
                        true,
                        check_default_group,
                    )
                };

                match cull {
                    FastCull::Culled => continue,
                    FastCull::Candidate(pose) => {
                        if !in_root_fast(&world, candidate, root, &mut membership, &mut root_work)?
                            || !filtered_in_world(&world, candidate, class_name, &cf)?
                        {
                            continue;
                        }
                        charge(&mut work, 1)?;
                        let target = Body::from_part_pose(pose);
                        if let Some(hit) = sweep(source, &target, motion, cur_limit, &mut work)? {
                            if better(hit.distance, candidate, &best) {
                                let material = world::get_property_from_world(
                                    &world,
                                    candidate,
                                    "CollisionGeometry",
                                )
                                .ok()
                                .and_then(|v| v.get("material").cloned())
                                .map(Ok)
                                .unwrap_or_else(|| {
                                    world::get_property_from_world(&world, candidate, "Material")
                                })
                                .map_err(|_| err("hit material is unavailable"))?;
                                material_value(&material)?;
                                cur_limit = hit.distance;
                                swept_aabb = source
                                    .bounds
                                    .swept_to(
                                        motion.center,
                                        motion.direction,
                                        motion.length,
                                        cur_limit,
                                        motion.gradient,
                                        motion.margin,
                                    )
                                    .to_aabb(CONTACT_EPS);
                                best = Some((hit, candidate, material));
                            }
                        }
                    }
                    FastCull::Fallback => {
                        if !in_root_fast(&world, candidate, root, &mut membership, &mut root_work)?
                            || !filtered_in_world(&world, candidate, class_name, &cf)?
                        {
                            continue;
                        }
                        if part_class == PartClass::Terrain {
                            for (center, mat_val) in terrain_voxels::terrain_cells_in_aabb(
                                ctx,
                                candidate,
                                swept_aabb.low,
                                swept_aabb.high,
                                cf.ignore_water,
                                &mut work,
                            )? {
                                let half = [2.0, 2.0, 2.0];
                                if !swept_aabb.overlaps_center_extents(center, half) {
                                    continue;
                                }
                                let target = Body::primitive(
                                    CFrameValue::new(center, IDENTITY_ROT),
                                    half,
                                    1,
                                );
                                if let Some(hit) =
                                    sweep(source, &target, motion, cur_limit, &mut work)?
                                {
                                    if better(hit.distance, candidate, &best) {
                                        let mat =
                                            json!({"$enum":{"type":"Material","value":mat_val}});
                                        cur_limit = hit.distance;
                                        swept_aabb = source
                                            .bounds
                                            .swept_to(
                                                motion.center,
                                                motion.direction,
                                                motion.length,
                                                cur_limit,
                                                motion.gradient,
                                                motion.margin,
                                            )
                                            .to_aabb(CONTACT_EPS);
                                        best = Some((hit, candidate, mat));
                                    }
                                }
                            }
                            let data = match world::get_property_from_world(
                                &world,
                                candidate,
                                "CollisionGeometry",
                            ) {
                                Ok(data) => data,
                                Err(_)
                                    if !require_terrain_geometry
                                        || terrain_voxels::terrain_has_sparse_voxels(
                                            ctx, candidate,
                                        ) =>
                                {
                                    continue
                                }
                                Err(_) => {
                                    return Err(err("Terrain collision geometry is unavailable"))
                                }
                            };
                            match data.get("kind").and_then(Json::as_str) {
                                Some("voxel_grid") => {
                                    for (center, half, material) in
                                        voxel_grid_cells(&data, cf.ignore_water, &mut work)?
                                    {
                                        if !swept_aabb.overlaps_center_extents(center, half) {
                                            continue;
                                        }
                                        let target = Body::primitive(
                                            CFrameValue::new(center, IDENTITY_ROT),
                                            half,
                                            1,
                                        );
                                        if let Some(hit) =
                                            sweep(source, &target, motion, cur_limit, &mut work)?
                                        {
                                            if better(hit.distance, candidate, &best) {
                                                let mat = material.ok_or_else(|| {
                                                    err("Terrain hit material is unavailable")
                                                })?;
                                                cur_limit = hit.distance;
                                                swept_aabb = source
                                                    .bounds
                                                    .swept_to(
                                                        motion.center,
                                                        motion.direction,
                                                        motion.length,
                                                        cur_limit,
                                                        motion.gradient,
                                                        motion.margin,
                                                    )
                                                    .to_aabb(CONTACT_EPS);
                                                best = Some((hit, candidate, mat));
                                            }
                                        }
                                    }
                                }
                                Some("triangle_mesh") => {
                                    let material = data
                                        .get("material")
                                        .cloned()
                                        .ok_or_else(|| {
                                            err("Terrain hit material is unavailable")
                                        })?;
                                    if cf.ignore_water && material_value(&material)? == 2048 {
                                        continue;
                                    }
                                    let raw = data
                                        .get("vertices")
                                        .and_then(Json::as_array)
                                        .filter(|v| !v.is_empty() && v.len() <= 65_536)
                                        .ok_or_else(|| err("Terrain vertex count is invalid"))?;
                                    charge(&mut work, raw.len())?;
                                    let target = Body::mesh(
                                        mesh_world_points(ctx, candidate, raw)?,
                                        &data,
                                        [0.; 3],
                                        &mut work,
                                    )?;
                                    if let Some(hit) =
                                        sweep(source, &target, motion, cur_limit, &mut work)?
                                    {
                                        if better(hit.distance, candidate, &best) {
                                            cur_limit = hit.distance;
                                            swept_aabb = source
                                                .bounds
                                                .swept_to(
                                                    motion.center,
                                                    motion.direction,
                                                    motion.length,
                                                    cur_limit,
                                                    motion.gradient,
                                                    motion.margin,
                                                )
                                                .to_aabb(CONTACT_EPS);
                                            best = Some((hit, candidate, material));
                                        }
                                    }
                                }
                                _ => {
                                    return Err(err(
                                        "Terrain collision geometry kind is unavailable",
                                    ))
                                }
                            }
                        } else {
                            let target = Body::load(ctx, candidate, None, None, &mut work)?;
                            if let Some(hit) = sweep(source, &target, motion, cur_limit, &mut work)?
                            {
                                if better(hit.distance, candidate, &best) {
                                    let material = world::get_property_from_world(
                                        &world,
                                        candidate,
                                        "CollisionGeometry",
                                    )
                                    .ok()
                                    .and_then(|v| v.get("material").cloned())
                                    .map(Ok)
                                    .unwrap_or_else(|| {
                                        world::get_property_from_world(
                                            &world, candidate, "Material",
                                        )
                                    })
                                    .map_err(|_| err("hit material is unavailable"))?;
                                    material_value(&material)?;
                                    cur_limit = hit.distance;
                                    swept_aabb = source
                                        .bounds
                                        .swept_to(
                                            motion.center,
                                            motion.direction,
                                            motion.length,
                                            cur_limit,
                                            motion.gradient,
                                            motion.margin,
                                        )
                                        .to_aabb(CONTACT_EPS);
                                    best = Some((hit, candidate, material));
                                }
                            }
                        }
                    }
                }
            }
            best.map(|(hit, id, mat)| (hit, id.to_owned(), mat))
        }
    };

    let value = if let Some((hit, id, material)) = best_owned {
        if !hit
            .point
            .iter()
            .all(|v| v.is_finite() && v.abs() <= f32::MAX as f64)
        {
            return Err(err("sweep hit position exceeds finite Vector3 range"));
        }
        // Decoded receipts may encode a material as its numeric wire value.
        // The script-facing result still exposes Enum.Material, not a number.
        let material = json!({"$enum":{"type":"Material","value":material_value(&material)?}});
        Value::UserData(lua.create_userdata(Hit {
            world: Rc::downgrade(ctx),
            id,
            position: hit.point.map(|v| v as f32),
            normal: hit.normal.map(|v| v as f32),
            distance: hit.distance,
            material,
        })?)
    } else {
        Value::Nil
    };
    Ok(single_return(value))
}

fn shapecast(lua: &Lua, ctx: &WorldRef, root: &str, args: MultiValue) -> mlua::Result<MultiValue> {
    let arg_len = args.len();
    if !(2..=5).contains(&arg_len) {
        return Err(err("Shapecast expects a BasePart, direction, and optional RaycastParams, CFrame and size overrides"));
    }
    let mut iter = args.into_iter();
    let arg0 = iter.next().unwrap();
    let arg1 = iter.next().unwrap();
    let arg2 = iter.next();
    let arg3 = iter.next();
    let arg4 = iter.next();

    validate_root(ctx, root, "spatial query")?;
    let id = source_id(ctx, &arg0)?;
    let direction = read_vec(&arg1)?;
    let length = length3(direction);
    if length > MAX_SWEEP {
        return Err(err("Shapecast direction exceeds 1024 studs"));
    }
    let (filter, _, _) = params(ctx, arg2.as_ref(), false)?;
    let pose = arg3
        .as_ref()
        .filter(|v| !matches!(v, Value::Nil))
        .map(|v| finite_cframe_arg(lua, v))
        .transpose()?;
    let size = arg4
        .as_ref()
        .filter(|v| !matches!(v, Value::Nil))
        .map(read_vec)
        .transpose()?;
    let dimensions = match size {
        Some(v) => v,
        None => point(&world::get_property(ctx, &id, "Size")?)?,
    };
    if dimensions.iter().any(|v| {
        *v < 0. || *v * (1. + filter.size_gradient).max(1.) + 2. * filter.margin > MAX_SIDE
    }) {
        return Err(err(
            "expanded Shapecast size must fit 0..512 studs per axis",
        ));
    }
    let mut work = 0;
    let source = Body::load(ctx, &id, pose, size, &mut work)?;
    sweep_world(
        lua,
        ctx,
        root,
        &source,
        Some(&id),
        direction,
        length,
        &filter,
        true,
        work,
    )
}

fn blockcast(lua: &Lua, ctx: &WorldRef, root: &str, args: MultiValue) -> mlua::Result<MultiValue> {
    let arg_len = args.len();
    if !(3..=4).contains(&arg_len) {
        return Err(err(
            "Blockcast expects CFrame, size, direction and optional RaycastParams",
        ));
    }
    let mut iter = args.into_iter();
    let arg0 = iter.next().unwrap();
    let arg1 = iter.next().unwrap();
    let arg2 = iter.next().unwrap();
    let arg3 = iter.next();

    validate_root(ctx, root, "Blockcast")?;
    let frame = finite_cframe_arg(lua, &arg0)?;
    let size = read_vec(&arg1)?;
    let direction = read_vec(&arg2)?;
    let length = length3(direction);
    if length > MAX_SWEEP {
        return Err(err("Blockcast direction exceeds 1024 studs"));
    }
    let (filter, _, _) = params(ctx, arg3.as_ref(), false)?;
    if size.iter().any(|v| {
        *v < 0. || *v * (1. + filter.size_gradient).max(1.) + 2. * filter.margin > MAX_SIDE
    }) {
        return Err(err(
            "expanded Blockcast size must fit 0..512 studs per axis",
        ));
    }
    let source = Body::primitive(frame, scale3(size, 0.5), 1);
    sweep_world(
        lua,
        ctx,
        root,
        &source,
        None,
        direction,
        length,
        &filter,
        false,
        0,
    )
}

fn spherecast(lua: &Lua, ctx: &WorldRef, root: &str, args: MultiValue) -> mlua::Result<MultiValue> {
    let arg_len = args.len();
    if !(3..=4).contains(&arg_len) {
        return Err(err(
            "Spherecast expects position, radius, direction and optional RaycastParams",
        ));
    }
    let mut iter = args.into_iter();
    let arg0 = iter.next().unwrap();
    let arg1 = iter.next().unwrap();
    let arg2 = iter.next().unwrap();
    let arg3 = iter.next();

    validate_root(ctx, root, "Spherecast")?;
    let position = read_vec(&arg0)?;
    if position.iter().any(|v| v.abs() > f32::MAX as f64) {
        return Err(err(
            "Spherecast position must fit finite Vector3 coordinates",
        ));
    }
    let radius = match arg1 {
        Value::Number(n) => n,
        Value::Integer(n) => n as f64,
        _ => return Err(err("radius requires a number")),
    };
    if !radius.is_finite() || radius < 0. || radius > MAX_SIDE * 0.5 {
        return Err(err("radius must be finite and between 0 and 256 studs"));
    }
    let direction = read_vec(&arg2)?;
    let length = length3(direction);
    if length > MAX_SWEEP {
        return Err(err("Spherecast direction exceeds 1024 studs"));
    }
    let (filter, _, _) = params(ctx, arg3.as_ref(), false)?;
    let diameter = 2. * radius;
    if diameter * (1. + filter.size_gradient).max(1.) + 2. * filter.margin > MAX_SIDE {
        return Err(err(
            "expanded Spherecast size must fit 0..512 studs per axis",
        ));
    }
    let frame = CFrameValue::new(position, IDENTITY_ROT);
    let source = Body::primitive(frame, [radius; 3], 0);
    sweep_world(
        lua,
        ctx,
        root,
        &source,
        None,
        direction,
        length,
        &filter,
        false,
        0,
    )
}

pub(super) fn install(ctx: &WorldRef) {
    for root in ["WorldRoot", "Workspace", "WorldModel"] {
        world::register_method(ctx, root, "GetPartsInPart", get_parts);
        world::register_method(ctx, root, "Shapecast", shapecast);
        world::register_method(ctx, root, "Blockcast", blockcast);
        world::register_method(ctx, root, "Spherecast", spherecast);
        world::register_method(ctx, root, "ArePartsTouchingOthers", are_parts_touching_others);
    }
}
