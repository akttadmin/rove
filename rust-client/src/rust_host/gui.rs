//! Local Roblox-style GUI layout and frame projection.
//!
//! This module projects only data already present in the local world snapshot.
//! It never fetches assets or estimates glyph metrics. Unsupported automatic
//! text sizing stays unavailable until the real text backend returns metrics.

use super::world::{self, WorldRef};
use serde_json::{json, Value as Json};
use std::{
    cell::RefCell,
    collections::{HashMap, HashSet},
    rc::{Rc, Weak},
    sync::Arc,
};

#[cfg(test)]
#[path = "gui_tests.rs"]
mod tests;

const MAX_DEPTH: usize = 128;
const MAX_GUI: usize = 600;
const MAX_PARTS: usize = 1800;
const MAX_PLAYERS: usize = 256;
const MAX_BYTES: usize = 720_000;

#[derive(Clone, Copy, Default)]
struct Box2 {
    x: f64,
    y: f64,
    w: f64,
    h: f64,
    scale: f64,
    rotation: f64,
    attached: bool,
}

fn err(s: impl Into<String>) -> mlua::Error {
    mlua::Error::RuntimeError(s.into())
}
fn prop(ctx: &WorldRef, id: &str, key: &str, default: Json) -> Json {
    world::get_property(ctx, id, key).unwrap_or(default)
}
fn number(v: &Json, d: f64) -> f64 {
    v.as_f64().filter(|n| n.is_finite()).unwrap_or(d)
}
fn flag(v: &Json, d: bool) -> bool {
    v.as_bool().unwrap_or(d)
}
fn udim(v: &Json, extent: f64, scale: f64) -> Option<f64> {
    let a = v.get("$udim")?.as_array()?;
    if a.len() != 2 {
        return None;
    }
    let n = number(&a[0], f64::NAN) * extent + number(&a[1], f64::NAN) * scale;
    n.is_finite().then_some(n)
}
fn udim2(v: &Json) -> Option<([f64; 2], [f64; 2])> {
    let a = v.get("$udim2")?.as_array()?;
    if a.len() != 2 {
        return None;
    }
    let x = a[0].get("$udim")?.as_array()?;
    let y = a[1].get("$udim")?.as_array()?;
    if x.len() != 2 || y.len() != 2 {
        return None;
    }
    let values = [
        number(&x[0], f64::NAN),
        number(&x[1], f64::NAN),
        number(&y[0], f64::NAN),
        number(&y[1], f64::NAN),
    ];
    values
        .iter()
        .all(|v| v.is_finite())
        .then_some(([values[0], values[1]], [values[2], values[3]]))
}
fn vector2(v: &Json) -> Option<[f64; 2]> {
    let a = v.get("$vector2")?.as_array()?;
    (a.len() == 2).then(|| [number(&a[0], f64::NAN), number(&a[1], f64::NAN)])
}
fn number_or_inf(v: &Json) -> Option<f64> {
    if let Some(n) = v.as_f64().filter(|n| n.is_finite()) {
        return Some(n);
    }
    match v.get("$number").and_then(Json::as_str) {
        Some("inf") => Some(f64::INFINITY),
        Some("-inf") => Some(f64::NEG_INFINITY),
        _ => None,
    }
}
fn vector2_or_inf(v: &Json) -> Option<[f64; 2]> {
    let a = v.get("$vector2")?.as_array()?;
    if a.len() != 2 {
        return None;
    }
    Some([number_or_inf(&a[0])?, number_or_inf(&a[1])?])
}
#[derive(Clone, Copy)]
struct DisplayInfo {
    size: Option<[f64; 2]>,
    device_insets: [f64; 4],
    core_insets: [f64; 4],
    topbar_insets: Option<[f64; 4]>,
}

impl DisplayInfo {
    fn parse_insets(v: Option<&Json>) -> Option<[f64; 4]> {
        let a = v?.as_array().filter(|a| a.len() == 4)?;
        Some([
            number(&a[0], 0.),
            number(&a[1], 0.),
            number(&a[2], 0.),
            number(&a[3], 0.),
        ])
    }

    fn from_json(display: &Json) -> Self {
        let size = display
            .get("size")
            .and_then(Json::as_array)
            .filter(|a| a.len() == 2)
            .map(|a| [number(&a[0], 0.), number(&a[1], 0.)]);
        Self {
            size,
            device_insets: Self::parse_insets(display.get("device_insets")).unwrap_or([0.; 4]),
            core_insets: Self::parse_insets(display.get("core_insets")).unwrap_or([0.; 4]),
            topbar_insets: Self::parse_insets(display.get("topbar_insets")),
        }
    }

    fn from_world(world: &world::World) -> Self {
        match world.snapshot.get("display") {
            Some(value) => Self::from_json(value),
            None => Self {
                size: Some([1920.0, 1080.0]),
                device_insets: [0.; 4],
                core_insets: [0.; 4],
                topbar_insets: None,
            },
        }
    }
}

#[derive(Clone, Copy)]
struct GuiObjectLayoutProps {
    size: Option<([f64; 2], [f64; 2])>,
    position: Option<([f64; 2], [f64; 2])>,
    anchor: [f64; 2],
    rotation: f64,
    size_constraint: i64,
    automatic_size: i64,
    visible: bool,
    z_index: i64,
    clips_descendants: bool,
    layout_order: f64,
}

#[derive(Clone, Copy)]
struct UiSizeConstraintMod {
    raw_min: [f64; 2],
    raw_max: [f64; 2],
}

impl UiSizeConstraintMod {
    fn bounds_at_scale(self, scale: f64) -> ([f64; 2], [f64; 2]) {
        let scale = scale.max(0.0);
        let scale_min = |v: f64| -> f64 {
            if v.is_finite() {
                v.max(0.0) * scale
            } else if v > 0.0 {
                f64::INFINITY
            } else {
                0.0
            }
        };
        let min = [scale_min(self.raw_min[0]), scale_min(self.raw_min[1])];
        let scale_max = |v: f64, lo: f64| -> f64 {
            let scaled = if v.is_infinite() && v > 0.0 {
                f64::INFINITY
            } else if v.is_finite() {
                v.max(0.0) * scale
            } else {
                0.0
            };
            scaled.max(lo)
        };
        let max = [scale_max(self.raw_max[0], min[0]), scale_max(self.raw_max[1], min[1])];
        (min, max)
    }
}

#[derive(Clone, Copy)]
struct UiAspectRatioMod {
    ratio: f64,
    aspect_type: i64,
    dominant_axis: i64,
}

fn apply_aspect_ratio_mod(
    aspect: UiAspectRatioMod,
    w: &mut f64,
    h: &mut f64,
    allow_scale_with_parent: bool,
) -> Result<(), String> {
    if !aspect.ratio.is_finite() || aspect.ratio <= 0. {
        return Err("AspectRatio must be greater than zero".into());
    }
    if allow_scale_with_parent && aspect.aspect_type == 1 {
        if aspect.dominant_axis == 0 {
            if *w <= 0. {
                *w = 0.;
                *h = 0.;
            } else {
                *h = *w / aspect.ratio;
            }
        } else if *h <= 0. {
            *w = 0.;
            *h = 0.;
        } else {
            *w = *h * aspect.ratio;
        }
        return Ok(());
    }
    if *w <= 0. || *h <= 0. {
        *w = 0.;
        *h = 0.;
    } else if *w / *h > aspect.ratio {
        *w = *h * aspect.ratio;
    } else {
        *h = *w / aspect.ratio;
    }
    Ok(())
}

struct NodeModifiers {
    gui_children_range: (u32, u32),
    ui_scale: f64,
    size_constraint: Option<UiSizeConstraintMod>,
    aspect_constraint: Option<UiAspectRatioMod>,
    text_size_constraint: Option<Arc<str>>,
    padding: Option<Arc<str>>,
    list_layout: Option<Arc<str>>,
    grid_layout: Option<Arc<str>>,
    page_layout: Option<Arc<str>>,
    table_layout: Option<Arc<str>>,
    flex_item: Option<Arc<str>>,
    unsupported_constraint: Option<Box<str>>,
}

impl Default for NodeModifiers {
    fn default() -> Self {
        Self {
            gui_children_range: (0, 0),
            ui_scale: 1.0,
            size_constraint: None,
            aspect_constraint: None,
            text_size_constraint: None,
            padding: None,
            list_layout: None,
            grid_layout: None,
            page_layout: None,
            table_layout: None,
            flex_item: None,
            unsupported_constraint: None,
        }
    }
}

struct SolvedListEntry {
    parent_id: Arc<str>,
    area_bits: [u64; 5],
    items: Vec<(Arc<str>, [f64; 4])>,
}

struct SolvedPageEntry {
    parent_id: Arc<str>,
    area_bits: [u64; 5],
    items: Vec<(Arc<str>, [f64; 4])>,
}

struct SolvedTableEntry {
    parent_id: Arc<str>,
    area_bits: [u64; 5],
    major_items: Vec<(Arc<str>, [f64; 4])>,
    cell_items: Vec<(Arc<str>, [f64; 4])>,
}

struct SolvedGridEntry {
    parent_id: Arc<str>,
    area_bits: [u64; 5],
    cw: f64,
    ch: f64,
    px: f64,
    py: f64,
    start_x: f64,
    start_y: f64,
    columns: usize,
    rows: usize,
    direction: i64,
    corner: i64,
    items: Vec<(Arc<str>, usize, usize, usize, usize)>,
}

#[derive(Clone)]
struct GuiHit {
    display_order: i64,
    screen_order: usize,
    z_behavior: i64,
    global_z: i64,
    dfs_order: usize,
    path_range: (u32, u32),
    id: Arc<str>,
}

#[derive(Default)]
struct LayoutScratch {
    boxes: HashMap<Arc<str>, Box2>,
    auto_boxes_pool: Vec<HashMap<Arc<str>, Box2>>,
    visiting: Vec<Arc<str>>,
    props: HashMap<Arc<str>, GuiObjectLayoutProps>,
    modifiers: HashMap<Arc<str>, NodeModifiers>,
    gui_children_arena: Vec<Arc<str>>,
    solved_lists: Vec<SolvedListEntry>,
    solved_grids: Vec<SolvedGridEntry>,
    solved_pages: Vec<SolvedPageEntry>,
    solved_tables: Vec<SolvedTableEntry>,
    grid_occupancy: Vec<bool>,
    hits: Vec<GuiHit>,
    hit_paths: Vec<(i64, usize)>,
    sibling_path: Vec<(i64, usize)>,
}

impl LayoutScratch {
    fn reset_for_pass(&mut self) {
        const CAP: usize = 256;
        self.boxes.clear();
        if self.boxes.capacity() > CAP * 2 {
            self.boxes.shrink_to(CAP);
        }
        for map in &mut self.auto_boxes_pool {
            map.clear();
            if map.capacity() > CAP {
                map.shrink_to(64);
            }
        }
        if self.auto_boxes_pool.len() > 4 {
            self.auto_boxes_pool.truncate(4);
        }
        self.visiting.clear();
        if self.visiting.capacity() > MAX_DEPTH * 2 {
            self.visiting.shrink_to(MAX_DEPTH);
        }
        self.props.clear();
        if self.props.capacity() > CAP * 2 {
            self.props.shrink_to(CAP);
        }
        self.modifiers.clear();
        if self.modifiers.capacity() > CAP * 2 {
            self.modifiers.shrink_to(CAP);
        }
        self.gui_children_arena.clear();
        if self.gui_children_arena.capacity() > CAP * 4 {
            self.gui_children_arena.shrink_to(CAP);
        }
        self.solved_lists.clear();
        if self.solved_lists.capacity() > 32 {
            self.solved_lists.shrink_to(8);
        }
        self.solved_grids.clear();
        if self.solved_grids.capacity() > 32 {
            self.solved_grids.shrink_to(8);
        }
        self.solved_pages.clear();
        if self.solved_pages.capacity() > 32 {
            self.solved_pages.shrink_to(8);
        }
        self.solved_tables.clear();
        if self.solved_tables.capacity() > 32 {
            self.solved_tables.shrink_to(8);
        }
        self.grid_occupancy.clear();
        if self.grid_occupancy.capacity() > 4096 {
            self.grid_occupancy.shrink_to(512);
        }
        self.hits.clear();
        if self.hits.capacity() > CAP * 2 {
            self.hits.shrink_to(CAP);
        }
        self.hit_paths.clear();
        if self.hit_paths.capacity() > CAP * 4 {
            self.hit_paths.shrink_to(CAP);
        }
        self.sibling_path.clear();
        if self.sibling_path.capacity() > MAX_DEPTH * 2 {
            self.sibling_path.shrink_to(MAX_DEPTH);
        }
    }
}

thread_local! {
    static LAYOUT_SCRATCH: RefCell<LayoutScratch> = RefCell::new(LayoutScratch::default());
}

fn with_layout_scratch<R>(f: impl FnOnce(&mut LayoutScratch) -> R) -> R {
    LAYOUT_SCRATCH.with(|cell| match cell.try_borrow_mut() {
        Ok(mut scratch) => {
            scratch.reset_for_pass();
            let out = f(&mut scratch);
            scratch.reset_for_pass();
            out
        }
        Err(_) => {
            let mut fallback = LayoutScratch::default();
            f(&mut fallback)
        }
    })
}

fn node_prop_in_node<T>(
    world: &world::World,
    id: &str,
    node: &world::Node,
    key: &str,
    parse: impl FnOnce(&Json) -> Option<T>,
) -> Option<T> {
    if let Some(v) = node.local_overrides.get(key) {
        return parse(v);
    }
    if let Some(projected) = &node.projected {
        if let Ok(Some(v)) = projected.property(key) {
            return parse(&v);
        }
        if node.received_creation_complete {
            return world::get_property_from_world(world, id, key)
                .ok()
                .and_then(|v| parse(&v));
        }
        return None;
    }
    node.properties.get(key).and_then(parse)
}

fn read_prop_parsed<T>(
    world: &world::World,
    id: &str,
    key: &str,
    parse: impl FnOnce(&Json) -> Option<T>,
) -> Option<T> {
    if !world.nodes.is_materialized(id) {
        if let Some(projected) = world.nodes.projected(id) {
            if let Ok(Some(v)) = projected.property(key) {
                return parse(&v);
            }
            if projected.raw().record_field("received_creation_complete") == Some(Json::Bool(true)) {
                return world::get_property_from_world(world, id, key)
                    .ok()
                    .and_then(|v| parse(&v));
            }
            return None;
        }
    }
    world
        .nodes
        .with_node(id, |node| node_prop_in_node(world, id, node, key, parse))
        .flatten()
}

fn read_f64(ctx: &WorldRef, id: &str, key: &str, default: f64) -> f64 {
    let world = ctx.borrow();
    read_prop_parsed(&world, id, key, |v| v.as_f64().filter(|n| n.is_finite())).unwrap_or(default)
}

fn read_bool(ctx: &WorldRef, id: &str, key: &str, default: bool) -> bool {
    let world = ctx.borrow();
    read_prop_parsed(&world, id, key, Json::as_bool).unwrap_or(default)
}

fn read_enum(ctx: &WorldRef, id: &str, key: &str, default: i64) -> i64 {
    let world = ctx.borrow();
    read_prop_parsed(&world, id, key, enum_value).unwrap_or(default)
}

fn read_udim(ctx: &WorldRef, id: &str, key: &str, extent: f64, scale: f64) -> Option<f64> {
    let world = ctx.borrow();
    read_prop_parsed(&world, id, key, |v| udim(v, extent, scale))
}

fn read_vec2(ctx: &WorldRef, id: &str, key: &str) -> Option<[f64; 2]> {
    let world = ctx.borrow();
    read_prop_parsed(&world, id, key, vector2)
}

fn read_gui_object_props(world: &world::World, id: &str) -> GuiObjectLayoutProps {
    if !world.nodes.is_materialized(id) {
        if let Some(projected) = world.nodes.projected(id) {
            let raw = projected.raw();
            let complete = raw.record_field("received_creation_complete") == Some(Json::Bool(true));
            let get_udim2_gui = |key: &str| -> Option<([f64; 2], [f64; 2])> {
                if raw.has_property(key) {
                    return projected.property(key).ok().flatten().and_then(|v| udim2(&v));
                }
                Some(([0., 0.], [0., 0.]))
            };
            let get_f64 = |key: &str, default: f64| -> f64 {
                if raw.has_property(key) {
                    return raw.property_f64(key).filter(|n| n.is_finite()).unwrap_or(default);
                }
                if complete {
                    return world::get_property_from_world(world, id, key)
                        .ok()
                        .and_then(|v| v.as_f64().filter(|n| n.is_finite()))
                        .unwrap_or(default);
                }
                default
            };
            let get_bool = |key: &str, default: bool| -> bool {
                if raw.has_property(key) {
                    return raw.property_bool(key).unwrap_or(default);
                }
                if complete {
                    return world::get_property_from_world(world, id, key)
                        .ok()
                        .and_then(|v| v.as_bool())
                        .unwrap_or(default);
                }
                default
            };
            let get_enum = |key: &str, default: i64| -> i64 {
                if raw.has_property(key) {
                    return raw
                        .property_i64(key)
                        .or_else(|| projected.property(key).ok().flatten().and_then(|v| enum_value(&v)))
                        .unwrap_or(default);
                }
                if complete {
                    return world::get_property_from_world(world, id, key)
                        .ok()
                        .and_then(|v| enum_value(&v))
                        .unwrap_or(default);
                }
                default
            };
            let anchor = if raw.has_property("AnchorPoint") {
                raw.property_vec2("AnchorPoint")
                    .filter(|v| v.iter().all(|n| n.is_finite()))
                    .unwrap_or([0.; 2])
            } else {
                [0.; 2]
            };
            return GuiObjectLayoutProps {
                size: get_udim2_gui("Size"),
                position: get_udim2_gui("Position"),
                anchor,
                rotation: get_f64("Rotation", 0.),
                size_constraint: get_enum("SizeConstraint", 0),
                automatic_size: get_enum("AutomaticSize", 0),
                visible: get_bool("Visible", true),
                z_index: get_f64("ZIndex", 1.).floor() as i64,
                clips_descendants: get_bool("ClipsDescendants", false),
                layout_order: get_f64("LayoutOrder", 0.),
            };
        }
    }
    world
        .nodes
        .with_node(id, |node| {
            let get_udim2_gui = |key: &str| -> Option<([f64; 2], [f64; 2])> {
                if let Some(v) = node.local_overrides.get(key) {
                    return udim2(v);
                }
                if let Some(projected) = &node.projected {
                    if projected.raw().has_property(key) {
                        return projected.property(key).ok().flatten().and_then(|v| udim2(&v));
                    }
                    return Some(([0., 0.], [0., 0.]));
                }
                match node.properties.get(key) {
                    Some(v) => udim2(v),
                    None => Some(([0., 0.], [0., 0.])),
                }
            };
            GuiObjectLayoutProps {
                size: get_udim2_gui("Size"),
                position: get_udim2_gui("Position"),
                anchor: node_prop_in_node(world, id, node, "AnchorPoint", vector2)
                    .unwrap_or([0.; 2]),
                rotation: node_prop_in_node(world, id, node, "Rotation", |v| {
                    v.as_f64().filter(|n| n.is_finite())
                })
                .unwrap_or(0.),
                size_constraint: node_prop_in_node(world, id, node, "SizeConstraint", enum_value)
                    .unwrap_or(0),
                automatic_size: node_prop_in_node(world, id, node, "AutomaticSize", enum_value)
                    .unwrap_or(0),
                visible: node_prop_in_node(world, id, node, "Visible", Json::as_bool)
                    .unwrap_or(true),
                z_index: node_prop_in_node(world, id, node, "ZIndex", |v| {
                    v.as_f64().filter(|n| n.is_finite())
                })
                .unwrap_or(1.)
                .floor() as i64,
                clips_descendants: node_prop_in_node(
                    world,
                    id,
                    node,
                    "ClipsDescendants",
                    Json::as_bool,
                )
                .unwrap_or(false),
                layout_order: node_prop_in_node(world, id, node, "LayoutOrder", |v| {
                    v.as_f64().filter(|n| n.is_finite())
                })
                .unwrap_or(0.),
            }
        })
        .unwrap_or(GuiObjectLayoutProps {
            size: None,
            position: None,
            anchor: [0.; 2],
            rotation: 0.,
            size_constraint: 0,
            automatic_size: 0,
            visible: true,
            z_index: 1,
            clips_descendants: false,
            layout_order: 0.,
        })
}

fn read_ui_scale_value(world: &world::World, id: &str) -> f64 {
    if !world.nodes.is_materialized(id) {
        if let Some(projected) = world.nodes.projected(id) {
            let raw = projected.raw();
            if raw.has_property("Scale") {
                return raw.property_f64("Scale").unwrap_or_else(|| {
                    projected
                        .property("Scale")
                        .ok()
                        .flatten()
                        .and_then(|v| number_or_inf(&v))
                        .unwrap_or(f64::NAN)
                });
            }
            if raw.record_field("received_creation_complete") == Some(Json::Bool(true)) {
                return world::get_property_from_world(world, id, "Scale")
                    .ok()
                    .and_then(|v| number_or_inf(&v))
                    .unwrap_or(1.0);
            }
            return 1.0;
        }
    }
    world
        .nodes
        .with_node(id, |node| {
            node_prop_in_node(world, id, node, "Scale", |v| {
                number_or_inf(v).or(Some(f64::NAN))
            })
        })
        .flatten()
        .unwrap_or(1.0)
}

fn read_ui_size_constraint_mod(world: &world::World, id: &str) -> UiSizeConstraintMod {
    if !world.nodes.is_materialized(id) {
        if let Some(projected) = world.nodes.projected(id) {
            let raw = projected.raw();
            let complete = raw.record_field("received_creation_complete") == Some(Json::Bool(true));
            let get_vec2 = |key: &str, default: [f64; 2]| -> [f64; 2] {
                if raw.has_property(key) {
                    return raw
                        .property_vec2(key)
                        .or_else(|| {
                            projected
                                .property(key)
                                .ok()
                                .flatten()
                                .and_then(|v| vector2_or_inf(&v))
                        })
                        .unwrap_or(default);
                }
                if complete {
                    return world::get_property_from_world(world, id, key)
                        .ok()
                        .and_then(|v| vector2_or_inf(&v))
                        .unwrap_or(default);
                }
                default
            };
            return UiSizeConstraintMod {
                raw_min: get_vec2("MinSize", [0.0, 0.0]),
                raw_max: get_vec2("MaxSize", [f64::INFINITY, f64::INFINITY]),
            };
        }
    }
    world
        .nodes
        .with_node(id, |node| UiSizeConstraintMod {
            raw_min: node_prop_in_node(world, id, node, "MinSize", vector2_or_inf)
                .unwrap_or([0.0, 0.0]),
            raw_max: node_prop_in_node(world, id, node, "MaxSize", vector2_or_inf)
                .unwrap_or([f64::INFINITY, f64::INFINITY]),
        })
        .unwrap_or(UiSizeConstraintMod {
            raw_min: [0.0, 0.0],
            raw_max: [f64::INFINITY, f64::INFINITY],
        })
}

fn read_ui_aspect_ratio_mod(world: &world::World, id: &str) -> UiAspectRatioMod {
    if !world.nodes.is_materialized(id) {
        if let Some(projected) = world.nodes.projected(id) {
            let raw = projected.raw();
            let complete = raw.record_field("received_creation_complete") == Some(Json::Bool(true));
            let ratio = if raw.has_property("AspectRatio") {
                raw.property_f64("AspectRatio").unwrap_or_else(|| {
                    projected
                        .property("AspectRatio")
                        .ok()
                        .flatten()
                        .and_then(|v| number_or_inf(&v))
                        .unwrap_or(f64::NAN)
                })
            } else if complete {
                world::get_property_from_world(world, id, "AspectRatio")
                    .ok()
                    .and_then(|v| number_or_inf(&v))
                    .unwrap_or(1.0)
            } else {
                1.0
            };
            let get_enum = |key: &str, default: i64| -> i64 {
                if raw.has_property(key) {
                    return raw
                        .property_i64(key)
                        .or_else(|| {
                            projected
                                .property(key)
                                .ok()
                                .flatten()
                                .and_then(|v| enum_value(&v))
                        })
                        .unwrap_or(default);
                }
                if complete {
                    return world::get_property_from_world(world, id, key)
                        .ok()
                        .and_then(|v| enum_value(&v))
                        .unwrap_or(default);
                }
                default
            };
            return UiAspectRatioMod {
                ratio,
                aspect_type: get_enum("AspectType", 0),
                dominant_axis: get_enum("DominantAxis", 0),
            };
        }
    }
    world
        .nodes
        .with_node(id, |node| UiAspectRatioMod {
            ratio: node_prop_in_node(world, id, node, "AspectRatio", |v| {
                number_or_inf(v).or(Some(f64::NAN))
            })
            .unwrap_or(1.0),
            aspect_type: node_prop_in_node(world, id, node, "AspectType", enum_value).unwrap_or(0),
            dominant_axis: node_prop_in_node(world, id, node, "DominantAxis", enum_value)
                .unwrap_or(0),
        })
        .unwrap_or(UiAspectRatioMod {
            ratio: 1.0,
            aspect_type: 0,
            dominant_axis: 0,
        })
}
fn text_size_constraint_bounds(ctx: &WorldRef, id: &str, scaled: bool) -> (f64, f64) {
    let (mut minimum, mut maximum) = (1.0_f64, if scaled { 100.0_f64 } else { 1000.0_f64 });
    if let Some(constraint) = component(ctx, id, "UITextSizeConstraint") {
        minimum = read_f64(ctx, &constraint, "MinTextSize", 1.0).clamp(1.0, 1000.0);
        maximum = read_f64(ctx, &constraint, "MaxTextSize", 100.0)
            .clamp(1.0, 1000.0)
            .max(minimum);
    }
    (minimum, maximum)
}
fn enum_value(v: &Json) -> Option<i64> {
    v.as_i64()
        .or_else(|| v.get("$enum")?.get("value")?.as_i64())
}
fn scrolling_axes(v: &Json) -> (bool, bool) {
    match v
        .get("$enum")
        .and_then(|e| e.get("name"))
        .and_then(Json::as_str)
    {
        Some("X") => (true, false),
        Some("Y") => (false, true),
        Some("XY") => (true, true),
        _ => match enum_value(v).unwrap_or(4) {
            1 => (true, false),
            2 => (false, true),
            4 => (true, true),
            0 => (true, false),
            _ => (true, true),
        },
    }
}
fn decode_entities(input: &str) -> String {
    input
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&apos;", "'")
        .replace("&amp;", "&")
}
fn rich_text(source: &str) -> Option<(String, Json)> {
    if source.len() > 4096 || !source.is_char_boundary(source.len()) {
        return None;
    }
    let mut text = String::new();
    let mut runs: Vec<Json> = Vec::new();
    let mut styles: Vec<(String, Json, u8)> = vec![(String::new(), json!({}), 0)];
    let mut pos = 0;
    while pos < source.len() {
        if source.as_bytes()[pos] == b'<' {
            let end = source[pos..].find('>')? + pos;
            let raw = source[pos + 1..end].trim();
            if raw == "br/" || raw == "br /" {
                append_cased(
                    &mut text,
                    &mut runs,
                    "\n",
                    &styles.last()?.1,
                    styles.last()?.2,
                    None,
                );
                pos = end + 1;
                continue;
            }
            if let Some(tag) = raw.strip_prefix('/') {
                if styles.len() <= 1 || styles.last()?.0 != tag {
                    return None;
                }
                styles.pop();
                pos = end + 1;
                continue;
            }
            let split = raw.find(char::is_whitespace).unwrap_or(raw.len());
            let tag = &raw[..split];
            if !matches!(
                tag,
                "b" | "i"
                    | "u"
                    | "s"
                    | "font"
                    | "stroke"
                    | "mark"
                    | "uppercase"
                    | "uc"
                    | "smallcaps"
                    | "sc"
            ) {
                return None;
            }
            let mut style = styles.last()?.1.clone();
            let mut casing = styles.last()?.2;
            match tag {
                "b" => {
                    style["weight"] = json!(style
                        .get("weight")
                        .and_then(Json::as_u64)
                        .unwrap_or(400)
                        .max(700));
                }
                "i" => style["style"] = json!(1),
                "u" => style["underline"] = json!(true),
                "s" => style["strike"] = json!(true),
                "mark" => {
                    style["mark"] = json!([255, 255, 0]);
                    style["markTransparency"] = json!(0)
                }
                "stroke" => {
                    style["stroke"] = json!({"color":[0,0,0],"thickness":1,"transparency":0,"joins":"round","sizing":"fixed"})
                }
                "uppercase" | "uc" => casing = 1,
                "smallcaps" | "sc" => casing = 2,
                _ => {}
            }
            if matches!(tag, "font" | "stroke" | "mark")
                && !parse_rich_attributes(&raw[split..], tag, &mut style)
            {
                return None;
            }
            styles.push((tag.into(), style, casing));
            if styles.len() > 33 {
                return None;
            }
            pos = end + 1;
            continue;
        }
        let end = source[pos..]
            .find('<')
            .map(|n| pos + n)
            .unwrap_or(source.len());
        if end <= pos {
            return None;
        }
        let decoded = decode_entities(&source[pos..end]);
        append_cased(
            &mut text,
            &mut runs,
            &decoded,
            &styles.last()?.1,
            styles.last()?.2,
            None,
        );
        pos = end;
    }
    if styles.len() != 1 || text.len() > 4096 || runs.len() > 128 {
        return None;
    }
    let runs = Json::Array(runs);
    if runs.to_string().len() > 12 * 1024 {
        return None;
    }
    Some((text, runs))
}

pub(crate) fn parse_rich_text(source: &str) -> Option<(String, Json)> {
    rich_text(source)
}

fn append_run(runs: &mut Vec<Json>, text: &str, style: Json) {
    if text.is_empty() {
        return;
    }
    if let Some(last) = runs.last_mut() {
        if last.get("style") == Some(&style) {
            if let Some(t) = last
                .get_mut("text")
                .and_then(|value| value.as_str().map(ToOwned::to_owned))
            {
                last["text"] = json!(format!("{t}{text}"));
                return;
            }
        }
    }
    runs.push(json!({"text":text,"style":style}));
}
fn append_cased(
    plain: &mut String,
    runs: &mut Vec<Json>,
    source: &str,
    style: &Json,
    casing: u8,
    previous: Option<bool>,
) {
    if casing == 0 {
        plain.push_str(source);
        append_run(runs, source, style.clone());
        return;
    }
    let mut prev = previous.unwrap_or(false);
    let mut segment = String::new();
    let mut segment_small = prev;
    let mut flush = |segment: &mut String, small: bool| {
        if !segment.is_empty() {
            let mut selected = style.clone();
            if small {
                selected["sizeScale"] = json!(0.8)
            }
            plain.push_str(segment);
            append_run(runs, segment, selected);
            segment.clear();
        }
    };
    for ch in source.chars() {
        let upper: String = ch.to_uppercase().collect();
        let combining = matches!(ch as u32,0x0300..=0x036f|0x1ab0..=0x1aff|0x1dc0..=0x1dff|0x20d0..=0x20ff|0xfe20..=0xfe2f);
        let small = casing == 2
            && if combining {
                prev
            } else {
                upper != ch.to_string()
            };
        if casing == 2 && small != segment_small {
            flush(&mut segment, segment_small);
            segment_small = small;
        }
        if casing == 2 {
            prev = small
        }
        segment.push_str(&upper);
    }
    flush(&mut segment, segment_small);
}
fn parse_rich_attributes(input: &str, tag: &str, style: &mut Json) -> bool {
    let mut rest = input.trim();
    let mut seen = HashSet::new();
    while !rest.is_empty() {
        let Some(eq) = rest.find('=') else {
            return false;
        };
        let key = rest[..eq].trim();
        if key.is_empty() || !seen.insert(key) {
            return false;
        }
        rest = rest[eq + 1..].trim_start();
        let Some(quote) = rest.chars().next().filter(|ch| *ch == '"' || *ch == '\'') else {
            return false;
        };
        let Some(tail) = rest.strip_prefix(quote) else {
            return false;
        };
        let Some(end) = tail.find(quote) else {
            return false;
        };
        let value = &tail[..end];
        rest = tail[end + 1..].trim_start();
        let key = match (tag, key) {
            ("stroke", "th") => "thickness",
            ("stroke", "tr") => "transparency",
            _ => key,
        };
        match (tag, key) {
            ("font", "color") | ("mark", "color") | ("stroke", "color") => {
                let Some(rgb) = parse_hex_color(value) else {
                    return false;
                };
                if tag == "stroke" {
                    style["stroke"]["color"] = json!(rgb)
                } else if tag == "mark" {
                    style["mark"] = json!(rgb)
                } else {
                    style["color"] = json!(rgb)
                }
            }
            ("font", "size") => {
                let Ok(n) = value.parse::<f64>() else {
                    return false;
                };
                if !(1.0..=1000.).contains(&n) {
                    return false;
                }
                style["size"] = json!(n)
            }
            ("font", "weight") => {
                let parsed = value
                    .parse::<u16>()
                    .ok()
                    .filter(|n| (100..=900).contains(n) && n % 100 == 0);
                let named = match value.to_ascii_lowercase().as_str() {
                    "thin" => Some(100),
                    "extralight" => Some(200),
                    "light" => Some(300),
                    "regular" => Some(400),
                    "medium" => Some(500),
                    "semibold" => Some(600),
                    "bold" => Some(700),
                    "extrabold" => Some(800),
                    "heavy" => Some(900),
                    _ => None,
                };
                let Some(n) = parsed.or(named) else {
                    return false;
                };
                style["weight"] = json!(n)
            }
            ("font", "family") => {
                if value.len() > 512
                    || !(value.starts_with("rbxasset://fonts/families/")
                        || value.starts_with("rbxassetid://"))
                {
                    return false;
                }
                style["family"] = json!(value)
            }
            ("font" | "mark" | "stroke", "transparency") => {
                let Ok(n) = value.parse::<f64>() else {
                    return false;
                };
                if !(0.0..=1.).contains(&n) {
                    return false;
                }
                if tag == "stroke" {
                    style["stroke"]["transparency"] = json!(n)
                } else if tag == "mark" {
                    style["markTransparency"] = json!(n)
                } else {
                    style["transparency"] = json!(n)
                }
            }
            ("stroke", "thickness") => {
                let Ok(n) = value.parse::<f64>() else {
                    return false;
                };
                if !(0.0..=1000.).contains(&n) {
                    return false;
                }
                style["stroke"]["thickness"] = json!(n)
            }
            ("stroke", "joins") if matches!(value, "round" | "bevel" | "miter") => {
                style["stroke"]["joins"] = json!(value)
            }
            ("stroke", "sizing") if matches!(value, "fixed" | "scaled") => {
                style["stroke"]["sizing"] = json!(value)
            }
            _ => return false,
        }
    }
    true
}
fn parse_hex_color(s: &str) -> Option<[u8; 3]> {
    if s.len() != 7 || !s.starts_with('#') {
        return None;
    }
    Some([
        u8::from_str_radix(&s[1..3], 16).ok()?,
        u8::from_str_radix(&s[3..5], 16).ok()?,
        u8::from_str_radix(&s[5..7], 16).ok()?,
    ])
}
fn increment(frame: &mut Json, key: &str) {
    let value = frame.get(key).and_then(Json::as_u64).unwrap_or(0);
    frame[key] = json!(value + 1);
}
fn parent(ctx: &WorldRef, id: &str) -> Option<String> {
    ctx.borrow().nodes.parent(id).flatten()
}
fn local_player(ctx: &WorldRef) -> Option<String> {
    ctx.borrow()
        .snapshot
        .get("local_player")
        .and_then(Json::as_str)
        .map(ToOwned::to_owned)
}
/// Class of a node without expanding a lazy shared record.
fn class(ctx: &WorldRef, id: &str) -> String {
    ctx.borrow()
        .nodes
        .class_name(id)
        .map(str::to_owned)
        .unwrap_or_default()
}
fn class_is(ctx: &WorldRef, id: &str, expected: &str) -> bool {
    ctx.borrow().nodes.class_name(id) == Some(expected)
}
fn header_name_string(ctx: &WorldRef, id: &str) -> String {
    ctx.borrow()
        .nodes
        .header_name(id)
        .map(std::borrow::Cow::into_owned)
        .unwrap_or_default()
}
fn fast_is_gui_object(ctx: &WorldRef, id: &str) -> bool {
    let known = ctx.borrow().nodes.class_name(id).map(|cls| match cls {
        "Frame" | "ScrollingFrame" | "TextLabel" | "TextButton" | "TextBox" | "ImageLabel"
        | "ImageButton" | "ViewportFrame" | "CanvasGroup" | "VideoFrame" | "GuiObject"
        | "GuiButton" => Some(true),
        "UIListLayout" | "UIGridLayout" | "UIPageLayout" | "UITableLayout" | "UIPadding"
        | "UIScale" | "UICorner" | "UIStroke" | "UISizeConstraint"
        | "UIAspectRatioConstraint" | "UITextSizeConstraint" | "UIFlexItem" | "ScreenGui"
        | "PlayerGui" | "CoreGui" | "Folder" | "Part" | "Model" => Some(false),
        _ => None,
    });
    match known.flatten() {
        Some(v) => v,
        None => world::is_a(ctx, id, "GuiObject"),
    }
}
fn shared_id_for(ctx: &WorldRef, id: &str) -> Arc<str> {
    ctx.borrow()
        .nodes
        .shared_id(id)
        .unwrap_or_else(|| Arc::from(id))
}
fn ensure_gui_props(
    ctx: &WorldRef,
    id: &str,
    shared_id: &Arc<str>,
    scratch: &mut LayoutScratch,
) -> GuiObjectLayoutProps {
    if let Some(p) = scratch.props.get(shared_id.as_ref()) {
        return *p;
    }
    let p = {
        let world = ctx.borrow();
        read_gui_object_props(&world, id)
    };
    scratch.props.insert(Arc::clone(shared_id), p);
    p
}
fn apply_scale_factor(acc: &mut f64, factor: f64) {
    if !factor.is_finite() || factor < 0.0 || !acc.is_finite() || *acc < 0.0 {
        *acc = f64::NAN;
    } else {
        *acc *= factor;
    }
}
fn ensure_modifiers(ctx: &WorldRef, id: &str, shared_id: &Arc<str>, scratch: &mut LayoutScratch) {
    if scratch.modifiers.contains_key(shared_id.as_ref()) {
        return;
    }
    let raw_children = {
        let world = ctx.borrow();
        world.live_children(id)
    };
    let mut mods = NodeModifiers::default();
    let start = scratch.gui_children_arena.len() as u32;
    for child in raw_children {
        if world::is_synthetic_attribute_holder_id(&child) {
            continue;
        }
        let child_shared = shared_id_for(ctx, &child);
        let child_cls_opt = {
            let world = ctx.borrow();
            world.nodes.class_name(&child).map(|s| match s {
                "UIScale" => 1u8,
                "UISizeConstraint" => 2,
                "UIAspectRatioConstraint" => 3,
                "UITextSizeConstraint" => 4,
                "UIPadding" => 5,
                "UIListLayout" => 6,
                "UIGridLayout" => 7,
                "UIFlexItem" => 8,
                "Frame" | "ScrollingFrame" | "TextLabel" | "TextButton" | "TextBox"
                | "ImageLabel" | "ImageButton" | "ViewportFrame" | "CanvasGroup"
                | "VideoFrame" => 9,
                "UICorner" | "UIStroke" | "UIGradient" => 10,
                "UIPageLayout" => 11,
                "UITableLayout" => 12,
                _ => 0,
            })
        };
        match child_cls_opt {
            Some(1) => {
                let s = {
                    let world = ctx.borrow();
                    read_ui_scale_value(&world, &child)
                };
                apply_scale_factor(&mut mods.ui_scale, s);
            }
            Some(2) => {
                if mods.size_constraint.is_none() {
                    let sc = {
                        let world = ctx.borrow();
                        read_ui_size_constraint_mod(&world, &child)
                    };
                    mods.size_constraint = Some(sc);
                }
            }
            Some(3) => {
                if mods.aspect_constraint.is_none() {
                    let ar = {
                        let world = ctx.borrow();
                        read_ui_aspect_ratio_mod(&world, &child)
                    };
                    mods.aspect_constraint = Some(ar);
                }
            }
            Some(4) => {
                if mods.text_size_constraint.is_none() {
                    mods.text_size_constraint = Some(child_shared);
                }
            }
            Some(5) => {
                if mods.padding.is_none() {
                    mods.padding = Some(child_shared);
                }
            }
            Some(6) => {
                if mods.list_layout.is_none() {
                    mods.list_layout = Some(child_shared);
                }
            }
            Some(7) => {
                if mods.grid_layout.is_none() {
                    mods.grid_layout = Some(child_shared);
                }
            }
            Some(8) => {
                if mods.flex_item.is_none() {
                    mods.flex_item = Some(child_shared);
                }
            }
            Some(9) => {
                scratch.gui_children_arena.push(child_shared);
            }
            Some(10) => {}
            Some(11) => {
                if mods.page_layout.is_none() {
                    mods.page_layout = Some(child_shared);
                }
            }
            Some(12) => {
                if mods.table_layout.is_none() {
                    mods.table_layout = Some(child_shared);
                }
            }
            _ => {
                if fast_is_gui_object(ctx, &child) {
                    scratch.gui_children_arena.push(child_shared.clone());
                }
                if world::is_a(ctx, &child, "UIScale") {
                    let s = {
                        let world = ctx.borrow();
                        read_ui_scale_value(&world, &child)
                    };
                    apply_scale_factor(&mut mods.ui_scale, s);
                }
                if mods.size_constraint.is_none() && world::is_a(ctx, &child, "UISizeConstraint") {
                    let sc = {
                        let world = ctx.borrow();
                        read_ui_size_constraint_mod(&world, &child)
                    };
                    mods.size_constraint = Some(sc);
                }
                if mods.aspect_constraint.is_none()
                    && world::is_a(ctx, &child, "UIAspectRatioConstraint")
                {
                    let ar = {
                        let world = ctx.borrow();
                        read_ui_aspect_ratio_mod(&world, &child)
                    };
                    mods.aspect_constraint = Some(ar);
                }
                if mods.text_size_constraint.is_none()
                    && world::is_a(ctx, &child, "UITextSizeConstraint")
                {
                    mods.text_size_constraint = Some(child_shared.clone());
                }
                if mods.padding.is_none() && world::is_a(ctx, &child, "UIPadding") {
                    mods.padding = Some(child_shared.clone());
                }
                if mods.grid_layout.is_none() && world::is_a(ctx, &child, "UIGridLayout") {
                    mods.grid_layout = Some(child_shared.clone());
                }
                if mods.list_layout.is_none() && world::is_a(ctx, &child, "UIListLayout") {
                    mods.list_layout = Some(child_shared.clone());
                }
                if mods.page_layout.is_none() && world::is_a(ctx, &child, "UIPageLayout") {
                    mods.page_layout = Some(child_shared.clone());
                }
                if mods.table_layout.is_none() && world::is_a(ctx, &child, "UITableLayout") {
                    mods.table_layout = Some(child_shared.clone());
                }
                if mods.flex_item.is_none() && world::is_a(ctx, &child, "UIFlexItem") {
                    mods.flex_item = Some(child_shared.clone());
                }
                if mods.unsupported_constraint.is_none() && world::is_a(ctx, &child, "UIConstraint")
                {
                    let c = class(ctx, &child);
                    if !matches!(
                        c.as_str(),
                        "UISizeConstraint" | "UIAspectRatioConstraint" | "UITextSizeConstraint"
                    ) {
                        mods.unsupported_constraint = Some(c.into_boxed_str());
                    }
                }
            }
        }
    }
    let end = scratch.gui_children_arena.len() as u32;
    mods.gui_children_range = (start, end);
    scratch.modifiers.insert(Arc::clone(shared_id), mods);
}
fn component(ctx: &WorldRef, id: &str, wanted: &str) -> Option<String> {
    world::children(ctx, id)
        .into_iter()
        .find(|child| world::is_a(ctx, child, wanted))
}
fn text_measure(ctx: &WorldRef, id: &str, width: f64) -> Result<[f64; 2], String> {
    let (minimum, maximum) = text_size_constraint_bounds(ctx, id, false);
    let size = number(&prop(ctx, id, "TextSize", json!(14)), 14.).clamp(minimum, maximum);
    text_measure_at_size(ctx, id, width, Some(size))
}

fn text_measure_at_size(
    ctx: &WorldRef,
    id: &str,
    width: f64,
    size: Option<f64>,
) -> Result<[f64; 2], String> {
    let text = prop(ctx, id, "Text", Json::Null)
        .as_str()
        .map(ToOwned::to_owned)
        .ok_or("text content unavailable")?;
    let rich = flag(&prop(ctx, id, "RichText", json!(false)), false);
    let (text, runs) = if rich {
        rich_text(&text).ok_or("rich text is malformed or unsupported")?
    } else {
        (text, Json::Null)
    };
    let font = prop(ctx, id, "FontFace", Json::Null)
        .get("$font")
        .cloned()
        .ok_or("text font unavailable")?;
    let base_size = number(&prop(ctx, id, "TextSize", json!(14)), 14.);
    let mut request = json!({"request_id":1,"kind":"bounds","text":text,"font":font,
        "size":base_size,"width":width,"layout_scale":size.unwrap_or(base_size) / base_size,
        "line_height":number(&prop(ctx,id,"LineHeight",json!(1)),1.)});
    if rich {
        request["runs"] = runs;
    }
    let raw = serde_json::to_vec(&request).map_err(|_| "invalid text measure request")?;
    crate::engine_text_measure::measure(&raw)
}

fn is_text_object(ctx: &WorldRef, id: &str) -> bool {
    ctx.borrow()
        .nodes
        .class_name(id)
        .is_some_and(|cls| matches!(cls, "TextLabel" | "TextButton" | "TextBox"))
}

fn measured_text_box(ctx: &WorldRef, id: &str) -> Result<([f64; 2], [f64; 2]), String> {
    let disp = {
        let world = ctx.borrow();
        DisplayInfo::from_world(&world)
    };
    let area = with_layout_scratch(|scratch| box_for_scratch(ctx, id, disp, scratch, None, 0))?;
    let scale = area.scale.max(f64::MIN_POSITIVE);
    let mut available = [area.w.max(0.0), area.h.max(0.0)];
    if let Some(padding) = component(ctx, id, "UIPadding") {
        for (axis, names) in [
            (0, ["PaddingLeft", "PaddingRight"]),
            (1, ["PaddingTop", "PaddingBottom"]),
        ] {
            let extent = available[axis];
            for name in names {
                available[axis] -= read_udim(ctx, &padding, name, extent, scale).unwrap_or(0.0);
            }
            available[axis] = available[axis].max(0.0);
        }
    }
    let scaled = read_bool(ctx, id, "TextScaled", false);
    let wrapped = scaled || read_bool(ctx, id, "TextWrapped", false);
    let width = if wrapped {
        (available[0] / scale).clamp(1.0, 32768.0)
    } else {
        0.0
    };
    let (minimum, maximum) = text_size_constraint_bounds(ctx, id, scaled);
    let mut measured = if scaled {
        let mut low = minimum.ceil() as u32;
        let mut high = maximum.floor().max(f64::from(low)) as u32;
        let mut best = text_measure_at_size(ctx, id, width, Some(f64::from(low)))?;
        while low <= high {
            let middle = low + (high - low) / 2;
            let bounds = text_measure_at_size(ctx, id, width, Some(f64::from(middle)))?;
            if bounds[0] * scale <= available[0] && bounds[1] * scale <= available[1] {
                best = bounds;
                low = middle + 1;
            } else {
                high = middle.saturating_sub(1);
            }
        }
        best
    } else {
        let size = read_f64(ctx, id, "TextSize", 14.).clamp(minimum, maximum);
        text_measure_at_size(ctx, id, width, Some(size))?
    };
    measured[0] *= area.scale;
    measured[1] *= area.scale;
    Ok((measured, available))
}

fn text_bounds(lua: &mlua::Lua, ctx: &WorldRef, id: &str) -> mlua::Result<Option<mlua::Value>> {
    if !is_text_object(ctx, id) {
        return Ok(None);
    }
    let (bounds, _) = measured_text_box(ctx, id).map_err(err)?;
    super::values::from_json(lua, &json!({"$vector2":bounds})).map(Some)
}

fn text_fits(_: &mlua::Lua, ctx: &WorldRef, id: &str) -> mlua::Result<Option<mlua::Value>> {
    if !is_text_object(ctx, id) {
        return Ok(None);
    }
    let (bounds, available) = measured_text_box(ctx, id).map_err(err)?;
    Ok(Some(mlua::Value::Boolean(
        bounds[0] <= available[0] && bounds[1] <= available[1],
    )))
}

fn readonly_text_metric(
    _: &mlua::Lua,
    ctx: &WorldRef,
    id: &str,
    _: mlua::Value,
) -> mlua::Result<bool> {
    if is_text_object(ctx, id) {
        return Err(err("TextBounds and TextFits are read-only"));
    }
    Ok(false)
}

#[cfg(test)]
fn box_for(
    ctx: &WorldRef,
    id: &str,
    display: &Json,
    cache: &mut HashMap<String, Box2>,
    _visiting: &mut HashSet<String>,
    depth: usize,
) -> Result<Box2, String> {
    if let Some(b) = cache.get(id) {
        return Ok(*b);
    }
    let disp = DisplayInfo::from_json(display);
    let b = with_layout_scratch(|scratch| {
        for (k, v) in cache.iter() {
            scratch.boxes.insert(shared_id_for(ctx, k), *v);
        }
        box_for_scratch(ctx, id, disp, scratch, None, depth)
    })?;
    cache.insert(id.into(), b);
    Ok(b)
}

fn box_for_scratch(
    ctx: &WorldRef,
    id: &str,
    display: DisplayInfo,
    scratch: &mut LayoutScratch,
    override_boxes: Option<&mut HashMap<Arc<str>, Box2>>,
    depth: usize,
) -> Result<Box2, String> {
    if let Some(ref map) = override_boxes {
        if let Some(b) = map.get(id) {
            return Ok(*b);
        }
    } else if let Some(b) = scratch.boxes.get(id) {
        return Ok(*b);
    }
    if depth > MAX_DEPTH || scratch.visiting.iter().any(|v| v.as_ref() == id) {
        return Err("GUI ancestry cycle or depth limit".into());
    }
    let shared_id = shared_id_for(ctx, id);
    scratch.visiting.push(Arc::clone(&shared_id));
    let mut override_boxes = override_boxes;
    let result = compute_box_uncached(
        ctx,
        id,
        &shared_id,
        display,
        scratch,
        override_boxes.as_deref_mut(),
        depth,
    );
    scratch.visiting.pop();
    let b = result?;
    if let Some(map) = override_boxes {
        map.insert(shared_id, b);
    } else {
        scratch.boxes.insert(shared_id, b);
    }
    Ok(b)
}

fn compute_box_uncached(
    ctx: &WorldRef,
    id: &str,
    shared_id: &Arc<str>,
    display: DisplayInfo,
    scratch: &mut LayoutScratch,
    mut override_boxes: Option<&mut HashMap<Arc<str>, Box2>>,
    depth: usize,
) -> Result<Box2, String> {
    let is_screen_gui = class_is(ctx, id, "ScreenGui");
    let mut b = Box2::default();
    if is_screen_gui {
        let attached = {
            let world = ctx.borrow();
            let p = world.nodes.parent(id).flatten();
            let lp = world.snapshot.get("local_player").and_then(Json::as_str);
            p.as_deref().is_some_and(|p| {
                let p_cls = world.nodes.class_name(p);
                p_cls == Some("CoreGui")
                    || (p_cls == Some("PlayerGui")
                        && world.nodes.parent(p).flatten().as_deref() == lp)
            })
        };
        if attached {
            ensure_modifiers(ctx, id, shared_id, scratch);
            let screen_scale = scratch
                .modifiers
                .get(shared_id.as_ref())
                .map_or(1.0, |m| m.ui_scale);
            if screen_scale < 0. || !screen_scale.is_finite() {
                return Err("invalid UIScale".into());
            }
            if let Some([w, h]) = display.size {
                let mode = {
                    let world = ctx.borrow();
                    read_prop_parsed(&world, id, "ScreenInsets", enum_value).unwrap_or_else(|| {
                        if read_prop_parsed(&world, id, "IgnoreGuiInset", Json::as_bool)
                            .unwrap_or(false)
                        {
                            1
                        } else {
                            2
                        }
                    })
                };
                let m = match mode {
                    0 => [0.; 4],
                    1 => display.device_insets,
                    2 => display.core_insets,
                    3 => display
                        .topbar_insets
                        .ok_or_else(|| String::from("TopbarSafeInsets requires host topbar area"))?,
                    _ => return Err("unknown ScreenInsets value".into()),
                };
                let c = display.core_insets;
                b = Box2 {
                    x: m[0] - c[0],
                    y: m[1] - c[1],
                    w: (w - m[0] - m[2]).max(0.),
                    h: (h - m[1] - m[3]).max(0.),
                    scale: screen_scale,
                    attached: w > 0. && h > 0.,
                    ..Box2::default()
                };
            }
        }
    } else if fast_is_gui_object(ctx, id) {
        let p = parent(ctx, id).ok_or("GUI object has no parent")?;
        let mut pb = box_for_scratch(
            ctx,
            &p,
            display,
            scratch,
            override_boxes.as_deref_mut(),
            depth + 1,
        )?;
        if !pb.attached {
            return Ok(b);
        }
        let parent_is_gui = fast_is_gui_object(ctx, &p);
        let p_shared = shared_id_for(ctx, &p);
        ensure_modifiers(ctx, &p, &p_shared, scratch);
        ensure_modifiers(ctx, id, shared_id, scratch);
        let (p_has_grid, p_has_list, p_has_page, p_has_table, p_padding) = {
            let p_mods = scratch.modifiers.get(p_shared.as_ref()).unwrap();
            (
                p_mods.grid_layout.clone(),
                p_mods.list_layout.clone(),
                p_mods.page_layout.clone(),
                p_mods.table_layout.clone(),
                p_mods.padding.clone(),
            )
        };
        let layout_count = u8::from(p_has_grid.is_some())
            + u8::from(p_has_list.is_some())
            + u8::from(p_has_page.is_some())
            + u8::from(p_has_table.is_some());
        if parent_is_gui {
            if layout_count > 1 {
                return Err("multiple content layouts are unsupported".into());
            }
            if let Some(ref unsupported) = scratch
                .modifiers
                .get(shared_id.as_ref())
                .unwrap()
                .unsupported_constraint
            {
                return Err(format!("unsupported GUI size constraint {unsupported}"));
            }
            if class_is(ctx, &p, "ScrollingFrame") && read_bool(ctx, &p, "ScrollingEnabled", true) {
                let scale = pb.scale;
                let extent = scroll_canvas_extent_scratch(ctx, &p, &p_shared, pb, scratch);
                if let Some(offset) = read_vec2(ctx, &p, "CanvasPosition") {
                    pb.x -= (offset[0] * scale).clamp(0., (extent[0] - pb.w).max(0.));
                    pb.y -= (offset[1] * scale).clamp(0., (extent[1] - pb.h).max(0.));
                }
            }
            if let Some(ref layout) = p_padding {
                let l = read_udim(ctx, layout, "PaddingLeft", pb.w, pb.scale).unwrap_or(0.);
                let r = read_udim(ctx, layout, "PaddingRight", pb.w, pb.scale).unwrap_or(0.);
                let t = read_udim(ctx, layout, "PaddingTop", pb.h, pb.scale).unwrap_or(0.);
                let bot = read_udim(ctx, layout, "PaddingBottom", pb.h, pb.scale).unwrap_or(0.);
                pb.x += l;
                pb.y += t;
                pb.w = (pb.w - l - r).max(0.);
                pb.h = (pb.h - t - bot).max(0.);
            }
        } else if layout_count > 1 {
            return Err("multiple content layouts are unsupported".into());
        }
        if pb.rotation != 0. {
            return Err("rotated GUI ancestors are unsupported".into());
        }
        let own_props = ensure_gui_props(ctx, id, shared_id, scratch);
        let (sx, sy) = own_props
            .size
            .ok_or_else(|| format!("GUI Size unavailable for {}", class(ctx, id)))?;
        let (px, py) = own_props
            .position
            .ok_or_else(|| format!("GUI Position unavailable for {}", class(ctx, id)))?;
        let anchor = own_props.anchor;
        let (own_scale, own_size_constraint, own_aspect) = {
            let mods = scratch.modifiers.get(shared_id.as_ref()).unwrap();
            (mods.ui_scale, mods.size_constraint, mods.aspect_constraint)
        };
        if own_scale < 0. || !own_scale.is_finite() {
            return Err("invalid UIScale".into());
        }
        let constraint = own_props.size_constraint;
        b.w = (sx[0] * (if constraint == 2 { pb.h } else { pb.w }) + sx[1] * pb.scale).max(0.)
            * own_scale;
        b.h = (sy[0] * (if constraint == 1 { pb.w } else { pb.h }) + sy[1] * pb.scale).max(0.)
            * own_scale;
        b.scale = pb.scale * own_scale;
        b.attached = true;
        if let Some(sc) = own_size_constraint {
            let (min, max) = sc.bounds_at_scale(b.scale);
            b.w = b.w.clamp(min[0], max[0]);
            b.h = b.h.clamp(min[1], max[1]);
        }
        let automatic = own_props.automatic_size;
        let in_grid = p_has_grid.is_some();
        if automatic != 0 && !in_grid {
            if class_is(ctx, id, "ScrollingFrame") {
                return Err("ScrollingFrame automatic sizing uses AutomaticCanvasSize".into());
            }
            b = automatic_size(
                ctx,
                id,
                shared_id,
                display,
                pb,
                (px, py),
                anchor,
                own_scale,
                automatic,
                b,
                scratch,
            )?;
        }
        if let Some(aspect) = own_aspect {
            apply_aspect_ratio_mod(aspect, &mut b.w, &mut b.h, true)?;
        }
        b.x = pb.x + px[0] * pb.w + px[1] * pb.scale - anchor[0] * b.w;
        b.y = pb.y + py[0] * pb.h + py[1] * pb.scale - anchor[1] * b.h;
        b.rotation = own_props.rotation;
        if let Some(ref grid_id) = p_has_grid {
            apply_grid_layout(
                ctx,
                &p_shared,
                grid_id,
                id,
                own_size_constraint,
                own_aspect,
                pb,
                &mut b,
                scratch,
            )?
        } else if let Some(ref list_id) = p_has_list {
            apply_list_layout(ctx, &p_shared, list_id, id, pb, &mut b, scratch)?
        } else if let Some(ref page_id) = p_has_page {
            apply_page_layout(ctx, &p_shared, page_id, id, display, pb, &mut b, scratch)?
        } else if let Some(ref table_id) = p_has_table {
            apply_table_layout(ctx, &p_shared, table_id, id, pb, &mut b, scratch)?
        } else if parent_is_gui && layout_count == 0 {
            if let Some(gp) = parent(ctx, &p) {
                let gp_shared = shared_id_for(ctx, &gp);
                ensure_modifiers(ctx, &gp, &gp_shared, scratch);
                let gp_table = scratch
                    .modifiers
                    .get(gp_shared.as_ref())
                    .and_then(|m| m.table_layout.clone());
                if let Some(table_id) = gp_table {
                    let gp_box = box_for_scratch(
                        ctx,
                        &gp,
                        display,
                        scratch,
                        override_boxes.as_deref_mut(),
                        depth + 2,
                    )?;
                    if gp_box.attached {
                        let gp_area = padded_container_area(ctx, &gp, &gp_shared, gp_box, scratch);
                        apply_table_cell_layout(
                            ctx, &gp_shared, &table_id, id, gp_area, &mut b, scratch,
                        )?;
                    }
                }
            }
        }
    }
    Ok(b)
}

fn padded_container_area(
    ctx: &WorldRef,
    container_id: &str,
    container_shared: &Arc<str>,
    mut area: Box2,
    scratch: &mut LayoutScratch,
) -> Box2 {
    if !fast_is_gui_object(ctx, container_id) {
        return area;
    }
    ensure_modifiers(ctx, container_id, container_shared, scratch);
    let pad_id = scratch
        .modifiers
        .get(container_shared.as_ref())
        .and_then(|m| m.padding.clone());
    if class_is(ctx, container_id, "ScrollingFrame")
        && read_bool(ctx, container_id, "ScrollingEnabled", true)
    {
        let scale = area.scale;
        let extent =
            scroll_canvas_extent_scratch(ctx, container_id, container_shared, area, scratch);
        if let Some(offset) = read_vec2(ctx, container_id, "CanvasPosition") {
            area.x -= (offset[0] * scale).clamp(0., (extent[0] - area.w).max(0.));
            area.y -= (offset[1] * scale).clamp(0., (extent[1] - area.h).max(0.));
        }
    }
    if let Some(ref layout) = pad_id {
        let l = read_udim(ctx, layout, "PaddingLeft", area.w, area.scale).unwrap_or(0.);
        let r = read_udim(ctx, layout, "PaddingRight", area.w, area.scale).unwrap_or(0.);
        let t = read_udim(ctx, layout, "PaddingTop", area.h, area.scale).unwrap_or(0.);
        let bot = read_udim(ctx, layout, "PaddingBottom", area.h, area.scale).unwrap_or(0.);
        area.x += l;
        area.y += t;
        area.w = (area.w - l - r).max(0.);
        area.h = (area.h - t - bot).max(0.);
    }
    area
}

#[allow(clippy::too_many_arguments)]
fn automatic_size(
    ctx: &WorldRef,
    id: &str,
    shared_id: &Arc<str>,
    display: DisplayInfo,
    parent: Box2,
    position: ([f64; 2], [f64; 2]),
    anchor: [f64; 2],
    own_scale: f64,
    automatic: i64,
    base: Box2,
    scratch: &mut LayoutScratch,
) -> Result<Box2, String> {
    let text_node = is_text_object(ctx, id);
    if text_node && read_bool(ctx, id, "TextScaled", false) {
        return Err("TextScaled with AutomaticSize is unsupported".into());
    }
    ensure_modifiers(ctx, id, shared_id, scratch);
    let (own_padding_id, own_size_constraint, children_range) = {
        let mods = scratch.modifiers.get(shared_id.as_ref()).unwrap();
        (mods.padding.clone(), mods.size_constraint, mods.gui_children_range)
    };
    let size_bounds = own_size_constraint.map(|sc| sc.bounds_at_scale(base.scale));
    let mut local = scratch.auto_boxes_pool.pop().unwrap_or_default();
    let result = (|| -> Result<Box2, String> {
        let mut candidate = base;
        let mut work = 0usize;
        let children_len = (children_range.1 - children_range.0) as usize;
        for _ in 0..64 {
            candidate.x = parent.x + position.0[0] * parent.w + position.0[1] * parent.scale
                - anchor[0] * candidate.w;
            candidate.y = parent.y + position.1[0] * parent.h + position.1[1] * parent.scale
                - anchor[1] * candidate.h;
            local.clear();
            local.insert(Arc::clone(shared_id), candidate);
            let mut area = candidate;
            let mut padding = [0.; 4];
            if let Some(ref component) = own_padding_id {
                padding[0] = read_udim(ctx, component, "PaddingLeft", area.w, area.scale)
                    .unwrap_or(0.);
                padding[1] = read_udim(ctx, component, "PaddingRight", area.w, area.scale)
                    .unwrap_or(0.);
                padding[2] =
                    read_udim(ctx, component, "PaddingTop", area.h, area.scale).unwrap_or(0.);
                padding[3] = read_udim(ctx, component, "PaddingBottom", area.h, area.scale)
                    .unwrap_or(0.);
                area.x += padding[0];
                area.y += padding[2];
                area.w = (area.w - padding[0] - padding[1]).max(0.);
                area.h = (area.h - padding[2] - padding[3]).max(0.);
            }
            let mut extent = [0.0f64; 2];
            work = work.saturating_add(children_len.max(1));
            if work > 1_000_000 {
                return Err("automatic GUI measurement work limit exceeded".into());
            }
            for idx in children_range.0..children_range.1 {
                let child = Arc::clone(&scratch.gui_children_arena[idx as usize]);
                let child_props = ensure_gui_props(ctx, &child, &child, scratch);
                if !child_props.visible {
                    continue;
                }
                let b = box_for_scratch(ctx, &child, display, scratch, Some(&mut local), 0)?;
                if b.rotation != 0. {
                    return Err("automatic sizing with rotated content is unsupported".into());
                }
                extent[0] = extent[0].max(b.x - area.x + b.w);
                extent[1] = extent[1].max(b.y - area.y + b.h);
            }
            let mut next = base;
            if automatic & 1 != 0 {
                next.w = next.w.max(extent[0] + padding[0] + padding[1]);
            }
            if automatic & 2 != 0 {
                next.h = next.h.max(extent[1] + padding[2] + padding[3]);
            }
            if text_node {
                if automatic & 1 != 0 {
                    let measured = text_measure(ctx, id, 0.)?;
                    next.w = next
                        .w
                        .max(measured[0] * base.scale + padding[0] + padding[1]);
                }
                if let Some((min, max)) = size_bounds {
                    next.w = next.w.clamp(min[0], max[0]);
                    next.h = next.h.clamp(min[1], max[1]);
                }
                if automatic & 2 != 0 {
                    let width = if read_bool(ctx, id, "TextWrapped", false) {
                        (next.w - padding[0] - padding[1]).max(0.)
                            / base.scale.max(f64::MIN_POSITIVE)
                    } else {
                        0.
                    };
                    let measured = text_measure(ctx, id, width)?;
                    next.h = next
                        .h
                        .max(measured[1] * base.scale + padding[2] + padding[3]);
                }
            }
            if let Some((min, max)) = size_bounds {
                next.w = next.w.clamp(min[0], max[0]);
                next.h = next.h.clamp(min[1], max[1]);
            }
            if (next.w - candidate.w).abs() <= 1e-5 && (next.h - candidate.h).abs() <= 1e-5 {
                next.x = parent.x + position.0[0] * parent.w + position.0[1] * parent.scale
                    - anchor[0] * next.w;
                next.y = parent.y + position.1[0] * parent.h + position.1[1] * parent.scale
                    - anchor[1] * next.h;
                return Ok(next);
            }
            candidate = next;
        }
        let _ = own_scale;
        Err("automatic GUI sizing did not converge".into())
    })();
    local.clear();
    scratch.auto_boxes_pool.push(local);
    result
}

fn area_key_bits(area: Box2) -> [u64; 5] {
    [
        area.x.to_bits(),
        area.y.to_bits(),
        area.w.to_bits(),
        area.h.to_bits(),
        area.scale.to_bits(),
    ]
}

fn apply_list_layout(
    ctx: &WorldRef,
    parent_shared: &Arc<str>,
    layout: &str,
    id: &str,
    area: Box2,
    b: &mut Box2,
    scratch: &mut LayoutScratch,
) -> Result<(), String> {
    let area_bits = area_key_bits(area);
    if let Some(solved) = scratch
        .solved_lists
        .iter()
        .find(|entry| entry.parent_id.as_ref() == parent_shared.as_ref() && entry.area_bits == area_bits)
    {
        if let Some((_, rect)) = solved.items.iter().find(|(item_id, _)| item_id.as_ref() == id) {
            b.x = rect[0];
            b.y = rect[1];
            b.w = rect[2];
            b.h = rect[3];
        }
        return Ok(());
    }
    let direction = read_enum(ctx, layout, "FillDirection", 1);
    if direction != 0 && direction != 1 {
        return Err("invalid UIListLayout.FillDirection".into());
    }
    let sort = read_enum(ctx, layout, "SortOrder", 0);
    if sort == 1 {
        return Err("UIListLayout custom sorting is unavailable".into());
    }
    let wraps = read_bool(ctx, layout, "Wraps", false);
    let horizontal = read_enum(ctx, layout, "HorizontalAlignment", 1);
    let vertical = read_enum(ctx, layout, "VerticalAlignment", 1);
    let pad = read_udim(
        ctx,
        layout,
        "Padding",
        if direction == 0 { area.w } else { area.h },
        area.scale,
    )
    .unwrap_or(0.);
    let main_flex = read_enum(
        ctx,
        layout,
        if direction == 0 {
            "HorizontalFlex"
        } else {
            "VerticalFlex"
        },
        0,
    );
    if !(0..=4).contains(&main_flex) {
        return Err("invalid UIListLayout flex mode".into());
    }
    let cross_flex_mode = read_enum(
        ctx,
        layout,
        if direction == 0 {
            "VerticalFlex"
        } else {
            "HorizontalFlex"
        },
        0,
    );
    let line_alignment = read_enum(ctx, layout, "ItemLineAlignment", 0);
    struct Item {
        id: Arc<str>,
        w: f64,
        h: f64,
        name: String,
        order: f64,
        anchor: [f64; 2],
        min: [f64; 2],
        max: [f64; 2],
        grow: f64,
        shrink: f64,
        alignment: i64,
    }
    ensure_modifiers(ctx, parent_shared, parent_shared, scratch);
    let children_range = scratch
        .modifiers
        .get(parent_shared.as_ref())
        .unwrap()
        .gui_children_range;
    let mut items = Vec::with_capacity((children_range.1 - children_range.0) as usize);
    for idx in children_range.0..children_range.1 {
        let child = Arc::clone(&scratch.gui_children_arena[idx as usize]);
        let child_props = ensure_gui_props(ctx, &child, &child, scratch);
        if !child_props.visible {
            continue;
        }
        let (sx, sy) = child_props
            .size
            .ok_or_else(|| format!("UI list child {child} has no Size"))?;
        ensure_modifiers(ctx, &child, &child, scratch);
        let (own_scale, child_sc, child_flex_id, child_aspect) = {
            let m = scratch.modifiers.get(child.as_ref()).unwrap();
            (
                m.ui_scale,
                m.size_constraint,
                m.flex_item.clone(),
                m.aspect_constraint,
            )
        };
        if own_scale < 0. || !own_scale.is_finite() {
            return Err("invalid UIScale".into());
        }
        let scale = area.scale * own_scale;
        let constraint = child_props.size_constraint;
        let mut w = (sx[0] * (if constraint == 2 { area.h } else { area.w }) + sx[1] * area.scale)
            .max(0.)
            * own_scale;
        let mut h = (sy[0] * (if constraint == 1 { area.w } else { area.h }) + sy[1] * area.scale)
            .max(0.)
            * own_scale;
        let mut min = [0., 0.];
        let mut max = [f64::INFINITY; 2];
        if let Some(sc) = child_sc {
            let (bound_min, bound_max) = sc.bounds_at_scale(scale);
            min = bound_min;
            max = bound_max;
            w = w.clamp(min[0], max[0]);
            h = h.clamp(min[1], max[1]);
        }
        if let Some(aspect) = child_aspect {
            apply_aspect_ratio_mod(aspect, &mut w, &mut h, true)?;
        }
        let mut grow = if main_flex == 1 { 1. } else { 0. };
        let mut shrink = 0.;
        let mut alignment = line_alignment;
        if alignment == 0 && cross_flex_mode != 0 {
            alignment = 4
        }
        if let Some(ref flex) = child_flex_id {
            grow = 0.;
            shrink = 0.;
            match read_enum(ctx, flex, "FlexMode", 0) {
                0 => {}
                1 => grow = 1.,
                2 => shrink = 1.,
                3 => {
                    grow = 1.;
                    shrink = 1.
                }
                4 => {
                    grow = read_f64(ctx, flex, "GrowRatio", 0.);
                    shrink = read_f64(ctx, flex, "ShrinkRatio", 0.)
                }
                _ => return Err("invalid UIFlexItem.FlexMode".into()),
            }
            let own_alignment = read_enum(ctx, flex, "ItemLineAlignment", 0);
            if own_alignment != 0 {
                alignment = own_alignment;
            }
        }
        if grow < 0. || shrink < 0. || !grow.is_finite() || !shrink.is_finite() {
            return Err("UIFlexItem ratios must be finite and nonnegative".into());
        }
        if child_aspect.is_some() {
            min = [w, h];
            max = [w, h];
        }
        let anchor = child_props.anchor;
        let name = if sort == 0 {
            header_name_string(ctx, &child)
        } else {
            String::new()
        };
        let order = child_props.layout_order;
        items.push(Item {
            id: child,
            w,
            h,
            name,
            order,
            anchor,
            min,
            max,
            grow,
            shrink,
            alignment,
        });
    }
    items.sort_by(|a, b| match sort {
        0 => a.name.cmp(&b.name),
        2 => a
            .order
            .partial_cmp(&b.order)
            .unwrap_or(std::cmp::Ordering::Equal),
        _ => std::cmp::Ordering::Equal,
    });
    let main = if direction == 0 { area.w } else { area.h };
    let cross = if direction == 0 { area.h } else { area.w };
    let mut lines: Vec<Vec<usize>> = Vec::new();
    let mut line = Vec::new();
    let mut used = 0.;
    for i in 0..items.len() {
        let size = if direction == 0 {
            items[i].w
        } else {
            items[i].h
        };
        let next = used + if line.is_empty() { 0. } else { pad } + size;
        if wraps && !line.is_empty() && next > main {
            lines.push(std::mem::take(&mut line));
            used = 0.;
        }
        used += if line.is_empty() { 0. } else { pad } + size;
        line.push(i);
    }
    if !line.is_empty() {
        lines.push(line)
    }
    for line in &lines {
        let axis = if direction == 0 { 0 } else { 1 };
        let mut total = line
            .iter()
            .map(|i| if axis == 0 { items[*i].w } else { items[*i].h })
            .sum::<f64>();
        let minimum_edges = if main_flex == 2 {
            pad
        } else if main_flex == 4 {
            2. * pad
        } else {
            0.
        };
        let mut delta = main - total - pad * (line.len().saturating_sub(1) as f64) - minimum_edges;
        for _ in 0..line.len() {
            if delta.abs() < 1e-9 {
                break;
            }
            let growing = delta > 0.;
            let weight = line
                .iter()
                .map(|i| {
                    let item = &items[*i];
                    let current = if axis == 0 { item.w } else { item.h };
                    let (lo, hi) = if axis == 0 {
                        (item.min[0], item.max[0])
                    } else {
                        (item.min[1], item.max[1])
                    };
                    if (growing && current < hi) || (!growing && current > lo) {
                        if growing {
                            item.grow
                        } else {
                            item.shrink
                        }
                    } else {
                        0.
                    }
                })
                .sum::<f64>();
            if weight <= 0. {
                break;
            }
            let mut consumed = 0.;
            for i in line {
                let item = &mut items[*i];
                let current = if axis == 0 { item.w } else { item.h };
                let rate = if growing { item.grow } else { item.shrink };
                let (lo, hi) = if axis == 0 {
                    (item.min[0], item.max[0])
                } else {
                    (item.min[1], item.max[1])
                };
                if rate <= 0. || (growing && current >= hi) || (!growing && current <= lo) {
                    continue;
                }
                let next = (current + delta * rate / weight).clamp(lo, hi);
                consumed += next - current;
                if axis == 0 {
                    item.w = next
                } else {
                    item.h = next
                }
            }
            total += consumed;
            delta -= consumed;
            let _ = total;
            if consumed.abs() < 1e-9 {
                break;
            }
        }
    }
    let mut line_cross: Vec<f64> = lines
        .iter()
        .map(|line| {
            line.iter()
                .map(|i| {
                    if direction == 0 {
                        items[*i].h
                    } else {
                        items[*i].w
                    }
                })
                .fold(0., f64::max)
        })
        .collect();
    let cross_available = if direction == 0 { area.h } else { area.w };
    let cross_flex = cross_flex_mode;
    if cross_flex == 1 && !line_cross.is_empty() {
        let count = line_cross.len();
        let free = cross_available - line_cross.iter().sum::<f64>() - pad * (count - 1) as f64;
        if free > 0. {
            let share = free / count as f64;
            for size in &mut line_cross {
                *size += share;
            }
        }
    }
    let cross_align = if direction == 0 { vertical } else { horizontal };
    let (cross_gap, cross_edge) = match cross_flex {
        2 => (
            pad.max(
                (cross_available - line_cross.iter().sum::<f64>()) / line_cross.len().max(1) as f64,
            ),
            pad.max(
                (cross_available - line_cross.iter().sum::<f64>()) / line_cross.len().max(1) as f64,
            ) * 0.5,
        ),
        3 if line_cross.len() > 1 => (
            pad.max(
                (cross_available - line_cross.iter().sum::<f64>()) / (line_cross.len() - 1) as f64,
            ),
            0.,
        ),
        4 => (
            pad.max(
                (cross_available - line_cross.iter().sum::<f64>()) / (line_cross.len() + 1) as f64,
            ),
            pad.max(
                (cross_available - line_cross.iter().sum::<f64>()) / (line_cross.len() + 1) as f64,
            ),
        ),
        _ => (pad, 0.),
    };
    let total_cross = line_cross.iter().sum::<f64>()
        + cross_gap * line_cross.len().saturating_sub(1) as f64
        + cross_edge * 2.;
    let group_cross = match cross_align {
        0 => (cross - total_cross) * 0.5,
        1 => 0.,
        _ => cross - total_cross,
    } + cross_edge;
    let mut cross_offset = group_cross;
    let mut solved_items = Vec::with_capacity(items.len());
    for (line_idx, line) in lines.iter().enumerate() {
        let item_sum = line
            .iter()
            .map(|i| {
                if direction == 0 {
                    items[*i].w
                } else {
                    items[*i].h
                }
            })
            .sum::<f64>();
        let (flow_gap, edge) = match main_flex {
            2 => (
                pad.max((main - item_sum) / line.len().max(1) as f64),
                pad.max((main - item_sum) / line.len().max(1) as f64) * 0.5,
            ),
            3 if line.len() > 1 => (pad.max((main - item_sum) / (line.len() - 1) as f64), 0.),
            4 => (
                pad.max((main - item_sum) / (line.len() + 1) as f64),
                pad.max((main - item_sum) / (line.len() + 1) as f64),
            ),
            _ => (pad, 0.),
        };
        let sum = item_sum + flow_gap * line.len().saturating_sub(1) as f64 + edge * 2.;
        let main_align = if direction == 0 { horizontal } else { vertical };
        let main_offset = if main_flex >= 2 && !(main_flex == 3 && line.len() == 1) {
            edge
        } else {
            match main_align {
                0 => (main - sum) * 0.5,
                1 => 0.,
                _ => main - sum,
            }
        };
        let mut cursor = main_offset;
        for i in line {
            let item = &items[*i];
            let mut item_w = item.w;
            let mut item_h = item.h;
            if item.alignment == 4 {
                let axis = if direction == 0 { 1 } else { 0 };
                let requested = line_cross[line_idx];
                let stretched = requested.clamp(item.min[axis], item.max[axis]);
                if direction == 0 {
                    item_h = stretched
                } else {
                    item_w = stretched
                }
            }
            let size = if direction == 0 { item_w } else { item_h };
            let child_cross = if direction == 0 { item_h } else { item_w };
            let free = line_cross[line_idx] - child_cross;
            let cross_align = if direction == 0 { vertical } else { horizontal };
            let cross_item = match item.alignment {
                0 => match cross_align {
                    0 => free * 0.5,
                    1 => 0.,
                    _ => free,
                },
                2 => free * 0.5,
                3 => free,
                4 => 0.,
                _ => 0.,
            };
            let (ix, iy) = if direction == 0 {
                (
                    area.x + cursor - item.anchor[0] * item_w,
                    area.y + cross_offset + cross_item - item.anchor[1] * item_h,
                )
            } else {
                (
                    area.x + cross_offset + cross_item - item.anchor[0] * item_w,
                    area.y + cursor - item.anchor[1] * item_h,
                )
            };
            if item.id.as_ref() == id {
                b.w = item_w;
                b.h = item_h;
                b.x = ix;
                b.y = iy;
            }
            solved_items.push((Arc::clone(&item.id), [ix, iy, item_w, item_h]));
            cursor += size + flow_gap;
        }
        cross_offset += line_cross[line_idx] + cross_gap;
    }
    if scratch.solved_lists.len() < 32 {
        scratch.solved_lists.push(SolvedListEntry {
            parent_id: Arc::clone(parent_shared),
            area_bits,
            items: solved_items,
        });
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn apply_grid_layout(
    ctx: &WorldRef,
    parent_shared: &Arc<str>,
    layout: &str,
    id: &str,
    own_sc: Option<UiSizeConstraintMod>,
    own_aspect: Option<UiAspectRatioMod>,
    area: Box2,
    b: &mut Box2,
    scratch: &mut LayoutScratch,
) -> Result<(), String> {
    let area_bits = area_key_bits(area);
    let apply_to_item = |entry: &SolvedGridEntry, b: &mut Box2| -> Result<(), String> {
        if let Some((_, main, cross, span_x, span_y)) = entry
            .items
            .iter()
            .find(|(item_id, ..)| item_id.as_ref() == id)
        {
            let (mut x, mut y) = (
                if entry.direction == 0 { *main } else { *cross },
                if entry.direction == 0 { *cross } else { *main },
            );
            let (sx_cells, sy_cells) = if entry.direction == 0 {
                (*span_x, *span_y)
            } else {
                (*span_y, *span_x)
            };
            if entry.corner & 1 != 0 {
                x = entry.columns.saturating_sub(x + sx_cells)
            }
            if entry.corner & 2 != 0 {
                y = entry.rows.saturating_sub(y + sy_cells)
            }
            let own = b.scale / area.scale.max(f64::MIN_POSITIVE);
            b.w = entry.cw * own;
            b.h = entry.ch * own;
            if let Some(sc) = own_sc {
                let (min, max) = sc.bounds_at_scale(b.scale);
                b.w = b.w.clamp(min[0], max[0]);
                b.h = b.h.clamp(min[1], max[1]);
            }
            if let Some(aspect) = own_aspect {
                apply_aspect_ratio_mod(aspect, &mut b.w, &mut b.h, false)?;
            }
            b.x = entry.start_x + x as f64 * (entry.cw + entry.px);
            b.y = entry.start_y + y as f64 * (entry.ch + entry.py);
            b.rotation = 0.;
        }
        Ok(())
    };
    if let Some(existing) = scratch
        .solved_grids
        .iter()
        .find(|entry| entry.parent_id.as_ref() == parent_shared.as_ref() && entry.area_bits == area_bits)
    {
        return apply_to_item(existing, b);
    }
    let (cell_x, cell_y) = {
        let world = ctx.borrow();
        if world.nodes.contains_key(layout) {
            match read_prop_parsed(&world, layout, "CellSize", udim2) {
                Some(v) => Some(v),
                None => {
                    if read_prop_parsed(&world, layout, "CellSize", |_| Some(())).is_some() {
                        None
                    } else {
                        Some(([0., 100.], [0., 100.]))
                    }
                }
            }
        } else {
            None
        }
    }
    .ok_or("invalid grid CellSize")?;
    let (pad_x, pad_y) = {
        let world = ctx.borrow();
        match read_prop_parsed(&world, layout, "CellPadding", udim2) {
            Some(v) => Some(v),
            None => {
                if read_prop_parsed(&world, layout, "CellPadding", |_| Some(())).is_some() {
                    None
                } else {
                    Some(([0., 5.], [0., 5.]))
                }
            }
        }
    }
    .ok_or("invalid grid CellPadding")?;
    let cw = (cell_x[0] * area.w + cell_x[1] * area.scale).max(0.);
    let ch = (cell_y[0] * area.h + cell_y[1] * area.scale).max(0.);
    let px = pad_x[0] * area.w + pad_x[1] * area.scale;
    let py = pad_y[0] * area.h + pad_y[1] * area.scale;
    if ![cw, ch, px, py].iter().all(|v| v.is_finite()) {
        return Err("nonfinite grid geometry".into());
    }
    let direction = read_enum(ctx, layout, "FillDirection", 0);
    if direction != 0 && direction != 1 {
        return Err("invalid grid FillDirection".into());
    }
    let corner = read_enum(ctx, layout, "StartCorner", 0);
    let sort = read_enum(ctx, layout, "SortOrder", 2);
    if sort == 1 {
        return Err("UIGridLayout custom sorting is unavailable".into());
    }
    let limit = read_f64(ctx, layout, "FillDirectionMaxCells", 0.);
    if !limit.is_finite() || limit < 0. || limit.fract() != 0. || limit > 1_000_000. {
        return Err("invalid FillDirectionMaxCells".into());
    }
    struct Item {
        id: Arc<str>,
        name: String,
        order: f64,
        span_x: usize,
        span_y: usize,
        coord: (usize, usize),
    }
    ensure_modifiers(ctx, parent_shared, parent_shared, scratch);
    let children_range = scratch
        .modifiers
        .get(parent_shared.as_ref())
        .unwrap()
        .gui_children_range;
    let mut items = Vec::with_capacity((children_range.1 - children_range.0) as usize);
    for idx in children_range.0..children_range.1 {
        let child = Arc::clone(&scratch.gui_children_arena[idx as usize]);
        let child_props = ensure_gui_props(ctx, &child, &child, scratch);
        if !child_props.visible {
            continue;
        }
        ensure_modifiers(ctx, &child, &child, scratch);
        let (own_scale, child_sc) = {
            let m = scratch.modifiers.get(child.as_ref()).unwrap();
            (m.ui_scale, m.size_constraint)
        };
        if own_scale < 0. || !own_scale.is_finite() {
            return Err("invalid UIScale".into());
        }
        let (mut sx, mut sy) = (1usize, 1usize);
        let child_scale = area.scale * own_scale;
        if let Some(sc) = child_sc {
            let (min, _) = sc.bounds_at_scale(child_scale);
            let span = |required: f64, size: f64, gap: f64| -> Result<usize, String> {
                if required <= size {
                    return Ok(1);
                }
                if size + gap <= 0. {
                    return Err("grid span requires positive cell stride".into());
                }
                let cells = ((required + gap) / (size + gap)).ceil();
                if !cells.is_finite() || cells > 1_000_000. {
                    return Err("grid span exceeds limit".into());
                }
                Ok(cells.max(1.) as usize)
            };
            sx = span(min[0], cw, px)?;
            sy = span(min[1], ch, py)?;
        }
        let name = if sort == 0 {
            header_name_string(ctx, &child)
        } else {
            String::new()
        };
        let order = child_props.layout_order;
        items.push(Item {
            id: child,
            name,
            order,
            span_x: sx,
            span_y: sy,
            coord: (0, 0),
        });
    }
    items.sort_by(|a, b| match sort {
        0 => a.name.cmp(&b.name),
        2 => a
            .order
            .partial_cmp(&b.order)
            .unwrap_or(std::cmp::Ordering::Equal),
        _ => std::cmp::Ordering::Equal,
    });
    let main_size = if direction == 0 { area.w } else { area.h };
    let cell_main = if direction == 0 { cw } else { ch };
    let gap_main = if direction == 0 { px } else { py };
    let total_main = items
        .iter()
        .map(|i| if direction == 0 { i.span_x } else { i.span_y })
        .sum::<usize>()
        .max(1);
    let fit = if cell_main + gap_main > 0. {
        ((main_size + gap_main) / (cell_main + gap_main))
            .floor()
            .max(1.) as usize
    } else {
        total_main
    };
    let mut capacity = fit.min(total_main).max(1);
    if limit > 0. {
        capacity = capacity.min(limit as usize)
    }
    scratch.grid_occupancy.clear();
    let mut grid_rows = 0usize;
    let mut count = 0usize;
    let mut used_main = 0usize;
    let mut used_cross = 0usize;
    for item in &mut items {
        let (sm, sc) = if direction == 0 {
            (item.span_x, item.span_y)
        } else {
            (item.span_y, item.span_x)
        };
        if sm > capacity {
            return Err("grid cell span exceeds fill capacity".into());
        }
        let mut found = None;
        let mut attempts = 0usize;
        'search: for cross in 0..1_000_000usize {
            for main in 0..=capacity - sm {
                attempts += 1;
                if attempts > 2_000_000 {
                    return Err("grid packing work limit exceeded".into());
                }
                let mut free = true;
                for y in cross..cross + sc {
                    if y >= grid_rows {
                        break;
                    }
                    let row_base = y * capacity;
                    for x in main..main + sm {
                        if scratch.grid_occupancy[row_base + x] {
                            free = false;
                            break;
                        }
                    }
                    if !free {
                        break;
                    }
                }
                if free {
                    found = Some((main, cross));
                    break 'search;
                }
            }
        }
        let (main, cross) = found.ok_or("grid cell count exceeds layout limit")?;
        let needed_rows = cross + sc;
        count = count.max(needed_rows.saturating_mul(capacity));
        if count > 2_000_000 {
            return Err("grid cell budget exceeded".into());
        }
        if needed_rows > grid_rows {
            scratch.grid_occupancy.resize(needed_rows * capacity, false);
            grid_rows = needed_rows;
        }
        for y in cross..cross + sc {
            let row_base = y * capacity;
            for x in main..main + sm {
                scratch.grid_occupancy[row_base + x] = true;
            }
        }
        item.coord = (main, cross);
        used_main = used_main.max(main + sm);
        used_cross = used_cross.max(cross + sc);
    }
    let columns = if direction == 0 {
        used_main
    } else {
        used_cross
    };
    let rows = if direction == 0 {
        used_cross
    } else {
        used_main
    };
    let width = if columns == 0 {
        0.
    } else {
        (columns as f64 - 1.) * (cw + px) + cw
    };
    let height = if rows == 0 {
        0.
    } else {
        (rows as f64 - 1.) * (ch + py) + ch
    };
    let h_align = read_enum(ctx, layout, "HorizontalAlignment", 1);
    let v_align = read_enum(ctx, layout, "VerticalAlignment", 1);
    let align = |mode: i64, free: f64| {
        if mode == 0 {
            free * 0.5
        } else if mode == 2 {
            free
        } else {
            0.
        }
    };
    let start_x = area.x + align(h_align, area.w - width);
    let start_y = area.y + align(v_align, area.h - height);
    let entry = SolvedGridEntry {
        parent_id: Arc::clone(parent_shared),
        area_bits,
        cw,
        ch,
        px,
        py,
        start_x,
        start_y,
        columns,
        rows,
        direction,
        corner,
        items: items
            .into_iter()
            .map(|item| (item.id, item.coord.0, item.coord.1, item.span_x, item.span_y))
            .collect(),
    };
    apply_to_item(&entry, b)?;
    if scratch.solved_grids.len() < 32 {
        scratch.solved_grids.push(entry);
    }
    Ok(())
}

fn resolve_gui_child_size_for_layout(
    ctx: &WorldRef,
    child: &Arc<str>,
    display: DisplayInfo,
    area: Box2,
    scratch: &mut LayoutScratch,
) -> Result<(f64, f64), String> {
    let child_props = ensure_gui_props(ctx, child, child, scratch);
    let (sx, sy) = child_props
        .size
        .ok_or_else(|| format!("GUI Size unavailable for {}", class(ctx, child)))?;
    let (px, py) = child_props
        .position
        .ok_or_else(|| format!("GUI Position unavailable for {}", class(ctx, child)))?;
    ensure_modifiers(ctx, child, child, scratch);
    let (own_scale, own_sc, own_aspect) = {
        let m = scratch.modifiers.get(child.as_ref()).unwrap();
        (m.ui_scale, m.size_constraint, m.aspect_constraint)
    };
    if own_scale < 0. || !own_scale.is_finite() {
        return Err("invalid UIScale".into());
    }
    let constraint = child_props.size_constraint;
    let mut b = Box2 {
        w: (sx[0] * (if constraint == 2 { area.h } else { area.w }) + sx[1] * area.scale)
            .max(0.)
            * own_scale,
        h: (sy[0] * (if constraint == 1 { area.w } else { area.h }) + sy[1] * area.scale)
            .max(0.)
            * own_scale,
        scale: area.scale * own_scale,
        attached: true,
        ..Box2::default()
    };
    if let Some(sc) = own_sc {
        let (min, max) = sc.bounds_at_scale(b.scale);
        b.w = b.w.clamp(min[0], max[0]);
        b.h = b.h.clamp(min[1], max[1]);
    }
    if child_props.automatic_size != 0 {
        if class_is(ctx, child, "ScrollingFrame") {
            return Err("ScrollingFrame automatic sizing uses AutomaticCanvasSize".into());
        }
        b = automatic_size(
            ctx,
            child,
            child,
            display,
            area,
            (px, py),
            child_props.anchor,
            own_scale,
            child_props.automatic_size,
            b,
            scratch,
        )?;
    }
    if let Some(aspect) = own_aspect {
        apply_aspect_ratio_mod(aspect, &mut b.w, &mut b.h, true)?;
    }
    Ok((b.w, b.h))
}

#[allow(clippy::too_many_arguments)]
fn apply_page_layout(
    ctx: &WorldRef,
    parent_shared: &Arc<str>,
    layout: &str,
    id: &str,
    display: DisplayInfo,
    area: Box2,
    b: &mut Box2,
    scratch: &mut LayoutScratch,
) -> Result<(), String> {
    let area_bits = area_key_bits(area);
    if let Some(solved) = scratch
        .solved_pages
        .iter()
        .find(|entry| entry.parent_id.as_ref() == parent_shared.as_ref() && entry.area_bits == area_bits)
    {
        if let Some((_, rect)) = solved.items.iter().find(|(item_id, _)| item_id.as_ref() == id) {
            b.x = rect[0];
            b.y = rect[1];
            b.w = rect[2];
            b.h = rect[3];
            b.rotation = 0.;
        }
        return Ok(());
    }
    let direction = read_enum(ctx, layout, "FillDirection", 0);
    if direction != 0 && direction != 1 {
        return Err("invalid UIPageLayout.FillDirection".into());
    }
    let sort = read_enum(ctx, layout, "SortOrder", 0);
    if sort == 1 {
        return Err("UIPageLayout custom sorting is unavailable".into());
    }
    let h_align = read_enum(ctx, layout, "HorizontalAlignment", 1);
    let v_align = read_enum(ctx, layout, "VerticalAlignment", 1);
    let pad = read_udim(
        ctx,
        layout,
        "Padding",
        if direction == 0 { area.w } else { area.h },
        area.scale,
    )
    .unwrap_or(0.);

    struct PageItem {
        id: Arc<str>,
        w: f64,
        h: f64,
        name: String,
        order: f64,
    }

    ensure_modifiers(ctx, parent_shared, parent_shared, scratch);
    let children_range = scratch
        .modifiers
        .get(parent_shared.as_ref())
        .unwrap()
        .gui_children_range;
    let mut items = Vec::with_capacity((children_range.1 - children_range.0) as usize);
    for idx in children_range.0..children_range.1 {
        let child = Arc::clone(&scratch.gui_children_arena[idx as usize]);
        let child_props = ensure_gui_props(ctx, &child, &child, scratch);
        if !child_props.visible {
            continue;
        }
        let (w, h) = resolve_gui_child_size_for_layout(ctx, &child, display, area, scratch)?;
        let name = if sort == 0 {
            header_name_string(ctx, &child)
        } else {
            String::new()
        };
        items.push(PageItem {
            id: child,
            w,
            h,
            name,
            order: child_props.layout_order,
        });
    }
    items.sort_by(|a, b| match sort {
        0 => a.name.cmp(&b.name),
        2 => a
            .order
            .partial_cmp(&b.order)
            .unwrap_or(std::cmp::Ordering::Equal),
        _ => std::cmp::Ordering::Equal,
    });

    let mut solved_items = Vec::with_capacity(items.len());
    if !items.is_empty() {
        let active_idx = {
            let world = ctx.borrow();
            if !world.nodes.is_materialized(layout) {
                0
            } else {
                let saved_id = read_prop_parsed(&world, layout, "__rove_current_page", |v| {
                    v.as_str().map(str::to_owned)
                });
                if let Some(ref sid) = saved_id {
                    if let Some(pos) = items.iter().position(|it| it.id.as_ref() == sid.as_str()) {
                        pos
                    } else {
                        let saved_idx = read_prop_parsed(
                            &world,
                            layout,
                            "__rove_current_page_index",
                            Json::as_u64,
                        )
                        .unwrap_or(0) as usize;
                        saved_idx.min(items.len() - 1)
                    }
                } else {
                    0
                }
            }
        };

        let mut rel = Vec::with_capacity(items.len());
        let mut cursor = 0.0;
        for i in 0..items.len() {
            if i > 0 {
                let prev_main = if direction == 0 {
                    items[i - 1].w
                } else {
                    items[i - 1].h
                };
                cursor += prev_main + pad;
            }
            rel.push(cursor);
        }

        let align_offset = |mode: i64, free: f64| match mode {
            0 => free * 0.5,
            2 => free,
            _ => 0.0,
        };
        let main_align = if direction == 0 { h_align } else { v_align };
        let cross_align = if direction == 0 { v_align } else { h_align };
        let area_main = if direction == 0 { area.w } else { area.h };
        let area_cross = if direction == 0 { area.h } else { area.w };
        let active_main = if direction == 0 {
            items[active_idx].w
        } else {
            items[active_idx].h
        };
        let active_origin = align_offset(main_align, area_main - active_main);
        let active_rel = rel[active_idx];

        for (i, item) in items.iter().enumerate() {
            let main_pos = active_origin + (rel[i] - active_rel);
            let cross_size = if direction == 0 { item.h } else { item.w };
            let cross_pos = align_offset(cross_align, area_cross - cross_size);
            let (ix, iy) = if direction == 0 {
                (area.x + main_pos, area.y + cross_pos)
            } else {
                (area.x + cross_pos, area.y + main_pos)
            };
            if item.id.as_ref() == id {
                b.x = ix;
                b.y = iy;
                b.w = item.w;
                b.h = item.h;
                b.rotation = 0.;
            }
            solved_items.push((Arc::clone(&item.id), [ix, iy, item.w, item.h]));
        }
    }

    if scratch.solved_pages.len() < 32 {
        scratch.solved_pages.push(SolvedPageEntry {
            parent_id: Arc::clone(parent_shared),
            area_bits,
            items: solved_items,
        });
    }
    Ok(())
}

fn solve_table_entry<'a>(
    ctx: &WorldRef,
    parent_shared: &Arc<str>,
    layout: &str,
    area: Box2,
    scratch: &'a mut LayoutScratch,
) -> Result<&'a SolvedTableEntry, String> {
    let area_bits = area_key_bits(area);
    if let Some(pos) = scratch
        .solved_tables
        .iter()
        .position(|e| e.parent_id.as_ref() == parent_shared.as_ref() && e.area_bits == area_bits)
    {
        return Ok(&scratch.solved_tables[pos]);
    }
    let major_axis = read_enum(ctx, layout, "MajorAxis", 0);
    if major_axis != 0 && major_axis != 1 {
        return Err("invalid UITableLayout.MajorAxis".into());
    }
    let direction = read_enum(ctx, layout, "FillDirection", 1);
    if direction != 0 && direction != 1 {
        return Err("invalid UITableLayout.FillDirection".into());
    }
    let sort = read_enum(ctx, layout, "SortOrder", 0);
    if sort == 1 {
        return Err("UITableLayout custom sorting is unavailable".into());
    }
    let fill_cols = read_bool(ctx, layout, "FillEmptySpaceColumns", false);
    let fill_rows = read_bool(ctx, layout, "FillEmptySpaceRows", false);
    let h_align = read_enum(ctx, layout, "HorizontalAlignment", 1);
    let v_align = read_enum(ctx, layout, "VerticalAlignment", 1);
    let (pad_x_udim, pad_y_udim) = {
        let world = ctx.borrow();
        read_prop_parsed(&world, layout, "Padding", udim2).unwrap_or(([0., 0.], [0., 0.]))
    };
    let pad_x = pad_x_udim[0] * area.w + pad_x_udim[1] * area.scale;
    let pad_y = pad_y_udim[0] * area.h + pad_y_udim[1] * area.scale;

    struct CellSpec {
        id: Arc<str>,
        w: f64,
        h: f64,
        min: [f64; 2],
        max: [f64; 2],
        name: String,
        order: f64,
    }
    struct MajorSpec {
        id: Arc<str>,
        authored_w: f64,
        authored_h: f64,
        name: String,
        order: f64,
        cells: Vec<CellSpec>,
    }

    ensure_modifiers(ctx, parent_shared, parent_shared, scratch);
    let major_range = scratch
        .modifiers
        .get(parent_shared.as_ref())
        .unwrap()
        .gui_children_range;
    let major_ids: Vec<Arc<str>> = (major_range.0..major_range.1)
        .map(|i| Arc::clone(&scratch.gui_children_arena[i as usize]))
        .collect();

    let mut majors = Vec::with_capacity(major_ids.len());
    for major_id in major_ids {
        let major_props = ensure_gui_props(ctx, &major_id, &major_id, scratch);
        if !major_props.visible {
            continue;
        }
        let (msx, msy) = major_props.size.unwrap_or(([0., 0.], [0., 0.]));
        ensure_modifiers(ctx, &major_id, &major_id, scratch);
        let (major_own_scale, cell_range) = {
            let m = scratch.modifiers.get(major_id.as_ref()).unwrap();
            (m.ui_scale, m.gui_children_range)
        };
        if major_own_scale < 0. || !major_own_scale.is_finite() {
            return Err("invalid UIScale".into());
        }
        let major_scale = area.scale * major_own_scale;
        let mc = major_props.size_constraint;
        let authored_w =
            (msx[0] * (if mc == 2 { area.h } else { area.w }) + msx[1] * area.scale).max(0.)
                * major_own_scale;
        let authored_h =
            (msy[0] * (if mc == 1 { area.w } else { area.h }) + msy[1] * area.scale).max(0.)
                * major_own_scale;

        let cell_ids: Vec<Arc<str>> = (cell_range.0..cell_range.1)
            .map(|i| Arc::clone(&scratch.gui_children_arena[i as usize]))
            .collect();
        let mut cells = Vec::with_capacity(cell_ids.len());
        for cell_id in cell_ids {
            let cell_props = ensure_gui_props(ctx, &cell_id, &cell_id, scratch);
            if !cell_props.visible {
                continue;
            }
            let (csx, csy) = cell_props.size.unwrap_or(([0., 0.], [0., 0.]));
            ensure_modifiers(ctx, &cell_id, &cell_id, scratch);
            let (cell_own_scale, cell_sc, cell_aspect) = {
                let cm = scratch.modifiers.get(cell_id.as_ref()).unwrap();
                (cm.ui_scale, cm.size_constraint, cm.aspect_constraint)
            };
            if cell_own_scale < 0. || !cell_own_scale.is_finite() {
                return Err("invalid UIScale".into());
            }
            let cell_scale = major_scale * cell_own_scale;
            let cc = cell_props.size_constraint;
            let mut cw =
                (csx[0] * (if cc == 2 { area.h } else { area.w }) + csx[1] * major_scale).max(0.)
                    * cell_own_scale;
            let mut ch =
                (csy[0] * (if cc == 1 { area.w } else { area.h }) + csy[1] * major_scale).max(0.)
                    * cell_own_scale;
            let mut min = [0., 0.];
            let mut max = [f64::INFINITY; 2];
            if let Some(sc) = cell_sc {
                let (bmin, bmax) = sc.bounds_at_scale(cell_scale);
                min = bmin;
                max = bmax;
                cw = cw.clamp(min[0], max[0]);
                ch = ch.clamp(min[1], max[1]);
            }
            if let Some(aspect) = cell_aspect {
                apply_aspect_ratio_mod(aspect, &mut cw, &mut ch, true)?;
                min = [cw, ch];
                max = [cw, ch];
            }
            let name = if sort == 0 {
                header_name_string(ctx, &cell_id)
            } else {
                String::new()
            };
            cells.push(CellSpec {
                id: cell_id,
                w: cw,
                h: ch,
                min,
                max,
                name,
                order: cell_props.layout_order,
            });
        }
        cells.sort_by(|a, b| match sort {
            0 => a.name.cmp(&b.name),
            2 => a
                .order
                .partial_cmp(&b.order)
                .unwrap_or(std::cmp::Ordering::Equal),
            _ => std::cmp::Ordering::Equal,
        });
        let name = if sort == 0 {
            header_name_string(ctx, &major_id)
        } else {
            String::new()
        };
        majors.push(MajorSpec {
            id: major_id,
            authored_w,
            authored_h,
            name,
            order: major_props.layout_order,
            cells,
        });
    }
    majors.sort_by(|a, b| match sort {
        0 => a.name.cmp(&b.name),
        2 => a
            .order
            .partial_cmp(&b.order)
            .unwrap_or(std::cmp::Ordering::Equal),
        _ => std::cmp::Ordering::Equal,
    });

    let (num_rows, num_cols) = if major_axis == 0 {
        (
            majors.len(),
            majors.iter().map(|m| m.cells.len()).max().unwrap_or(0),
        )
    } else {
        (
            majors.iter().map(|m| m.cells.len()).max().unwrap_or(0),
            majors.len(),
        )
    };

    let mut col_widths = vec![0.0f64; num_cols];
    let mut row_heights = vec![0.0f64; num_rows];
    if major_axis == 0 {
        for (r, row) in majors.iter().enumerate() {
            if row.cells.is_empty() {
                row_heights[r] = row.authored_h;
            }
            for (c, cell) in row.cells.iter().enumerate() {
                col_widths[c] = col_widths[c].max(cell.w);
                row_heights[r] = row_heights[r].max(cell.h);
            }
        }
    } else {
        for (c, col) in majors.iter().enumerate() {
            if col.cells.is_empty() {
                col_widths[c] = col.authored_w;
            }
            for (r, cell) in col.cells.iter().enumerate() {
                col_widths[c] = col_widths[c].max(cell.w);
                row_heights[r] = row_heights[r].max(cell.h);
            }
        }
    }

    let base_w =
        col_widths.iter().sum::<f64>() + pad_x * num_cols.saturating_sub(1) as f64;
    if fill_cols && num_cols > 0 && area.w > base_w {
        let extra = (area.w - base_w) / num_cols as f64;
        for cw in &mut col_widths {
            *cw += extra;
        }
    }
    let base_h =
        row_heights.iter().sum::<f64>() + pad_y * num_rows.saturating_sub(1) as f64;
    if fill_rows && num_rows > 0 && area.h > base_h {
        let extra = (area.h - base_h) / num_rows as f64;
        for rh in &mut row_heights {
            *rh += extra;
        }
    }

    let total_w =
        col_widths.iter().sum::<f64>() + pad_x * num_cols.saturating_sub(1) as f64;
    let total_h =
        row_heights.iter().sum::<f64>() + pad_y * num_rows.saturating_sub(1) as f64;
    let align_offset = |mode: i64, free: f64| match mode {
        0 => free * 0.5,
        2 => free,
        _ => 0.0,
    };
    let start_x = area.x + align_offset(h_align, area.w - total_w);
    let start_y = area.y + align_offset(v_align, area.h - total_h);

    let mut col_x = Vec::with_capacity(num_cols);
    let mut cx = start_x;
    for &cw in &col_widths {
        col_x.push(cx);
        cx += cw + pad_x;
    }
    let mut row_y = Vec::with_capacity(num_rows);
    let mut ry = start_y;
    for &rh in &row_heights {
        row_y.push(ry);
        ry += rh + pad_y;
    }

    let mut major_items = Vec::with_capacity(majors.len());
    let mut cell_items = Vec::new();
    if major_axis == 0 {
        for (r, row) in majors.iter().enumerate() {
            major_items.push((
                Arc::clone(&row.id),
                [start_x, row_y[r], total_w, row_heights[r]],
            ));
            for (c, cell) in row.cells.iter().enumerate() {
                let cw = if fill_cols {
                    col_widths[c].clamp(cell.min[0], cell.max[0])
                } else {
                    cell.w
                };
                let ch = if fill_rows {
                    row_heights[r].clamp(cell.min[1], cell.max[1])
                } else {
                    cell.h
                };
                cell_items.push((Arc::clone(&cell.id), [col_x[c], row_y[r], cw, ch]));
            }
        }
    } else {
        for (c, col) in majors.iter().enumerate() {
            major_items.push((
                Arc::clone(&col.id),
                [col_x[c], start_y, col_widths[c], total_h],
            ));
            for (r, cell) in col.cells.iter().enumerate() {
                let cw = if fill_cols {
                    col_widths[c].clamp(cell.min[0], cell.max[0])
                } else {
                    cell.w
                };
                let ch = if fill_rows {
                    row_heights[r].clamp(cell.min[1], cell.max[1])
                } else {
                    cell.h
                };
                cell_items.push((Arc::clone(&cell.id), [col_x[c], row_y[r], cw, ch]));
            }
        }
    }

    if scratch.solved_tables.len() >= 32 {
        scratch.solved_tables.remove(0);
    }
    scratch.solved_tables.push(SolvedTableEntry {
        parent_id: Arc::clone(parent_shared),
        area_bits,
        major_items,
        cell_items,
    });
    Ok(scratch.solved_tables.last().unwrap())
}

fn apply_table_layout(
    ctx: &WorldRef,
    parent_shared: &Arc<str>,
    layout: &str,
    id: &str,
    area: Box2,
    b: &mut Box2,
    scratch: &mut LayoutScratch,
) -> Result<(), String> {
    let solved = solve_table_entry(ctx, parent_shared, layout, area, scratch)?;
    if let Some((_, rect)) = solved
        .major_items
        .iter()
        .find(|(item_id, _)| item_id.as_ref() == id)
    {
        b.x = rect[0];
        b.y = rect[1];
        b.w = rect[2];
        b.h = rect[3];
        b.rotation = 0.;
    }
    Ok(())
}

fn apply_table_cell_layout(
    ctx: &WorldRef,
    table_parent_shared: &Arc<str>,
    layout: &str,
    id: &str,
    area: Box2,
    b: &mut Box2,
    scratch: &mut LayoutScratch,
) -> Result<(), String> {
    let solved = solve_table_entry(ctx, table_parent_shared, layout, area, scratch)?;
    if let Some((_, rect)) = solved
        .cell_items
        .iter()
        .find(|(item_id, _)| item_id.as_ref() == id)
    {
        b.x = rect[0];
        b.y = rect[1];
        b.w = rect[2];
        b.h = rect[3];
        b.rotation = 0.;
    }
    Ok(())
}

pub fn is_visible(ctx: &WorldRef, id: &str) -> bool {
    let world = ctx.borrow();
    let local_player_id = world.snapshot.get("local_player").and_then(Json::as_str);
    let mut cur_owned: Option<String> = None;
    let mut seen = 0;
    loop {
        let n = cur_owned.as_deref().unwrap_or(id);
        if seen >= MAX_DEPTH {
            return false;
        }
        seen += 1;
        if !read_prop_parsed(&world, n, "Visible", Json::as_bool).unwrap_or(true)
            || !read_prop_parsed(&world, n, "Enabled", Json::as_bool).unwrap_or(true)
        {
            return false;
        }
        let Some(cls) = world.nodes.class_name(n) else {
            return false;
        };
        if cls == "CoreGui" {
            return true;
        }
        if cls == "PlayerGui" {
            return world.nodes.parent(n).flatten().as_deref() == local_player_id;
        }
        match world.nodes.parent(n).flatten() {
            Some(next) => cur_owned = Some(next),
            None => return false,
        }
    }
}
pub fn layout_bounds(ctx: &WorldRef, id: &str) -> Result<[f64; 5], String> {
    if !fast_is_gui_object(ctx, id) {
        return Err("target is not a GuiObject".into());
    }
    let disp = DisplayInfo::from_world(&ctx.borrow());
    let b = with_layout_scratch(|scratch| box_for_scratch(ctx, id, disp, scratch, None, 0))?;
    if !b.attached {
        return Err("GUI target is not attached to the local display".into());
    }
    Ok([b.x, b.y, b.w, b.h, b.rotation])
}
/// Apply physical pixel deltas to a local ScrollingFrame and return the
/// portion consumed after axis and canvas-bound clamping.
pub fn scroll_by(ctx: &WorldRef, id: &str, delta: [f64; 2]) -> Result<[f64; 2], String> {
    if !class_is(ctx, id, "ScrollingFrame") {
        return Err("scroll target must be a ScrollingFrame".into());
    }
    if delta.iter().any(|v| !v.is_finite() || v.abs() > 4096.) {
        return Err("scroll delta must be finite and bounded".into());
    }
    if !read_bool(ctx, id, "ScrollingEnabled", true) {
        return Ok([0., 0.]);
    }
    let disp = DisplayInfo::from_world(&ctx.borrow());
    let (outer, canvas) = with_layout_scratch(|scratch| -> Result<(Box2, [f64; 2]), String> {
        let outer = box_for_scratch(ctx, id, disp, scratch, None, 0)?;
        if !outer.attached || outer.scale <= 0. {
            return Ok((outer, [0., 0.]));
        }
        let shared = shared_id_for(ctx, id);
        let canvas = scroll_canvas_extent_scratch(ctx, id, &shared, outer, scratch);
        Ok((outer, canvas))
    })?;
    if !outer.attached || outer.scale <= 0. {
        return Ok([0., 0.]);
    }
    let (enabled_x, enabled_y) = {
        let world = ctx.borrow();
        read_prop_parsed(&world, id, "ScrollingDirection", |v| Some(scrolling_axes(v)))
            .unwrap_or((true, true))
    };
    let bar = read_f64(ctx, id, "ScrollBarThickness", 12.).max(0.) * outer.scale;
    let mut window = [outer.w, outer.h];
    let (mut hbar, mut vbar) = (false, false);
    for _ in 0..4 {
        window = [
            (outer.w - if vbar { bar } else { 0. }).max(0.),
            (outer.h - if hbar { bar } else { 0. }).max(0.),
        ];
        let next_h = enabled_x && canvas[0] > window[0];
        let next_v = enabled_y && canvas[1] > window[1];
        if next_h == hbar && next_v == vbar {
            break;
        }
        hbar = next_h;
        vbar = next_v;
    }
    let can_x = enabled_x && canvas[0] > window[0];
    let can_y = enabled_y && canvas[1] > window[1];
    let before = read_vec2(ctx, id, "CanvasPosition").unwrap_or([0.; 2]);
    let after = [
        if can_x {
            (before[0] + delta[0] / outer.scale)
                .clamp(0., ((canvas[0] - window[0]) / outer.scale).max(0.))
        } else {
            0.
        },
        if can_y {
            (before[1] + delta[1] / outer.scale)
                .clamp(0., ((canvas[1] - window[1]) / outer.scale).max(0.))
        } else {
            0.
        },
    ];
    let consumed = [
        (after[0] - before[0]) * outer.scale,
        (after[1] - before[1]) * outer.scale,
    ];
    if after != before {
        let mut world = ctx.borrow_mut();
        let data = world.nodes.data_mut(id).ok_or("scroll target disappeared")?;
        data.local_overrides
            .insert("CanvasPosition".into(), json!({"$vector2":after}));
    }
    Ok(consumed)
}

struct GuiSelectionState {
    auto_select_gui_enabled: bool,
    selected_object: Option<String>,
}

impl Default for GuiSelectionState {
    fn default() -> Self {
        Self {
            auto_select_gui_enabled: true,
            selected_object: None,
        }
    }
}

type GuiSelectionStates =
    Rc<RefCell<HashMap<usize, (Weak<RefCell<world::World>>, GuiSelectionState)>>>;

fn with_gui_selection_state<R>(
    lua: &mlua::Lua,
    ctx: &WorldRef,
    f: impl FnOnce(&mut GuiSelectionState) -> R,
) -> R {
    if lua.app_data_ref::<GuiSelectionStates>().is_none() {
        lua.set_app_data(GuiSelectionStates::default());
    }
    let states = lua
        .app_data_ref::<GuiSelectionStates>()
        .expect("GuiSelectionState installed")
        .clone();
    let mut states = states.borrow_mut();
    states.retain(|_, (world, _)| world.strong_count() > 0);
    let key = Rc::as_ptr(ctx) as usize;
    let weak = Rc::downgrade(ctx);
    let replace = states
        .get(&key)
        .is_some_and(|(stored, _)| !Weak::ptr_eq(stored, &weak));
    if replace {
        states.remove(&key);
    }
    let (_, state) = states
        .entry(key)
        .or_insert_with(|| (weak, GuiSelectionState::default()));
    f(state)
}

fn gui_service_is_live(ctx: &WorldRef, id: &str) -> bool {
    let world = ctx.borrow();
    world.nodes.class_name(id) == Some("GuiService") && world.nodes.is_live(id)
}

fn get_gui_service_auto_select(
    lua: &mlua::Lua,
    ctx: &WorldRef,
    id: &str,
) -> mlua::Result<Option<mlua::Value>> {
    if !gui_service_is_live(ctx, id) {
        return Ok(None);
    }
    Ok(Some(mlua::Value::Boolean(with_gui_selection_state(
        lua,
        ctx,
        |state| state.auto_select_gui_enabled,
    ))))
}

fn set_gui_service_auto_select(
    lua: &mlua::Lua,
    ctx: &WorldRef,
    id: &str,
    value: mlua::Value,
) -> mlua::Result<bool> {
    if !class_is(ctx, id, "GuiService") {
        return Ok(false);
    }
    let mlua::Value::Boolean(enabled) = value else {
        return Err(err("AutoSelectGuiEnabled must be a boolean"));
    };
    let changed = with_gui_selection_state(lua, ctx, |state| {
        let changed = state.auto_select_gui_enabled != enabled;
        state.auto_select_gui_enabled = enabled;
        changed
    });
    if changed && lua.app_data_ref::<super::signals::SignalHubRef>().is_some() {
        world::emit_property_changed_direct(lua, ctx, id, "AutoSelectGuiEnabled")?;
    }
    Ok(true)
}

fn get_gui_service_selected_object(
    lua: &mlua::Lua,
    ctx: &WorldRef,
    id: &str,
) -> mlua::Result<Option<mlua::Value>> {
    if !gui_service_is_live(ctx, id) {
        return Ok(None);
    }
    let selected = with_gui_selection_state(lua, ctx, |state| state.selected_object.clone());
    if let Some(sel_id) = selected {
        if ctx.borrow().nodes.is_live(&sel_id) {
            return world::instance(lua, ctx, &sel_id).map(Some);
        }
        with_gui_selection_state(lua, ctx, |state| {
            state.selected_object = None;
        });
    }
    Ok(Some(mlua::Value::Nil))
}

fn set_gui_service_selected_object(
    lua: &mlua::Lua,
    ctx: &WorldRef,
    id: &str,
    value: mlua::Value,
) -> mlua::Result<bool> {
    if !class_is(ctx, id, "GuiService") {
        return Ok(false);
    }
    let next = match &value {
        mlua::Value::Nil => None,
        other => {
            let Some(target_id) = world::instance_id(other) else {
                return Err(err("SelectedObject must be a GuiObject or nil"));
            };
            if !world::instance_belongs_to(other, ctx)
                || !ctx.borrow().nodes.contains_key(&target_id)
            {
                return Err(err("SelectedObject belongs to a different world"));
            }
            if !ctx.borrow().nodes.is_live(&target_id)
                || !world::is_a(ctx, &target_id, "GuiObject")
            {
                return Err(err("SelectedObject must be a live GuiObject or nil"));
            }
            Some(target_id)
        }
    };
    let (previous, changed) = with_gui_selection_state(lua, ctx, |state| {
        let prev = state
            .selected_object
            .take()
            .filter(|old_id| ctx.borrow().nodes.is_live(old_id));
        let changed = prev != next;
        state.selected_object = next.clone();
        (prev, changed)
    });
    if changed && lua.app_data_ref::<super::signals::SignalHubRef>().is_some() {
        world::emit_property_changed_direct(lua, ctx, id, "SelectedObject")?;
        if let Some(old_id) = previous {
            if ctx.borrow().nodes.is_live(&old_id) {
                super::signals::fire(lua, ctx, &old_id, "SelectionLost", mlua::MultiValue::new())?;
            }
        }
        if let Some(ref new_id) = next {
            if ctx.borrow().nodes.is_live(new_id) {
                super::signals::fire(
                    lua,
                    ctx,
                    new_id,
                    "SelectionGained",
                    mlua::MultiValue::new(),
                )?;
            }
        }
    }
    Ok(true)
}

/// Client-only GuiService properties that replication never carries.
fn gui_service_property(
    lua: &mlua::Lua,
    ctx: &WorldRef,
    id: &str,
    key: &str,
) -> mlua::Result<Option<mlua::Value>> {
    if !class_is(ctx, id, "GuiService") {
        return Ok(None);
    }
    let value = match key {
        // Headless desktop topbar has no inset; PlayerModule reads the Rect.
        "TopbarInset" => json!({"$rect":[{"$vector2":[0,0]},{"$vector2":[0,0]}]}),
        "ViewportSizeInMM" => json!({"$vector2":[0,0]}),
        "PreferredTextSize" => json!({"$enum":{"type":"PreferredTextSize","name":"Medium","value":1}}),
        "DisplayScalingMode" => {
            json!({"$enum":{"type":"DisplayScalingMode","name":"Default","value":0}})
        }
        "ViewportDisplaySize" => {
            json!({"$enum":{"type":"DisplaySize","name":"Medium","value":1}})
        }
        "PreferredTransparency" => json!(0),
        "MenuIsOpen" | "IsModalDialog" | "IsWindows" => Json::Bool(false),
        "TouchControlsEnabled" => Json::Bool(false),
        "GuiNavigationEnabled" => Json::Bool(true),
        "ReducedMotionEnabled" => Json::Bool(false),
        "SelectedCoreObject" => Json::Null,
        _ => return Ok(None),
    };
    super::values::from_json(lua, &value).map(Some)
}

fn box_contains_point(b: Box2, px: f64, py: f64) -> bool {
    if !b.attached || b.w <= 0. || b.h <= 0. {
        return false;
    }
    if b.rotation == 0. {
        return px >= b.x && px <= b.x + b.w && py >= b.y && py <= b.y + b.h;
    }
    let cx = b.x + b.w * 0.5;
    let cy = b.y + b.h * 0.5;
    let dx = px - cx;
    let dy = py - cy;
    let (sin_t, cos_t) = b.rotation.to_radians().sin_cos();
    let lx = dx * cos_t + dy * sin_t;
    let ly = -dx * sin_t + dy * cos_t;
    lx.abs() <= b.w * 0.5 + 1e-9 && ly.abs() <= b.h * 0.5 + 1e-9
}

#[allow(clippy::too_many_arguments)]
fn collect_gui_hits(
    ctx: &WorldRef,
    parent_shared: &Arc<str>,
    px: f64,
    py: f64,
    display: DisplayInfo,
    scratch: &mut LayoutScratch,
    display_order: i64,
    screen_order: usize,
    z_behavior: i64,
    dfs_counter: &mut usize,
    clip_rect: Option<[f64; 4]>,
    depth: usize,
) {
    if depth > MAX_DEPTH {
        return;
    }
    if let Some([l, t, r, b_clip]) = clip_rect {
        if r <= l || b_clip <= t || px < l || px > r || py < t || py > b_clip {
            return;
        }
    }
    ensure_modifiers(ctx, parent_shared, parent_shared, scratch);
    let range = scratch
        .modifiers
        .get(parent_shared.as_ref())
        .unwrap()
        .gui_children_range;
    for (sibling_idx, arena_idx) in (range.0..range.1).enumerate() {
        let child = Arc::clone(&scratch.gui_children_arena[arena_idx as usize]);
        let props = ensure_gui_props(ctx, &child, &child, scratch);
        if !props.visible {
            continue;
        }
        let Ok(b) = box_for_scratch(ctx, &child, display, scratch, None, 0) else {
            continue;
        };
        if !b.attached {
            continue;
        }
        let z = props.z_index;
        let dfs_order = *dfs_counter;
        *dfs_counter += 1;
        if z_behavior == 1 {
            scratch.sibling_path.push((z, sibling_idx));
        }
        let contains = box_contains_point(b, px, py);
        if contains {
            let path_range = if z_behavior == 1 {
                let start = scratch.hit_paths.len() as u32;
                scratch.hit_paths.extend_from_slice(&scratch.sibling_path);
                let end = scratch.hit_paths.len() as u32;
                (start, end)
            } else {
                (0, 0)
            };
            scratch.hits.push(GuiHit {
                display_order,
                screen_order,
                z_behavior,
                global_z: z,
                dfs_order,
                path_range,
                id: Arc::clone(&child),
            });
        }
        let mut next_clip = clip_rect;
        if props.clips_descendants {
            if !contains {
                if z_behavior == 1 {
                    scratch.sibling_path.pop();
                }
                continue;
            }
            if b.rotation == 0. {
                let rect = [b.x, b.y, b.x + b.w, b.y + b.h];
                next_clip = Some(match next_clip {
                    Some(old) => [
                        old[0].max(rect[0]),
                        old[1].max(rect[1]),
                        old[2].min(rect[2]),
                        old[3].min(rect[3]),
                    ],
                    None => rect,
                });
            }
        }
        collect_gui_hits(
            ctx,
            &child,
            px,
            py,
            display,
            scratch,
            display_order,
            screen_order,
            z_behavior,
            dfs_counter,
            next_clip,
            depth + 1,
        );
        if z_behavior == 1 {
            scratch.sibling_path.pop();
        }
    }
}

/// Overlapping GUI objects at a screen point, topmost first (by display order,
/// ZIndexBehavior, and creation/layout order).
fn gui_objects_at_position(
    lua: &mlua::Lua,
    ctx: &WorldRef,
    id: &str,
    args: mlua::MultiValue,
) -> mlua::Result<mlua::MultiValue> {
    if !class_is(ctx, id, "CoreGui") && !world::is_a(ctx, id, "BasePlayerGui") {
        return Err(err("GetGuiObjectsAtPosition requires BasePlayerGui"));
    }
    let mut iter = args.into_iter();
    let (Some(arg0), Some(arg1), None) = (iter.next(), iter.next(), iter.next()) else {
        return Err(err("GetGuiObjectsAtPosition expects x and y"));
    };
    let coord = |v: &mlua::Value| -> mlua::Result<f64> {
        let n = match v {
            mlua::Value::Integer(n) => *n as f64,
            mlua::Value::Number(n) => *n,
            _ => return Err(err("GUI position must be a number")),
        };
        if !n.is_finite() {
            return Err(err("GUI position must be finite"));
        }
        Ok(n)
    };
    let px = coord(&arg0)?;
    let py = coord(&arg1)?;
    let (disp, root_children) = {
        let world = ctx.borrow();
        (DisplayInfo::from_world(&world), world.live_children(id))
    };
    let array = lua.create_table()?;
    with_layout_scratch(|scratch| -> mlua::Result<()> {
        let mut screen_order = 0usize;
        for screen_gui in root_children {
            if world::is_synthetic_attribute_holder_id(&screen_gui) {
                continue;
            }
            let current_order = screen_order;
            screen_order += 1;
            let is_sg = class_is(ctx, &screen_gui, "ScreenGui")
                || world::is_a(ctx, &screen_gui, "ScreenGui");
            if !is_sg || !read_bool(ctx, &screen_gui, "Enabled", true) {
                continue;
            }
            let Ok(sg_box) = box_for_scratch(ctx, &screen_gui, disp, scratch, None, 0) else {
                continue;
            };
            if !sg_box.attached {
                continue;
            }
            let (display_order, z_behavior, sg_shared) = {
                let world = ctx.borrow();
                let d_order = read_prop_parsed(&world, &screen_gui, "DisplayOrder", |v| {
                    v.as_f64().filter(|n| n.is_finite())
                })
                .unwrap_or(0.)
                .floor() as i64;
                let z_beh =
                    read_prop_parsed(&world, &screen_gui, "ZIndexBehavior", enum_value).unwrap_or(0);
                let shared = world
                    .nodes
                    .shared_id(&screen_gui)
                    .unwrap_or_else(|| Arc::from(screen_gui.as_str()));
                (d_order, z_beh, shared)
            };
            let mut dfs_counter = 0usize;
            scratch.sibling_path.clear();
            collect_gui_hits(
                ctx,
                &sg_shared,
                px,
                py,
                disp,
                scratch,
                display_order,
                current_order,
                z_behavior,
                &mut dfs_counter,
                None,
                0,
            );
        }
        let hit_paths = &scratch.hit_paths;
        scratch.hits.sort_by(|a, b| {
            b.display_order
                .cmp(&a.display_order)
                .then_with(|| b.screen_order.cmp(&a.screen_order))
                .then_with(|| {
                    if a.z_behavior == 1 {
                        let bp = &hit_paths[b.path_range.0 as usize..b.path_range.1 as usize];
                        let ap = &hit_paths[a.path_range.0 as usize..a.path_range.1 as usize];
                        bp.cmp(ap)
                    } else {
                        b.global_z
                            .cmp(&a.global_z)
                            .then_with(|| b.dfs_order.cmp(&a.dfs_order))
                    }
                })
        });
        for (index, hit) in scratch.hits.iter().take(MAX_GUI).enumerate() {
            array.set(index + 1, world::instance(lua, ctx, &hit.id)?)?;
        }
        Ok(())
    })?;
    let mut out = mlua::MultiValue::new();
    out.push_back(mlua::Value::Table(array));
    Ok(out)
}

fn gui_service_noop(
    _lua: &mlua::Lua,
    ctx: &WorldRef,
    id: &str,
    _args: mlua::MultiValue,
) -> mlua::Result<mlua::MultiValue> {
    if class(ctx, id) != "GuiService" {
        return Err(err("GuiService receiver required"));
    }
    Ok(mlua::MultiValue::new())
}

fn is_ten_foot_interface(
    _lua: &mlua::Lua,
    ctx: &WorldRef,
    id: &str,
    _args: mlua::MultiValue,
) -> mlua::Result<mlua::MultiValue> {
    if class(ctx, id) != "GuiService" {
        return Err(err("IsTenFootInterface requires GuiService"));
    }
    // This host implements the desktop UI, not Roblox's console UI. This is
    // independent of a connected gamepad or the viewport dimensions.
    Ok(mlua::MultiValue::from_vec(vec![mlua::Value::Boolean(false)]))
}

fn get_gui_inset(
    lua: &mlua::Lua,
    ctx: &WorldRef,
    id: &str,
    _args: mlua::MultiValue,
) -> mlua::Result<mlua::MultiValue> {
    if !class_is(ctx, id, "GuiService") {
        return Err(err("GetGuiInset requires GuiService"));
    }
    let insets = {
        let world = ctx.borrow();
        match world.snapshot.get("display") {
            Some(d) => DisplayInfo::parse_insets(d.get("core_insets"))
                .or_else(|| DisplayInfo::parse_insets(d.get("device_insets")))
                .unwrap_or([0.; 4]),
            None => [0.; 4],
        }
    };
    Ok(mlua::MultiValue::from_vec(vec![
        super::values::from_json(lua, &json!({"$vector2":[insets[0],insets[1]]}))?,
        super::values::from_json(lua, &json!({"$vector2":[insets[2],insets[3]]}))?,
    ]))
}

fn get_screen_resolution(
    lua: &mlua::Lua,
    ctx: &WorldRef,
    id: &str,
    _args: mlua::MultiValue,
) -> mlua::Result<mlua::MultiValue> {
    if !class_is(ctx, id, "GuiService") {
        return Err(err("GetScreenResolution requires GuiService"));
    }
    let size = {
        let world = ctx.borrow();
        world
            .snapshot
            .get("display")
            .and_then(|d| DisplayInfo::from_json(d).size)
            .filter(|[w, h]| *w > 0. && *h > 0.)
    }
    .or_else(|| {
        let cam_id = super::camera::current_camera(ctx)?;
        if let Some([vw, vh]) = read_vec2(ctx, &cam_id, "ViewportSize") {
            if vw > 1. || vh > 1. {
                return Some([vw, vh]);
            }
        }
        let [vw, vh] = super::camera::viewport_size(ctx, &cam_id);
        (vw > 1. || vh > 1.).then_some([vw, vh])
    })
    .unwrap_or([1920.0, 1080.0]);
    Ok(mlua::MultiValue::from_vec(vec![display_vector(
        lua, size[0], size[1],
    )?]))
}

fn resolve_page_layout_pages(ctx: &WorldRef, layout_id: &str) -> Result<(Vec<String>, Option<usize>), String> {
    let Some(container) = parent(ctx, layout_id) else {
        return Ok((Vec::new(), None));
    };
    let sort = read_enum(ctx, layout_id, "SortOrder", 0);
    if sort == 1 {
        return Err("UIPageLayout custom sorting is unavailable".into());
    }
    let raw_children = ctx.borrow().live_children(&container);
    let mut pages: Vec<(String, String, f64)> = Vec::new();
    for child in raw_children {
        if world::is_synthetic_attribute_holder_id(&child) || !fast_is_gui_object(ctx, &child) {
            continue;
        }
        if !read_bool(ctx, &child, "Visible", true) {
            continue;
        }
        let name = if sort == 0 {
            header_name_string(ctx, &child)
        } else {
            String::new()
        };
        let order = if sort == 2 {
            read_f64(ctx, &child, "LayoutOrder", 0.)
        } else {
            0.
        };
        pages.push((child, name, order));
    }
    pages.sort_by(|a, b| match sort {
        0 => a.1.cmp(&b.1),
        2 => a.2.partial_cmp(&b.2).unwrap_or(std::cmp::Ordering::Equal),
        _ => std::cmp::Ordering::Equal,
    });
    let page_ids: Vec<String> = pages.into_iter().map(|(id, _, _)| id).collect();
    if page_ids.is_empty() {
        return Ok((page_ids, None));
    }
    let active_idx = {
        let world = ctx.borrow();
        if !world.nodes.is_materialized(layout_id) {
            0
        } else {
            let saved_id = read_prop_parsed(&world, layout_id, "__rove_current_page", |v| {
                v.as_str().map(str::to_owned)
            });
            if let Some(ref sid) = saved_id {
                if let Some(pos) = page_ids.iter().position(|p| p == sid) {
                    pos
                } else {
                    let saved_idx = read_prop_parsed(
                        &world,
                        layout_id,
                        "__rove_current_page_index",
                        Json::as_u64,
                    )
                    .unwrap_or(0) as usize;
                    saved_idx.min(page_ids.len() - 1)
                }
            } else {
                0
            }
        }
    };
    Ok((page_ids, Some(active_idx)))
}

fn transition_page_layout(
    lua: &mlua::Lua,
    ctx: &WorldRef,
    layout_id: &str,
    pages: &[String],
    old_idx: usize,
    new_idx: usize,
) -> mlua::Result<()> {
    let Some(new_page_id) = pages.get(new_idx) else {
        return Ok(());
    };
    {
        let mut world = ctx.borrow_mut();
        let data = world
            .nodes
            .data_mut(layout_id)
            .ok_or_else(|| err("UIPageLayout disappeared"))?;
        data.local_overrides
            .insert("__rove_current_page".into(), json!(new_page_id));
        data.local_overrides
            .insert("__rove_current_page_index".into(), json!(new_idx));
    }
    if old_idx != new_idx && lua.app_data_ref::<super::signals::SignalHubRef>().is_some() {
        let old_page_id = &pages[old_idx];
        world::emit_property_changed_direct(lua, ctx, layout_id, "CurrentPage")?;
        let old_inst = world::instance(lua, ctx, old_page_id)?;
        let new_inst = world::instance(lua, ctx, new_page_id)?;
        super::signals::fire(
            lua,
            ctx,
            layout_id,
            "PageLeave",
            mlua::MultiValue::from_vec(vec![old_inst]),
        )?;
        super::signals::fire(
            lua,
            ctx,
            layout_id,
            "PageEnter",
            mlua::MultiValue::from_vec(vec![new_inst.clone()]),
        )?;
        super::signals::fire(
            lua,
            ctx,
            layout_id,
            "Stopped",
            mlua::MultiValue::from_vec(vec![new_inst]),
        )?;
    }
    Ok(())
}

fn page_layout_current_page(
    lua: &mlua::Lua,
    ctx: &WorldRef,
    id: &str,
) -> mlua::Result<Option<mlua::Value>> {
    if !class_is(ctx, id, "UIPageLayout") {
        return Ok(None);
    }
    let (pages, active) = resolve_page_layout_pages(ctx, id).map_err(err)?;
    match active.and_then(|idx| pages.get(idx)) {
        Some(page_id) => world::instance(lua, ctx, page_id).map(Some),
        None => Ok(Some(mlua::Value::Nil)),
    }
}

fn readonly_current_page(
    _: &mlua::Lua,
    ctx: &WorldRef,
    id: &str,
    _: mlua::Value,
) -> mlua::Result<bool> {
    if class_is(ctx, id, "UIPageLayout") {
        return Err(err("CurrentPage is read-only"));
    }
    Ok(false)
}

fn page_layout_next(
    lua: &mlua::Lua,
    ctx: &WorldRef,
    id: &str,
    _args: mlua::MultiValue,
) -> mlua::Result<mlua::MultiValue> {
    if !class_is(ctx, id, "UIPageLayout") {
        return Err(err("Next requires UIPageLayout"));
    }
    let (pages, Some(cur)) = resolve_page_layout_pages(ctx, id).map_err(err)? else {
        return Ok(mlua::MultiValue::new());
    };
    let circular = read_bool(ctx, id, "Circular", false);
    let target = if cur + 1 < pages.len() {
        cur + 1
    } else if circular {
        0
    } else {
        cur
    };
    transition_page_layout(lua, ctx, id, &pages, cur, target)?;
    Ok(mlua::MultiValue::new())
}

fn page_layout_previous(
    lua: &mlua::Lua,
    ctx: &WorldRef,
    id: &str,
    _args: mlua::MultiValue,
) -> mlua::Result<mlua::MultiValue> {
    if !class_is(ctx, id, "UIPageLayout") {
        return Err(err("Previous requires UIPageLayout"));
    }
    let (pages, Some(cur)) = resolve_page_layout_pages(ctx, id).map_err(err)? else {
        return Ok(mlua::MultiValue::new());
    };
    let circular = read_bool(ctx, id, "Circular", false);
    let target = if cur > 0 {
        cur - 1
    } else if circular {
        pages.len() - 1
    } else {
        0
    };
    transition_page_layout(lua, ctx, id, &pages, cur, target)?;
    Ok(mlua::MultiValue::new())
}

fn page_layout_jump_to(
    lua: &mlua::Lua,
    ctx: &WorldRef,
    id: &str,
    args: mlua::MultiValue,
) -> mlua::Result<mlua::MultiValue> {
    if !class_is(ctx, id, "UIPageLayout") {
        return Err(err("JumpTo requires UIPageLayout"));
    }
    let mut iter = args.into_iter();
    let (Some(arg0), None) = (iter.next(), iter.next()) else {
        return Err(err("JumpTo expects a GuiObject Instance"));
    };
    let Some(page_id) = world::instance_id(&arg0) else {
        return Err(err("JumpTo expects a GuiObject Instance"));
    };
    if !world::instance_belongs_to(&arg0, ctx)
        || !ctx.borrow().nodes.is_live(&page_id)
        || !fast_is_gui_object(ctx, &page_id)
    {
        return Err(err("JumpTo expects a live GuiObject Instance"));
    }
    let (pages, Some(cur)) = resolve_page_layout_pages(ctx, id).map_err(err)? else {
        return Ok(mlua::MultiValue::new());
    };
    if let Some(target) = pages.iter().position(|p| p == &page_id) {
        transition_page_layout(lua, ctx, id, &pages, cur, target)?;
    }
    Ok(mlua::MultiValue::new())
}

fn page_layout_jump_to_index(
    lua: &mlua::Lua,
    ctx: &WorldRef,
    id: &str,
    args: mlua::MultiValue,
) -> mlua::Result<mlua::MultiValue> {
    if !class_is(ctx, id, "UIPageLayout") {
        return Err(err("JumpToIndex requires UIPageLayout"));
    }
    let mut iter = args.into_iter();
    let (Some(arg0), None) = (iter.next(), iter.next()) else {
        return Err(err("JumpToIndex expects a numeric index"));
    };
    let raw_index = match arg0 {
        mlua::Value::Integer(n) => n as f64,
        mlua::Value::Number(n) => n,
        _ => return Err(err("JumpToIndex expects a numeric index")),
    };
    if !raw_index.is_finite() {
        return Err(err("JumpToIndex index must be finite"));
    }
    let index = raw_index.trunc() as i64;
    let (pages, Some(cur)) = resolve_page_layout_pages(ctx, id).map_err(err)? else {
        return Ok(mlua::MultiValue::new());
    };
    let len = pages.len() as i64;
    let circular = read_bool(ctx, id, "Circular", false);
    let target = if circular {
        index.rem_euclid(len) as usize
    } else {
        index.clamp(0, len - 1) as usize
    };
    transition_page_layout(lua, ctx, id, &pages, cur, target)?;
    Ok(mlua::MultiValue::new())
}

fn apply_layout(
    lua: &mlua::Lua,
    ctx: &WorldRef,
    id: &str,
    _args: mlua::MultiValue,
) -> mlua::Result<mlua::MultiValue> {
    let valid = ctx.borrow().nodes.class_name(id).is_some_and(|c| {
        matches!(
            c,
            "UIListLayout" | "UIGridLayout" | "UIPageLayout" | "UITableLayout"
        )
    });
    if !valid {
        return Err(err(
            "ApplyLayout requires UIListLayout, UIGridLayout, UIPageLayout, or UITableLayout",
        ));
    }
    // Layout is derived lazily from the current world, so resolving content
    // size performs the same bounded layout pass used by all geometry reads.
    let _ = absolute_content_size(lua, ctx, id)?;
    Ok(mlua::MultiValue::new())
}
fn is_descendant(ctx: &WorldRef, id: &str, ancestor: &str) -> bool {
    if id == ancestor {
        return true;
    }
    let world = ctx.borrow();
    let mut cur = world.nodes.parent(id).flatten();
    let mut seen = 0;
    while let Some(node) = cur {
        if node == ancestor {
            return true;
        }
        seen += 1;
        if seen >= MAX_DEPTH {
            return false;
        }
        cur = world.nodes.parent(&node).flatten();
    }
    false
}
fn part_position(ctx: &WorldRef, id: &str) -> Option<Json> {
    let pos = prop(ctx, id, "Position", Json::Null);
    if pos.get("$vector3").is_some() {
        return Some(pos);
    }
    let frame = prop(ctx, id, "CFrame", Json::Null);
    let p = frame.get("$cframe").and_then(|v| v.get("position"))?;
    (p.as_array().is_some_and(|a| a.len() == 3)).then(|| json!({"$vector3":p}))
}
fn part_frame(ctx: &WorldRef, id: &str) -> Json {
    prop(ctx, id, "CFrame", Json::Null)
}
fn scroll_canvas_extent_scratch(
    ctx: &WorldRef,
    id: &str,
    id_shared: &Arc<str>,
    outer: Box2,
    scratch: &mut LayoutScratch,
) -> [f64; 2] {
    let (sx, sy) = {
        let world = ctx.borrow();
        read_prop_parsed(&world, id, "CanvasSize", udim2).unwrap_or(([0., 0.], [0., 2.]))
    };
    let mut extent = [
        (sx[0] * outer.w + sx[1] * outer.scale).max(0.),
        (sy[0] * outer.h + sy[1] * outer.scale).max(0.),
    ];
    let automatic = read_enum(ctx, id, "AutomaticCanvasSize", 0);
    if automatic == 0 {
        return extent;
    }
    ensure_modifiers(ctx, id, id_shared, scratch);
    let (padding_id, list_id, grid_id, children_range) = {
        let m = scratch.modifiers.get(id_shared.as_ref()).unwrap();
        (
            m.padding.clone(),
            m.list_layout.clone(),
            m.grid_layout.clone(),
            m.gui_children_range,
        )
    };
    let mut area = outer;
    let mut pad = [0.; 4];
    if let Some(ref padding) = padding_id {
        pad[0] = read_udim(ctx, padding, "PaddingLeft", outer.w, outer.scale).unwrap_or(0.);
        pad[1] = read_udim(ctx, padding, "PaddingRight", outer.w, outer.scale).unwrap_or(0.);
        pad[2] = read_udim(ctx, padding, "PaddingTop", outer.h, outer.scale).unwrap_or(0.);
        pad[3] = read_udim(ctx, padding, "PaddingBottom", outer.h, outer.scale).unwrap_or(0.);
        area.x += pad[0];
        area.y += pad[2];
        area.w = (area.w - pad[0] - pad[1]).max(0.);
        area.h = (area.h - pad[2] - pad[3]).max(0.);
    }
    let mut content = [pad[0], pad[2]];
    if let Some(ref layout) = list_id {
        let direction = read_enum(ctx, layout, "FillDirection", 1);
        let gap = read_udim(
            ctx,
            layout,
            "Padding",
            if direction == 0 { area.w } else { area.h },
            area.scale,
        )
        .unwrap_or(0.);
        let wraps = read_bool(ctx, layout, "Wraps", false);
        let mut lines: Vec<(f64, f64)> = Vec::new();
        let mut main = 0.;
        let mut cross = 0.;
        for idx in children_range.0..children_range.1 {
            let child = Arc::clone(&scratch.gui_children_arena[idx as usize]);
            let child_props = ensure_gui_props(ctx, &child, &child, scratch);
            if !child_props.visible {
                continue;
            }
            let Some((sx, sy)) = child_props.size else {
                continue;
            };
            ensure_modifiers(ctx, &child, &child, scratch);
            let (scale, child_sc, child_aspect) = {
                let m = scratch.modifiers.get(child.as_ref()).unwrap();
                (
                    if m.ui_scale.is_finite() && m.ui_scale >= 0. {
                        m.ui_scale
                    } else {
                        1.
                    },
                    m.size_constraint,
                    m.aspect_constraint,
                )
            };
            let mut w = (sx[0] * area.w + sx[1] * area.scale).max(0.) * scale;
            let mut h = (sy[0] * area.h + sy[1] * area.scale).max(0.) * scale;
            if let Some(sc) = child_sc {
                let (min, max) = sc.bounds_at_scale(area.scale * scale);
                w = w.clamp(min[0], max[0]);
                h = h.clamp(min[1], max[1]);
            }
            if let Some(aspect) = child_aspect {
                let _ = apply_aspect_ratio_mod(aspect, &mut w, &mut h, true);
            }
            let m = if direction == 0 { w } else { h };
            let c = if direction == 0 { h } else { w };
            if wraps
                && !lines.is_empty()
                && main + gap + m > (if direction == 0 { area.w } else { area.h })
            {
                lines.push((main, cross));
                main = 0.;
                cross = 0.;
            }
            main += if main == 0. { m } else { gap + m };
            cross = cross.max(c);
        }
        if main > 0. {
            lines.push((main, cross))
        }
        let main_extent = lines.iter().map(|line| line.0).fold(0., f64::max);
        let cross_extent = lines.iter().map(|line| line.1).sum::<f64>()
            + gap * lines.len().saturating_sub(1) as f64;
        let (w, h) = if direction == 0 {
            (main_extent, cross_extent)
        } else {
            (cross_extent, main_extent)
        };
        content[0] = w + pad[0];
        content[1] = h + pad[2];
    } else if let Some(ref layout) = grid_id {
        let (x, y, px, py) = {
            let world = ctx.borrow();
            let cs = read_prop_parsed(&world, layout, "CellSize", udim2)
                .unwrap_or(([0., 100.], [0., 100.]));
            let cp = read_prop_parsed(&world, layout, "CellPadding", udim2)
                .unwrap_or(([0., 5.], [0., 5.]));
            (cs.0, cs.1, cp.0, cp.1)
        };
        let cw = (x[0] * area.w + x[1] * area.scale).max(0.);
        let ch = (y[0] * area.h + y[1] * area.scale).max(0.);
        let dx = px[0] * area.w + px[1] * area.scale;
        let dy = py[0] * area.h + py[1] * area.scale;
        let mut count = 0usize;
        for idx in children_range.0..children_range.1 {
            let child = Arc::clone(&scratch.gui_children_arena[idx as usize]);
            if ensure_gui_props(ctx, &child, &child, scratch).visible {
                count += 1;
            }
        }
        let direction = read_enum(ctx, layout, "FillDirection", 0);
        let (main_size, cell, gap) = if direction == 0 {
            (area.w, cw, dx)
        } else {
            (area.h, ch, dy)
        };
        let capacity = if cell + gap > 0. {
            ((main_size + gap) / (cell + gap)).floor().max(1.) as usize
        } else {
            count.max(1)
        };
        let limit = read_f64(ctx, layout, "FillDirectionMaxCells", 0.);
        let cap = if limit > 0. {
            capacity.min(limit as usize)
        } else {
            capacity
        };
        let main_count = count.min(cap.max(1));
        let cross_count = count.div_ceil(cap.max(1));
        let (columns, rows) = if direction == 0 {
            (main_count, cross_count)
        } else {
            (cross_count, main_count)
        };
        content[0] = (if columns == 0 {
            0.
        } else {
            columns as f64 * cw + (columns - 1) as f64 * dx
        }) + pad[0];
        content[1] = (if rows == 0 {
            0.
        } else {
            rows as f64 * ch + (rows - 1) as f64 * dy
        }) + pad[2];
    } else {
        for idx in children_range.0..children_range.1 {
            let child = Arc::clone(&scratch.gui_children_arena[idx as usize]);
            let child_props = ensure_gui_props(ctx, &child, &child, scratch);
            if !child_props.visible {
                continue;
            }
            let (Some((size_x, size_y)), Some((pos_x, pos_y))) =
                (child_props.size, child_props.position)
            else {
                continue;
            };
            ensure_modifiers(ctx, &child, &child, scratch);
            let (own_scale, child_sc, child_aspect) = {
                let m = scratch.modifiers.get(child.as_ref()).unwrap();
                (
                    if m.ui_scale.is_finite() && m.ui_scale >= 0. {
                        m.ui_scale
                    } else {
                        1.
                    },
                    m.size_constraint,
                    m.aspect_constraint,
                )
            };
            let constraint = child_props.size_constraint;
            let mut w = (size_x[0] * (if constraint == 2 { area.h } else { area.w })
                + size_x[1] * area.scale)
                .max(0.)
                * own_scale;
            let mut h = (size_y[0] * (if constraint == 1 { area.w } else { area.h })
                + size_y[1] * area.scale)
                .max(0.)
                * own_scale;
            if let Some(sc) = child_sc {
                let (min, max) = sc.bounds_at_scale(area.scale * own_scale);
                w = w.clamp(min[0], max[0]);
                h = h.clamp(min[1], max[1]);
            }
            if let Some(aspect) = child_aspect {
                let _ = apply_aspect_ratio_mod(aspect, &mut w, &mut h, true);
            }
            let anchor = child_props.anchor;
            let x = pos_x[0] * area.w + pos_x[1] * area.scale - anchor[0] * w;
            let y = pos_y[0] * area.h + pos_y[1] * area.scale - anchor[1] * h;
            content[0] = content[0].max(pad[0] + x + w);
            content[1] = content[1].max(pad[2] + y + h);
        }
    }
    content[0] += pad[1];
    content[1] += pad[3];
    if automatic & 1 != 0 {
        extent[0] = extent[0].max(content[0])
    }
    if automatic & 2 != 0 {
        extent[1] = extent[1].max(content[1])
    }
    extent
}
fn project_parts(ctx: &WorldRef, ids: &[String], frame: &mut Json, bytes: &mut usize) {
    let workspace = ctx.borrow().services.get("Workspace").cloned();
    let Some(workspace) = workspace else { return };
    let local = local_player(ctx).and_then(|p| {
        prop(ctx, &p, "Character", Json::Null)
            .get("$ref")
            .and_then(Json::as_str)
            .map(ToOwned::to_owned)
    });
    let mut candidates: Vec<String> = ids
        .iter()
        .filter(|id| world::is_a(ctx, id, "BasePart") && is_descendant(ctx, id, &workspace))
        .cloned()
        .collect();
    candidates.sort_by_key(|id| {
        !local
            .as_ref()
            .is_some_and(|character| is_descendant(ctx, id, character))
    });
    for id in candidates {
        if frame["parts"]
            .as_array()
            .is_some_and(|a| a.len() >= MAX_PARTS)
            || *bytes > MAX_BYTES
        {
            increment(frame, "skippedParts");
            continue;
        }
        let Some(position) = part_position(ctx, &id) else {
            increment(frame, "skippedParts");
            continue;
        };
        let Some(size) = ctx
            .borrow()
            .nodes
            .contains_key(&id)
            .then(|| prop(ctx, &id, "Size", Json::Null))
            .filter(|v| v.get("$vector3").is_some())
        else {
            increment(frame, "skippedParts");
            continue;
        };
        let name = header_name_string(ctx, &id);
        let cls = class(ctx, &id);
        let own = local
            .as_ref()
            .is_some_and(|character| is_descendant(ctx, &id, character));
        let mut part = json!({"id":id,"name":name,"class":cls,"position":position,"size":size,
            "color":prop(ctx,&id,"Color",json!({"$color3":[0.64,0.64,0.64]})),
            "transparency":prop(ctx,&id,"Transparency",json!(0)),"localTransparency":prop(ctx,&id,"LocalTransparencyModifier",json!(0)),
            "material":prop(ctx,&id,"Material",json!(256)),"reflectance":prop(ctx,&id,"Reflectance",json!(0)),
            "castShadow":prop(ctx,&id,"CastShadow",json!(true)),"shape":prop(ctx,&id,"Shape",json!(1)),"own":own});
        let cf = part_frame(ctx, &id);
        if !cf.is_null() {
            part["frame"] = cf;
        }
        if cls == "MeshPart" {
            let mut mesh = json!({"class":"MeshPart","id":prop(ctx,&id,"MeshId",json!("")),"texture":prop(ctx,&id,"TextureID",json!("")),"size":prop(ctx,&id,"MeshSize",Json::Null)});
            if mesh["id"].as_str().unwrap_or("").is_empty() {
                mesh["id"] = prop(ctx, &id, "MeshContent", json!(""));
            }
            if mesh["texture"].as_str().unwrap_or("").is_empty() {
                mesh["texture"] = prop(ctx, &id, "TextureContent", json!(""));
            }
            part["mesh"] = mesh;
        }
        if own {
            part["characterPart"] = json!(name);
            if let Some(model) = parent(ctx, &id) {
                if world::children(ctx, &model)
                    .iter()
                    .any(|child| class(ctx, child) == "Humanoid")
                {
                    let mut clothing = json!({});
                    for child in world::children(ctx, &model) {
                        let class = class(ctx, &child);
                        let (key, property) = match class.as_str() {
                            "Shirt" => ("shirt", "ShirtTemplate"),
                            "Pants" => ("pants", "PantsTemplate"),
                            "ShirtGraphic" => ("graphic", "Graphic"),
                            _ => continue,
                        };
                        let value = prop(ctx, &child, property, json!(""));
                        if value.as_str().is_some_and(|v| !v.is_empty()) {
                            clothing[key] = value;
                        }
                    }
                    if clothing.as_object().is_some_and(|v| !v.is_empty()) {
                        part["clothing"] = clothing;
                    }
                }
            }
        }
        for child in world::children(ctx, &id) {
            let child_class = class(ctx, &child);
            if child_class == "SurfaceAppearance" && cls == "MeshPart" {
                let mut appearance = json!({"color":prop(ctx,&child,"Color",json!({"$color3":[1,1,1]})),"alphaMode":prop(ctx,&child,"AlphaMode",json!(0))});
                for (out, key) in [
                    ("colorMap", "ColorMap"),
                    ("normalMap", "NormalMap"),
                    ("roughnessMap", "RoughnessMap"),
                    ("metalnessMap", "MetalnessMap"),
                ] {
                    let value = prop(ctx, &child, key, json!(""));
                    let content = prop(ctx, &child, &format!("{key}Content"), json!(""));
                    let selected = if value.as_str().is_some_and(|v| !v.is_empty()) {
                        value
                    } else {
                        content
                    };
                    if selected.as_str().is_some_and(|v| !v.is_empty()) {
                        appearance[out] = selected;
                    }
                }
                part["appearance"] = appearance;
            }
            if matches!(
                child_class.as_str(),
                "SpecialMesh" | "BlockMesh" | "CylinderMesh"
            ) {
                part["mesh"] = json!({"class":child_class,"type":prop(ctx,&child,"MeshType",json!(0)),"id":prop(ctx,&child,"MeshId",json!("")),"texture":prop(ctx,&child,"TextureId",json!("")),"scale":prop(ctx,&child,"Scale",json!({"$vector3":[1,1,1]})),"offset":prop(ctx,&child,"Offset",json!({"$vector3":[0,0,0]})),"vertexColor":prop(ctx,&child,"VertexColor",json!({"$vector3":[1,1,1]}))});
            }
            if matches!(child_class.as_str(), "Decal" | "Texture")
                && part
                    .get("decals")
                    .and_then(Json::as_array)
                    .is_none_or(|a| a.len() < 12)
            {
                if !part.get("decals").is_some() {
                    part["decals"] = json!([])
                }
                part["decals"].as_array_mut().unwrap().push(json!({"id":child,"class":child_class,"texture":prop(ctx,&child,"Texture",json!("")),"face":prop(ctx,&child,"Face",json!(5)),"color":prop(ctx,&child,"Color3",json!({"$color3":[1,1,1]})),"transparency":prop(ctx,&child,"Transparency",json!(0)),"tileU":prop(ctx,&child,"StudsPerTileU",json!(2)),"tileV":prop(ctx,&child,"StudsPerTileV",json!(2))}));
            }
        }
        if own && name == "HumanoidRootPart" {
            frame["focus"] = position;
        }
        if matches!(cls.as_str(), "MeshPart" | "UnionOperation") {
            increment(frame, "meshBounds")
        }
        *bytes += part.to_string().len();
        if *bytes <= MAX_BYTES {
            frame["parts"].as_array_mut().unwrap().push(part)
        } else {
            increment(frame, "skippedParts")
        }
    }
}

/// Create GUI/engine bindings that are backed by data in the current snapshot.
pub fn install(lua: &mlua::Lua, ctx: &WorldRef) -> mlua::Result<()> {
    world::register_getter(ctx, "TextBounds", text_bounds);
    world::register_getter(ctx, "TextFits", text_fits);
    world::register_setter(ctx, "TextBounds", readonly_text_metric);
    world::register_setter(ctx, "TextFits", readonly_text_metric);
    world::register_getter(ctx, "AbsoluteSize", absolute_size);
    world::register_getter(ctx, "AbsolutePosition", absolute_position);
    world::register_getter(ctx, "AbsoluteRotation", absolute_rotation);
    world::register_getter(ctx, "AbsoluteCanvasSize", absolute_canvas_size);
    world::register_getter(ctx, "AbsoluteWindowSize", absolute_window_size);
    world::register_getter(ctx, "CanvasPosition", canvas_position);
    world::register_getter(ctx, "AbsoluteContentSize", absolute_content_size);
    world::register_getter(ctx, "AbsoluteCellSize", absolute_cell_size);
    world::register_getter(ctx, "AbsoluteCellCount", absolute_cell_count);
    world::register_getter(ctx, "CursorPosition", cursor_position);
    world::register_getter(ctx, "SelectionStart", selection_start);
    world::register_setter(ctx, "CursorPosition", set_cursor_position);
    world::register_setter(ctx, "SelectionStart", set_selection_start);
    world::register_setter(ctx, "CanvasPosition", set_canvas_position);
    world::register_getter(ctx, "CurrentPage", page_layout_current_page);
    world::register_setter(ctx, "CurrentPage", readonly_current_page);
    world::register_getter(ctx, "AutoSelectGuiEnabled", get_gui_service_auto_select);
    world::register_setter(ctx, "AutoSelectGuiEnabled", set_gui_service_auto_select);
    world::register_getter(ctx, "SelectedObject", get_gui_service_selected_object);
    world::register_setter(ctx, "SelectedObject", set_gui_service_selected_object);
    world::register_method(ctx, "GuiService", "GetGuiInset", get_gui_inset);
    world::register_method(
        ctx,
        "GuiService",
        "GetScreenResolution",
        get_screen_resolution,
    );
    for name in [
        "SetGameplayPausedNotificationEnabled",
        "SetMenuIsOpen",
        "SetEmotesMenuOpen",
        "SetBadgeVisibility",
        "SetTopbarTransparency",
        "SetUiMode",
    ] {
        world::register_method(ctx, "GuiService", name, gui_service_noop);
    }
    for class_name in ["BasePlayerGui", "PlayerGui", "CoreGui"] {
        world::register_method(
            ctx,
            class_name,
            "GetGuiObjectsAtPosition",
            gui_objects_at_position,
        );
    }
    world::register_method(ctx, "TextBox", "CaptureFocus", textbox_capture_focus);
    world::register_method(ctx, "TextBox", "ReleaseFocus", textbox_release_focus);
    world::register_method(ctx, "TextBox", "IsFocused", textbox_is_focused);
    world::register_getter(ctx, "ZIndexBehavior", get_zindex_behavior);
    world::register_setter(ctx, "ZIndexBehavior", set_zindex_behavior);
    for key in ["MinSize", "MaxSize"] {
        world::register_keyed_getter(ctx, key, get_size_constraint_property);
        world::register_keyed_setter(ctx, key, set_size_constraint_property);
    }
    for key in ["MinTextSize", "MaxTextSize"] {
        world::register_keyed_getter(ctx, key, get_text_size_constraint_property);
        world::register_keyed_setter(ctx, key, set_text_size_constraint_property);
    }
    for key in [
        "TouchControlsEnabled",
        "GuiNavigationEnabled",
        "ReducedMotionEnabled",
        "MenuIsOpen",
        "SelectedCoreObject",
        "TopbarInset",
        "ViewportSizeInMM",
        "PreferredTextSize",
        "DisplayScalingMode",
        "ViewportDisplaySize",
        "PreferredTransparency",
        "IsModalDialog",
        "IsWindows",
    ] {
        world::register_keyed_getter(ctx, key, gui_service_property);
    }
    world::register_method(ctx, "GuiService", "IsTenFootInterface", is_ten_foot_interface);
    world::register_method(ctx, "UIListLayout", "ApplyLayout", apply_layout);
    world::register_method(ctx, "UIGridLayout", "ApplyLayout", apply_layout);
    world::register_method(ctx, "UIPageLayout", "ApplyLayout", apply_layout);
    world::register_method(ctx, "UITableLayout", "ApplyLayout", apply_layout);
    world::register_method(ctx, "UIPageLayout", "Next", page_layout_next);
    world::register_method(ctx, "UIPageLayout", "Previous", page_layout_previous);
    world::register_method(ctx, "UIPageLayout", "JumpTo", page_layout_jump_to);
    world::register_method(ctx, "UIPageLayout", "JumpToIndex", page_layout_jump_to_index);
    for key in [
        "AbsoluteSize",
        "AbsolutePosition",
        "AbsoluteRotation",
        "AbsoluteCanvasSize",
        "AbsoluteWindowSize",
        "AbsoluteContentSize",
        "AbsoluteCellSize",
        "AbsoluteCellCount",
    ] {
        world::register_setter(ctx, key, readonly_absolute);
    }
    // Font/line metadata is projected without guessing glyph widths.
    let _ = lua;
    Ok(())
}
fn get_zindex_behavior(
    lua: &mlua::Lua,
    ctx: &WorldRef,
    id: &str,
) -> mlua::Result<Option<mlua::Value>> {
    if !world::is_a(ctx, id, "LayerCollector") {
        return Ok(None);
    }
    let stored = prop(
        ctx,
        id,
        "ZIndexBehavior",
        json!({"$enum":{"type":"ZIndexBehavior","name":"Global","value":0}}),
    );
    let value = match enum_value(&stored).unwrap_or(0) {
        1 => json!({"$enum":{"type":"ZIndexBehavior","name":"Sibling","value":1}}),
        _ => json!({"$enum":{"type":"ZIndexBehavior","name":"Global","value":0}}),
    };
    super::values::from_json(lua, &value).map(Some)
}
fn set_zindex_behavior(
    lua: &mlua::Lua,
    ctx: &WorldRef,
    id: &str,
    value: mlua::Value,
) -> mlua::Result<bool> {
    if !world::is_a(ctx, id, "LayerCollector") {
        return Ok(false);
    }
    let mlua::Value::UserData(ref item) = value else {
        return Err(err("ZIndexBehavior requires Enum.ZIndexBehavior"));
    };
    if !super::enums::enum_item_matches(item, "ZIndexBehavior")? {
        return Err(err("ZIndexBehavior requires Enum.ZIndexBehavior"));
    }
    let encoded = super::values::to_json(lua, &value)?;
    world::set_property(lua, ctx, id, "ZIndexBehavior", encoded)?;
    Ok(true)
}
fn get_size_constraint_property(
    lua: &mlua::Lua,
    ctx: &WorldRef,
    id: &str,
    key: &str,
) -> mlua::Result<Option<mlua::Value>> {
    if class(ctx, id) != "UISizeConstraint" {
        return Ok(None);
    }
    let default = if key == "MinSize" {
        json!({"$vector2":[0,0]})
    } else {
        json!({"$vector2":[{"$number":"inf"},{"$number":"inf"}]})
    };
    let value = prop(ctx, id, key, default);
    super::values::from_json(lua, &value).map(Some)
}
fn set_size_constraint_property(
    lua: &mlua::Lua,
    ctx: &WorldRef,
    id: &str,
    key: &str,
    value: mlua::Value,
) -> mlua::Result<bool> {
    if class(ctx, id) != "UISizeConstraint" {
        return Ok(false);
    }
    let encoded = super::values::to_json(lua, &value)?;
    let Some(components) = vector2_or_inf(&encoded) else {
        return Err(err(format!("{key} requires Vector2")));
    };
    let allow_inf = key == "MaxSize";
    for component in components {
        if component.is_nan()
            || component < 0.0
            || (component.is_infinite() && !allow_inf)
        {
            return Err(err(format!(
                "{key} components must be nonnegative{}",
                if allow_inf { "" } else { " and finite" }
            )));
        }
    }
    world::set_property(lua, ctx, id, key, encoded)?;
    Ok(true)
}
fn get_text_size_constraint_property(
    lua: &mlua::Lua,
    ctx: &WorldRef,
    id: &str,
    key: &str,
) -> mlua::Result<Option<mlua::Value>> {
    if class(ctx, id) != "UITextSizeConstraint" {
        return Ok(None);
    }
    let default = if key == "MinTextSize" {
        json!(1)
    } else {
        json!(100)
    };
    let value = prop(ctx, id, key, default);
    super::values::from_json(lua, &value).map(Some)
}
fn set_text_size_constraint_property(
    lua: &mlua::Lua,
    ctx: &WorldRef,
    id: &str,
    key: &str,
    value: mlua::Value,
) -> mlua::Result<bool> {
    if class(ctx, id) != "UITextSizeConstraint" {
        return Ok(false);
    }
    let raw = match value {
        mlua::Value::Integer(n) => n as f64,
        mlua::Value::Number(n) => n,
        _ => return Err(err(format!("{key} requires a number"))),
    };
    if !raw.is_finite() {
        return Err(err(format!("{key} must be finite")));
    }
    let clamped = (raw.round() as i64).clamp(1, 1000);
    world::set_property(lua, ctx, id, key, json!(clamped))?;
    Ok(true)
}
fn textbox_is_focusable(ctx: &WorldRef, id: &str) -> bool {
    class_is(ctx, id, "TextBox")
        && ctx.borrow().nodes.is_live(id)
        && is_visible(ctx, id)
        && read_bool(ctx, id, "Interactable", true)
}
fn fire_textbox_service_signal(
    lua: &mlua::Lua,
    ctx: &WorldRef,
    signal_name: &str,
    id: &str,
) -> mlua::Result<()> {
    let service_id = ctx.borrow().services.get("UserInputService").cloned();
    if let Some(service_id) = service_id {
        let alive = ctx.borrow().nodes.is_live(&service_id);
        if alive {
            let mut args = mlua::MultiValue::new();
            args.push_back(world::instance(lua, ctx, id)?);
            super::signals::fire(lua, ctx, &service_id, signal_name, args)?;
        }
    }
    Ok(())
}
fn release_textbox_focus(
    lua: &mlua::Lua,
    ctx: &WorldRef,
    id: &str,
    submitted: bool,
) -> mlua::Result<()> {
    let is_current = ctx.borrow().focused_textbox.as_deref() == Some(id);
    if !is_current {
        return Ok(());
    }
    {
        let mut world = ctx.borrow_mut();
        world.focused_textbox = None;
        world.focused_text.clear();
        world.focused_text_revision = world.focused_text_revision.wrapping_add(1);
        world.focused_editor_revision = world.focused_editor_revision.wrapping_add(1);
        world.focused_cursor = -1;
        world.focused_anchor = -1;
    }
    let exists = ctx.borrow().nodes.contains_key(id);
    if exists {
        let args = mlua::MultiValue::from_vec(vec![
            mlua::Value::Boolean(submitted),
            mlua::Value::Nil,
        ]);
        super::signals::fire(lua, ctx, id, "FocusLost", args)?;
        fire_textbox_service_signal(lua, ctx, "TextBoxFocusReleased", id)?;
    }
    Ok(())
}
fn textbox_capture_focus(
    lua: &mlua::Lua,
    ctx: &WorldRef,
    id: &str,
    args: mlua::MultiValue,
) -> mlua::Result<mlua::MultiValue> {
    if class(ctx, id) != "TextBox" {
        return Err(err("CaptureFocus requires TextBox"));
    }
    if !args.is_empty() {
        return Err(err("CaptureFocus takes no arguments"));
    }
    if !textbox_is_focusable(ctx, id) {
        if ctx.borrow().focused_textbox.as_deref() == Some(id) {
            release_textbox_focus(lua, ctx, id, false)?;
        }
        return Ok(mlua::MultiValue::new());
    }
    let previous = ctx.borrow().focused_textbox.clone();
    if previous.as_deref() == Some(id) {
        return Ok(mlua::MultiValue::new());
    }
    if let Some(old_id) = previous {
        release_textbox_focus(lua, ctx, &old_id, false)?;
    }
    if !textbox_is_focusable(ctx, id) || ctx.borrow().focused_textbox.as_deref() == Some(id) {
        return Ok(mlua::MultiValue::new());
    }
    if let Some(other_id) = ctx.borrow().focused_textbox.clone() {
        release_textbox_focus(lua, ctx, &other_id, false)?;
    }
    let mut text = prop(ctx, id, "Text", json!(""))
        .as_str()
        .unwrap_or("")
        .to_owned();
    if flag(&prop(ctx, id, "ClearTextOnFocus", json!(true)), true)
        && flag(&prop(ctx, id, "TextEditable", json!(true)), true)
        && !text.is_empty()
    {
        world::set_property(lua, ctx, id, "Text", json!(""))?;
        text.clear();
    }
    {
        let mut world = ctx.borrow_mut();
        world.focused_textbox = Some(id.to_owned());
        world.focused_text = text.clone();
        world.focused_text_revision = world.focused_text_revision.wrapping_add(1);
        world.focused_editor_revision = 0;
        world.focused_cursor = text.len().saturating_add(1).min(4097) as i32;
        world.focused_anchor = -1;
    }
    super::signals::fire(lua, ctx, id, "Focused", mlua::MultiValue::new())?;
    fire_textbox_service_signal(lua, ctx, "TextBoxFocused", id)?;
    Ok(mlua::MultiValue::new())
}
fn textbox_release_focus(
    lua: &mlua::Lua,
    ctx: &WorldRef,
    id: &str,
    args: mlua::MultiValue,
) -> mlua::Result<mlua::MultiValue> {
    if class(ctx, id) != "TextBox" {
        return Err(err("ReleaseFocus requires TextBox"));
    }
    let args: Vec<mlua::Value> = args.into_iter().collect();
    let submitted = match args.as_slice() {
        [] | [mlua::Value::Nil] => false,
        [mlua::Value::Boolean(b)] => *b,
        _ => return Err(err("ReleaseFocus expects an optional boolean")),
    };
    release_textbox_focus(lua, ctx, id, submitted)?;
    Ok(mlua::MultiValue::new())
}
fn textbox_is_focused(
    _lua: &mlua::Lua,
    ctx: &WorldRef,
    id: &str,
    args: mlua::MultiValue,
) -> mlua::Result<mlua::MultiValue> {
    if class(ctx, id) != "TextBox" {
        return Err(err("IsFocused requires TextBox"));
    }
    if !args.is_empty() {
        return Err(err("IsFocused takes no arguments"));
    }
    let focused = if ctx.borrow().focused_textbox.as_deref() == Some(id) {
        if textbox_is_focusable(ctx, id) {
            true
        } else {
            release_textbox_focus(_lua, ctx, id, false)?;
            false
        }
    } else {
        false
    };
    Ok(mlua::MultiValue::from_vec(vec![mlua::Value::Boolean(
        focused,
    )]))
}
fn textbox_value(ctx: &WorldRef, id: &str, key: &str) -> Option<i32> {
    if class(ctx, id) != "TextBox" {
        return None;
    }
    if ctx.borrow().focused_textbox.as_deref() != Some(id) || !textbox_is_focusable(ctx, id) {
        return Some(-1);
    }
    let world = ctx.borrow();
    Some(if key == "CursorPosition" {
        world.focused_cursor
    } else {
        world.focused_anchor
    })
}
fn cursor_position(lua: &mlua::Lua, ctx: &WorldRef, id: &str) -> mlua::Result<Option<mlua::Value>> {
    textbox_value(ctx, id, "CursorPosition")
        .map(|v| super::values::from_json(lua, &json!(v)))
        .transpose()
}
fn selection_start(lua: &mlua::Lua, ctx: &WorldRef, id: &str) -> mlua::Result<Option<mlua::Value>> {
    textbox_value(ctx, id, "SelectionStart")
        .map(|v| super::values::from_json(lua, &json!(v)))
        .transpose()
}
fn set_text_position(
    ctx: &WorldRef,
    id: &str,
    key: &str,
    value: mlua::Value,
    lua: &mlua::Lua,
) -> mlua::Result<bool> {
    if class(ctx, id) != "TextBox" || ctx.borrow().focused_textbox.as_deref() != Some(id) {
        return Ok(false);
    }
    let json = super::values::to_json(lua, &value)?;
    let number = json
        .as_i64()
        .ok_or_else(|| err(format!("{key} must be an integer")))?;
    if key == "CursorPosition" && !(1..=4097).contains(&number) {
        return Err(err("CursorPosition must be in 1..4097"));
    }
    if key == "SelectionStart" && number != -1 && !(1..=4097).contains(&number) {
        return Err(err("SelectionStart must be -1 or in 1..4097"));
    }
    let mut world = ctx.borrow_mut();
    if key == "CursorPosition" {
        world.focused_cursor = number as i32
    } else {
        world.focused_anchor = number as i32
    };
    world.focused_editor_revision = world.focused_editor_revision.saturating_add(1);
    Ok(true)
}
fn set_cursor_position(
    lua: &mlua::Lua,
    ctx: &WorldRef,
    id: &str,
    value: mlua::Value,
) -> mlua::Result<bool> {
    set_text_position(ctx, id, "CursorPosition", value, lua)
}
fn set_selection_start(
    lua: &mlua::Lua,
    ctx: &WorldRef,
    id: &str,
    value: mlua::Value,
) -> mlua::Result<bool> {
    set_text_position(ctx, id, "SelectionStart", value, lua)
}
fn readonly_absolute(_: &mlua::Lua, _: &WorldRef, _: &str, _: mlua::Value) -> mlua::Result<bool> {
    Err(err("absolute GUI layout properties are read-only"))
}
fn set_canvas_position(
    lua: &mlua::Lua,
    ctx: &WorldRef,
    id: &str,
    value: mlua::Value,
) -> mlua::Result<bool> {
    if !class_is(ctx, id, "ScrollingFrame") {
        return Ok(false);
    }
    let json = super::values::to_json(lua, &value)?;
    let requested = vector2(&json).ok_or_else(|| err("CanvasPosition requires Vector2"))?;
    if requested.iter().any(|v| !v.is_finite()) {
        return Err(err("CanvasPosition must be finite"));
    }
    let disp = DisplayInfo::from_world(&ctx.borrow());
    let (b, canvas) = with_layout_scratch(|scratch| -> Result<(Box2, [f64; 2]), String> {
        let b = box_for_scratch(ctx, id, disp, scratch, None, 0)?;
        if b.scale <= 0. {
            return Ok((b, [0., 0.]));
        }
        let shared = shared_id_for(ctx, id);
        let canvas = scroll_canvas_extent_scratch(ctx, id, &shared, b, scratch);
        Ok((b, canvas))
    })
    .map_err(err)?;
    if !read_bool(ctx, id, "ScrollingEnabled", true) || b.scale <= 0. {
        return Ok(true);
    }
    let axes = {
        let world = ctx.borrow();
        read_prop_parsed(&world, id, "ScrollingDirection", |v| Some(scrolling_axes(v)))
            .unwrap_or((true, true))
    };
    let bar = read_f64(ctx, id, "ScrollBarThickness", 12.).max(0.) * b.scale;
    let mut window = [b.w, b.h];
    let (mut horizontal, mut vertical) = (false, false);
    for _ in 0..4 {
        window = [
            (b.w - if vertical { bar } else { 0. }).max(0.),
            (b.h - if horizontal { bar } else { 0. }).max(0.),
        ];
        let h = axes.0 && canvas[0] > window[0];
        let v = axes.1 && canvas[1] > window[1];
        if h == horizontal && v == vertical {
            break;
        }
        horizontal = h;
        vertical = v;
    }
    let x = if horizontal {
        requested[0].clamp(0., ((canvas[0] - window[0]) / b.scale).max(0.))
    } else {
        0.
    };
    let y = if vertical {
        requested[1].clamp(0., ((canvas[1] - window[1]) / b.scale).max(0.))
    } else {
        0.
    };
    ctx.borrow_mut()
        .nodes
        .data_mut(id)
        .ok_or_else(|| err("scroll target disappeared"))?
        .local_overrides
        .insert("CanvasPosition".into(), json!({"$vector2":[x,y]}));
    Ok(true)
}

#[cfg(test)]
fn display(ctx: &WorldRef) -> Json {
    // Headless sessions have no renderer; fall back to a 1920x1080 viewport so
    // absolute UI geometry stays meaningful instead of collapsing to zero.
    match ctx.borrow().snapshot.get("display") {
        Some(value) => value.clone(),
        None => json!({
            "size":[1920.0,1080.0],
            "device_insets":[0,0,0,0],
            "core_insets":[0,0,0,0]
        }),
    }
}
fn absolute_value(
    lua: &mlua::Lua,
    ctx: &WorldRef,
    id: &str,
    key: &str,
) -> mlua::Result<Option<mlua::Value>> {
    // Layout can be unresolvable before a ScreenGui is parented (the engine
    // reports zero rather than throwing), so fall back to an empty box.
    let disp = DisplayInfo::from_world(&ctx.borrow());
    let b = with_layout_scratch(|scratch| box_for_scratch(ctx, id, disp, scratch, None, 0))
        .unwrap_or_default();
    let value = match key {
        "AbsoluteSize" => json!({"$vector2":[b.w,b.h]}),
        "AbsolutePosition" => json!({"$vector2":[b.x,b.y]}),
        "AbsoluteRotation" => json!(b.rotation),
        _ => return Ok(None),
    };
    super::values::from_json(lua, &value).map(Some)
}
fn absolute_size(lua: &mlua::Lua, ctx: &WorldRef, id: &str) -> mlua::Result<Option<mlua::Value>> {
    absolute_value(lua, ctx, id, "AbsoluteSize")
}
fn absolute_position(
    lua: &mlua::Lua,
    ctx: &WorldRef,
    id: &str,
) -> mlua::Result<Option<mlua::Value>> {
    absolute_value(lua, ctx, id, "AbsolutePosition")
}
fn absolute_rotation(
    lua: &mlua::Lua,
    ctx: &WorldRef,
    id: &str,
) -> mlua::Result<Option<mlua::Value>> {
    absolute_value(lua, ctx, id, "AbsoluteRotation")
}
fn display_vector(lua: &mlua::Lua, x: f64, y: f64) -> mlua::Result<mlua::Value> {
    super::values::from_json(lua, &json!({"$vector2":[x,y]}))
}
fn absolute_canvas_size(
    lua: &mlua::Lua,
    ctx: &WorldRef,
    id: &str,
) -> mlua::Result<Option<mlua::Value>> {
    if !class_is(ctx, id, "ScrollingFrame") {
        return Ok(None);
    }
    let disp = DisplayInfo::from_world(&ctx.borrow());
    let canvas = with_layout_scratch(|scratch| -> Result<[f64; 2], String> {
        let box_ = box_for_scratch(ctx, id, disp, scratch, None, 0)?;
        if !box_.attached {
            return Err("GUI target is not attached to the local display".into());
        }
        let shared = shared_id_for(ctx, id);
        Ok(scroll_canvas_extent_scratch(ctx, id, &shared, box_, scratch))
    })
    .map_err(err)?;
    display_vector(lua, canvas[0], canvas[1]).map(Some)
}
fn absolute_window_size(
    lua: &mlua::Lua,
    ctx: &WorldRef,
    id: &str,
) -> mlua::Result<Option<mlua::Value>> {
    if !class_is(ctx, id, "ScrollingFrame") {
        return Ok(None);
    }
    let disp = DisplayInfo::from_world(&ctx.borrow());
    let (box_, canvas) = with_layout_scratch(|scratch| -> Result<(Box2, [f64; 2]), String> {
        let box_ = box_for_scratch(ctx, id, disp, scratch, None, 0)?;
        if !box_.attached {
            return Err("GUI target is not attached to the local display".into());
        }
        let shared = shared_id_for(ctx, id);
        let canvas = scroll_canvas_extent_scratch(ctx, id, &shared, box_, scratch);
        Ok((box_, canvas))
    })
    .map_err(err)?;
    let axes = {
        let world = ctx.borrow();
        read_prop_parsed(&world, id, "ScrollingDirection", |v| Some(scrolling_axes(v)))
            .unwrap_or((true, true))
    };
    let bar = read_f64(ctx, id, "ScrollBarThickness", 12.).max(0.);
    let can_x = axes.0 && canvas[0] > box_.w;
    let can_y = axes.1 && canvas[1] > box_.h;
    display_vector(
        lua,
        (box_.w - if can_y { bar } else { 0. }).max(0.),
        (box_.h - if can_x { bar } else { 0. }).max(0.),
    )
    .map(Some)
}
fn canvas_position(lua: &mlua::Lua, ctx: &WorldRef, id: &str) -> mlua::Result<Option<mlua::Value>> {
    if !class_is(ctx, id, "ScrollingFrame") {
        return Ok(None);
    }
    let _ = scroll_by(ctx, id, [0., 0.]);
    let pos = read_vec2(ctx, id, "CanvasPosition").unwrap_or([0.; 2]);
    display_vector(lua, pos[0], pos[1]).map(Some)
}
fn absolute_content_size(
    lua: &mlua::Lua,
    ctx: &WorldRef,
    id: &str,
) -> mlua::Result<Option<mlua::Value>> {
    let cls = ctx
        .borrow()
        .nodes
        .class_name(id)
        .map(str::to_owned)
        .unwrap_or_default();
    if !matches!(
        cls.as_str(),
        "UIListLayout" | "UIGridLayout" | "UIPageLayout" | "UITableLayout"
    ) {
        return Ok(None);
    }
    let is_page = cls == "UIPageLayout";
    let container = parent(ctx, id).ok_or_else(|| err("layout has no parent"))?;
    let disp = DisplayInfo::from_world(&ctx.borrow());
    let (width, height) = with_layout_scratch(|scratch| -> Result<(f64, f64), String> {
        let area = box_for_scratch(ctx, &container, disp, scratch, None, 0)?;
        let container_shared = shared_id_for(ctx, &container);
        ensure_modifiers(ctx, &container, &container_shared, scratch);
        let range = scratch
            .modifiers
            .get(container_shared.as_ref())
            .unwrap()
            .gui_children_range;
        if is_page {
            let mut min_x = f64::INFINITY;
            let mut max_x = f64::NEG_INFINITY;
            let mut min_y = f64::INFINITY;
            let mut max_y = f64::NEG_INFINITY;
            let mut any = false;
            for idx in range.0..range.1 {
                let child = Arc::clone(&scratch.gui_children_arena[idx as usize]);
                if !ensure_gui_props(ctx, &child, &child, scratch).visible {
                    continue;
                }
                let b = box_for_scratch(ctx, &child, disp, scratch, None, 0)?;
                min_x = min_x.min(b.x - area.x);
                max_x = max_x.max(b.x - area.x + b.w);
                min_y = min_y.min(b.y - area.y);
                max_y = max_y.max(b.y - area.y + b.h);
                any = true;
            }
            if !any {
                return Ok((0., 0.));
            }
            return Ok(((max_x - min_x).max(0.), (max_y - min_y).max(0.)));
        }
        let mut width = 0f64;
        let mut height = 0f64;
        for idx in range.0..range.1 {
            let child = Arc::clone(&scratch.gui_children_arena[idx as usize]);
            if !ensure_gui_props(ctx, &child, &child, scratch).visible {
                continue;
            }
            let b = box_for_scratch(ctx, &child, disp, scratch, None, 0)?;
            width = width.max(b.x - area.x + b.w);
            height = height.max(b.y - area.y + b.h);
        }
        Ok((width, height))
    })
    .map_err(err)?;
    display_vector(lua, width.max(0.), height.max(0.)).map(Some)
}
fn absolute_cell_size(
    lua: &mlua::Lua,
    ctx: &WorldRef,
    id: &str,
) -> mlua::Result<Option<mlua::Value>> {
    if !class_is(ctx, id, "UIGridLayout") {
        return Ok(None);
    }
    let container = parent(ctx, id).ok_or_else(|| err("grid has no parent"))?;
    let disp = DisplayInfo::from_world(&ctx.borrow());
    let area = with_layout_scratch(|scratch| box_for_scratch(ctx, &container, disp, scratch, None, 0))
        .map_err(err)?;
    let (cw, ch) = absolute_cell_size_json(ctx, id, area);
    display_vector(lua, cw, ch).map(Some)
}
fn absolute_cell_count(
    lua: &mlua::Lua,
    ctx: &WorldRef,
    id: &str,
) -> mlua::Result<Option<mlua::Value>> {
    if !class_is(ctx, id, "UIGridLayout") {
        return Ok(None);
    }
    let container = parent(ctx, id).ok_or_else(|| err("grid has no parent"))?;
    let disp = DisplayInfo::from_world(&ctx.borrow());
    let (area, mut count) = with_layout_scratch(|scratch| -> Result<(Box2, usize), String> {
        let area = box_for_scratch(ctx, &container, disp, scratch, None, 0)?;
        let container_shared = shared_id_for(ctx, &container);
        ensure_modifiers(ctx, &container, &container_shared, scratch);
        let range = scratch
            .modifiers
            .get(container_shared.as_ref())
            .unwrap()
            .gui_children_range;
        let mut count = 0usize;
        for idx in range.0..range.1 {
            let child = Arc::clone(&scratch.gui_children_arena[idx as usize]);
            if ensure_gui_props(ctx, &child, &child, scratch).visible {
                count += 1;
            }
        }
        Ok((area, count))
    })
    .map_err(err)?;
    let _ = &mut count;
    let (cw, ch) = absolute_cell_size_json(ctx, id, area);
    let direction = read_enum(ctx, id, "FillDirection", 0);
    let (px, py) = {
        let world = ctx.borrow();
        read_prop_parsed(&world, id, "CellPadding", udim2).unwrap_or(([0., 5.], [0., 5.]))
    };
    let dx = px[0] * area.w + px[1] * area.scale;
    let dy = py[0] * area.h + py[1] * area.scale;
    let limit = read_f64(ctx, id, "FillDirectionMaxCells", 0.);
    let main = if direction == 0 { area.w } else { area.h };
    let size = if direction == 0 { cw } else { ch };
    let gap = if direction == 0 { dx } else { dy };
    let mut columns = if size + gap > 0. {
        ((main + gap) / (size + gap)).floor().max(1.) as usize
    } else {
        count.max(1)
    };
    if limit > 0. {
        columns = columns.min(limit as usize)
    }
    columns = columns.min(count.max(1));
    let rows = count.div_ceil(columns.max(1));
    let (x, y) = if direction == 0 {
        (columns, rows)
    } else {
        (rows, columns)
    };
    display_vector(lua, x as f64, y as f64).map(Some)
}
fn absolute_cell_size_json(ctx: &WorldRef, id: &str, area: Box2) -> (f64, f64) {
    let (x, y) = {
        let world = ctx.borrow();
        read_prop_parsed(&world, id, "CellSize", udim2).unwrap_or(([0., 100.], [0., 100.]))
    };
    (
        (x[0] * area.w + x[1] * area.scale).max(0.),
        (y[0] * area.h + y[1] * area.scale).max(0.),
    )
}

/// Build the v2 local frame consumed by the existing Rust render projection.
pub fn render(ctx: &WorldRef) -> mlua::Result<Json> {
    let world = ctx.borrow();
    let display =
        world.snapshot.get("display").cloned().unwrap_or_else(
            || json!({"size":[0,0],"device_insets":[0,0,0,0],"core_insets":[0,0,0,0]}),
        );
    let viewport = display.get("size").cloned().unwrap_or(json!([0, 0]));
    let sequence = world.sequence;
    let text_focus =
        json!({"id":super::input::focused_textbox(ctx),"revision":world.focused_text_revision});
    let text_editor = json!({"revision":world.focused_editor_revision,"cursor":world.focused_cursor.max(1),"anchor":if world.focused_anchor==0{-1}else{world.focused_anchor}});
    let ids = world::ordered_ids(ctx);
    drop(world);
    let mut frame = json!({"version":2,"sequence":sequence,"parts":[],"gui":[],"players":[],"viewport":viewport,"skippedParts":0,"skippedGui":0,"meshBounds":0,"terrainUnsupported":false});
    frame["drawings"] = super::drawing::scene(ctx);
    frame["textFocus"] = text_focus;
    frame["textEditor"] = text_editor;
    for id in &ids {
        if class_is(ctx, id, "Terrain") {
            frame["terrainUnsupported"] = json!(true)
        }
        if class_is(ctx, id, "Player")
            && frame["players"]
                .as_array()
                .is_some_and(|items| items.len() < MAX_PLAYERS)
        {
            let name = header_name_string(ctx, id);
            let display_name = prop(ctx, id, "DisplayName", json!(name));
            let is_local = ctx
                .borrow()
                .snapshot
                .get("local_player")
                .and_then(Json::as_str)
                == Some(id.as_str());
            frame["players"]
                .as_array_mut()
                .unwrap()
                .push(json!({"name":name,"displayName":display_name,"local":is_local}));
        }
    }
    let disp = DisplayInfo::from_json(&display);
    let mut bytes = 512usize;
    project_parts(ctx, &ids, &mut frame, &mut bytes);
    with_layout_scratch(|scratch| {
        for id in ids {
            if frame["gui"].as_array().is_some_and(|a| a.len() >= MAX_GUI) || bytes > MAX_BYTES {
                increment(&mut frame, "skippedGui");
                continue;
            }
            if !fast_is_gui_object(ctx, &id) || !is_visible(ctx, &id) {
                continue;
            }
            let cls = class(ctx, &id);
            let b = match box_for_scratch(ctx, &id, disp, scratch, None, 0) {
                Ok(v) => v,
                Err(_) => {
                    increment(&mut frame, "skippedGui");
                    continue;
                }
            };
            if !b.attached || b.w <= 0. || b.h <= 0. {
                continue;
            }
            let name = header_name_string(ctx, &id);
            let text = prop(ctx, &id, "Text", json!(""));
            let mut gui = json!({"id":id,"class":cls,"name":name,"box":[b.x,b.y,b.w,b.h,b.rotation],
                "background":prop(ctx,&id,"BackgroundColor3",json!({"$color3":[1,1,1]})),
                "backgroundTransparency":prop(ctx,&id,"BackgroundTransparency",json!(0)),"z":prop(ctx,&id,"ZIndex",json!(1)),
                "text":text.clone(),"textColor":prop(ctx,&id,"TextColor3",json!({"$color3":[0,0,0]})),
                "textSize":prop(ctx,&id,"TextSize",json!(14)),"textScaled":prop(ctx,&id,"TextScaled",json!(false)),
                "textTransparency":prop(ctx,&id,"TextTransparency",json!(0)),"image":prop(ctx,&id,"Image",json!("")),
                "imageTransparency":prop(ctx,&id,"ImageTransparency",json!(0)),"interactive":cls=="TextBox"||world::is_a(ctx,&id,"GuiButton"),
                "pointerTarget":if world::is_a(ctx,&id,"GuiButton"){id.clone()}else{String::new()},"textEditable":prop(ctx,&id,"TextEditable",json!(true))});
            if matches!(cls.as_str(), "TextLabel" | "TextButton" | "TextBox") {
                gui["textWrapped"] = prop(ctx, &id, "TextWrapped", json!(false));
                gui["lineHeight"] = prop(ctx, &id, "LineHeight", json!(1));
                gui["textScale"] = json!(b.scale);
                gui["multiLine"] = prop(ctx, &id, "MultiLine", json!(false));
                gui["textTruncate"] = enum_value(&prop(ctx, &id, "TextTruncate", Json::Null))
                    .map(|v| json!(v))
                    .unwrap_or(Json::Null);
                gui["maxVisibleGraphemes"] = prop(ctx, &id, "MaxVisibleGraphemes", json!(-1));
                let stroke_transparency =
                    read_f64(ctx, &id, "TextStrokeTransparency", 1.).clamp(0., 1.);
                if stroke_transparency < 1. {
                    gui["legacyTextStroke"] = json!({"color":prop(ctx,&id,"TextStrokeColor3",Json::Null),"transparency":stroke_transparency});
                }
                for (source, target) in [
                    ("TextXAlignment", "textXAlignment"),
                    ("TextYAlignment", "textYAlignment"),
                    ("TextDirection", "textDirection"),
                ] {
                    let v = prop(ctx, &id, source, Json::Null);
                    if let Some(v) = enum_value(&v) {
                        gui[target] = json!(v);
                    }
                }
                let font = prop(ctx, &id, "FontFace", Json::Null);
                if font.get("$font").is_some() {
                    gui["fontFace"] = font["$font"].clone();
                } else if !font.is_null() {
                    gui["fontFace"] = font;
                }
                if cls == "TextBox" {
                    gui["placeholderText"] = prop(ctx, &id, "PlaceholderText", json!(""));
                    gui["placeholderColor"] = prop(ctx, &id, "PlaceholderColor3", Json::Null);
                    gui["clearTextOnFocus"] = prop(ctx, &id, "ClearTextOnFocus", json!(true));
                }
                if component(ctx, &id, "UITextSizeConstraint").is_some() {
                    let (min, max) = text_size_constraint_bounds(ctx, &id, false);
                    gui["textSizeConstraint"] = json!([min, max]);
                }
                if read_bool(ctx, &id, "RichText", false) {
                    if let Some((content, runs)) = text.as_str().and_then(rich_text) {
                        gui["contentText"] = json!(content);
                        gui["richRuns"] = runs;
                    } else {
                        gui["richTextUnavailable"] = json!(true);
                    }
                }
            }
            let has_image = !gui["image"].as_str().unwrap_or("").is_empty()
                || (cls == "ImageButton"
                    && ["HoverImage", "PressedImage"].iter().any(|key| {
                        !prop(ctx, &id, key, json!(""))
                            .as_str()
                            .unwrap_or("")
                            .is_empty()
                    }));
            if matches!(cls.as_str(), "ImageLabel" | "ImageButton") && has_image {
                let scale_type = read_enum(ctx, &id, "ScaleType", 0);
                gui["imageMode"] = json!(scale_type);
                gui["imageColor"] = prop(ctx, &id, "ImageColor3", Json::Null);
                gui["imagePixelated"] = json!(read_enum(ctx, &id, "ResampleMode", 0) == 1);
                gui["imageOffset"] = prop(ctx, &id, "ImageRectOffset", Json::Null);
                gui["imageRect"] = prop(ctx, &id, "ImageRectSize", Json::Null);
                if scale_type == 1 {
                    gui["imageSlice"] = prop(ctx, &id, "SliceCenter", Json::Null);
                    gui["imageSliceScale"] = json!(read_f64(ctx, &id, "SliceScale", 1.) * b.scale);
                }
            }
            if cls == "ImageButton" {
                gui["imageHover"] = prop(ctx, &id, "HoverImage", json!(""));
                gui["imagePressed"] = prop(ctx, &id, "PressedImage", json!(""));
                gui["imageButtonEnabled"] = prop(ctx, &id, "Interactable", json!(true));
                if !gui["imageHover"].as_str().unwrap_or("").is_empty()
                    || !gui["imagePressed"].as_str().unwrap_or("").is_empty()
                {
                    gui["interactive"] = json!(true)
                }
            }
            if let Some(corner) = component(ctx, &id, "UICorner") {
                let radius = prop(ctx, &corner, "CornerRadius", json!({"$udim":[0,8]}));
                if let Some(radius) = udim(&radius, b.w.min(b.h), b.scale) {
                    gui["cornerRadius"] = json!(radius.clamp(0., b.w.min(b.h) * 0.5));
                }
            }
            let mut ancestor = Some(id.clone());
            let mut display_order = 0;
            let mut depth = 0;
            while let Some(node) = ancestor {
                if depth >= MAX_DEPTH {
                    break;
                }
                depth += 1;
                if class_is(ctx, &node, "ScreenGui") {
                    display_order = read_f64(ctx, &node, "DisplayOrder", 0.) as i64;
                    break;
                }
                ancestor = parent(ctx, &node)
            }
            gui["displayOrder"] = json!(display_order);
            let mut p = parent(ctx, &id);
            let mut clip: Option<[f64; 4]> = None;
            let mut depth = 0;
            let starter_gui = ctx.borrow().services.get("StarterGui").cloned();
            let rotation_clips = starter_gui.as_deref().is_some_and(|starter| {
                read_bool(ctx, starter, "ClipsDescendantsSupportsRotation", false)
            });
            while b.rotation == 0. || rotation_clips {
                let Some(parent_id) = p else { break };
                if depth >= MAX_DEPTH {
                    break;
                }
                depth += 1;
                if fast_is_gui_object(ctx, &parent_id)
                    && read_bool(ctx, &parent_id, "ClipsDescendants", false)
                {
                    if let Ok(bounds) = box_for_scratch(ctx, &parent_id, disp, scratch, None, 0) {
                        let rect = [bounds.x, bounds.y, bounds.x + bounds.w, bounds.y + bounds.h];
                        if bounds.rotation != 0. {
                            p = parent(ctx, &parent_id);
                            continue;
                        }
                        clip = Some(match clip {
                            Some(old) => [
                                old[0].max(rect[0]),
                                old[1].max(rect[1]),
                                old[2].min(rect[2]),
                                old[3].min(rect[3]),
                            ],
                            None => rect,
                        });
                    }
                }
                p = parent(ctx, &parent_id);
            }
            if let Some([l, t, r, bottom]) = clip {
                gui["clip"] = json!([l, t, (r - l).max(0.), (bottom - t).max(0.)]);
            }
            if matches!(
                cls.as_str(),
                "Frame"
                    | "TextLabel"
                    | "TextButton"
                    | "ImageLabel"
                    | "ImageButton"
                    | "ViewportFrame"
            ) {
                let mut outline: Option<(f64, Json)> = None;
                let mut borders: Vec<(f64, Json)> = Vec::new();
                let shortest = b.w.min(b.h);
                for stroke in world::children(ctx, &id)
                    .into_iter()
                    .filter(|child| class_is(ctx, child, "UIStroke"))
                {
                    if !read_bool(ctx, &stroke, "Enabled", true) {
                        continue;
                    }
                    let thickness = read_f64(ctx, &stroke, "Thickness", 1.);
                    let transparency = read_f64(ctx, &stroke, "Transparency", 0.).clamp(0., 1.);
                    if thickness <= 0. || transparency >= 1. {
                        continue;
                    }
                    let is_outline = matches!(cls.as_str(), "TextLabel" | "TextButton" | "TextBox")
                        && read_enum(ctx, &stroke, "ApplyStrokeMode", 0) == 0;
                    let scaled = read_enum(ctx, &stroke, "StrokeSizingMode", 0) == 1;
                    let z = read_f64(ctx, &stroke, "ZIndex", 1.);
                    let width = if scaled && !is_outline {
                        thickness * shortest
                    } else {
                        thickness
                    };
                    let mut out = json!({"color":prop(ctx,&stroke,"Color",json!({"$color3":[0,0,0]})),"thickness":width.min(1000.),"transparency":transparency});
                    if is_outline {
                        if outline.as_ref().is_some_and(|(old, _)| z <= *old) {
                            continue;
                        }
                        out["scaled"] = json!(scaled);
                        outline = Some((z, out));
                    } else {
                        let position = read_enum(ctx, &stroke, "BorderStrokePosition", 1);
                        let join = read_enum(ctx, &stroke, "LineJoinMode", 0);
                        if position != 1 {
                            out["position"] = json!(position)
                        }
                        if join != 0 {
                            out["join"] = json!(join)
                        }
                        let insertion = borders.partition_point(|(order, _)| *order <= z);
                        borders.insert(insertion, (z, out));
                        if borders.len() > 8 {
                            borders.remove(0);
                        }
                    }
                }
                if let Some((_, value)) = outline {
                    gui["textOutline"] = value
                }
                if let Some((_, value)) = borders.last() {
                    gui["stroke"] = value.clone();
                    if borders.len() > 1 {
                        gui["borderStrokes"] =
                            json!(borders.iter().map(|(_, v)| v.clone()).collect::<Vec<_>>())
                    }
                }
            }
            let mut ancestor = parent(ctx, &id);
            let mut depth = 0;
            while let Some(scroll) = ancestor {
                if depth >= MAX_DEPTH {
                    break;
                }
                depth += 1;
                if class_is(ctx, &scroll, "ScreenGui") {
                    break;
                }
                if class_is(ctx, &scroll, "ScrollingFrame")
                    && read_bool(ctx, &scroll, "ScrollingEnabled", true)
                {
                    if let Ok(view) = box_for_scratch(ctx, &scroll, disp, scratch, None, 0) {
                        gui["scrollViewport"] = json!([view.w, view.h]);
                        gui["scrollTarget"] = json!(scroll);
                        break;
                    }
                }
                ancestor = parent(ctx, &scroll);
            }
            let size = gui.to_string().len();
            bytes += size;
            if bytes <= MAX_BYTES {
                frame["gui"].as_array_mut().unwrap().push(gui)
            }
        }
    });
    for drawing in super::drawing::project_legacy_circles(ctx) {
        if frame["gui"].as_array().is_some_and(|a| a.len() < MAX_GUI) {
            frame["gui"].as_array_mut().unwrap().push(drawing);
        } else {
            increment(&mut frame, "skippedGui");
        }
    }
    Ok(frame)
}

#[cfg(test)]
mod perf_invariants {
    use super::*;
    use crate::engine_world_projection::ProjectionContext;
    use crate::engine_world_view::SharedWorldView;
    use rove_client_core::world::WorldStore;
    use std::rc::Rc;

    #[test]
    fn projected_gui_layout_hit_test_and_render_do_not_materialize_node_wrappers() {
        let store = WorldStore::from_snapshot(&json!({
            "version": 1,
            "sequence": 3,
            "nodes": [
                {"id": "game", "class_name": "DataModel", "name": "Game", "parent": null, "properties": {}},
                {"id": "ws", "class_name": "Workspace", "name": "Workspace", "parent": "game", "properties": {}},
                {"id": "players", "class_name": "Players", "name": "Players", "parent": "game", "properties": {}},
                {"id": "player", "class_name": "Player", "name": "tester", "parent": "players", "properties": {"DisplayName": "Tester"}},
                {"id": "pg", "class_name": "PlayerGui", "name": "PlayerGui", "parent": "player", "properties": {}},
                {"id": "sg", "class_name": "ScreenGui", "name": "MainGui", "parent": "pg", "properties": {
                    "Enabled": true, "DisplayOrder": 2, "ZIndexBehavior": {"$enum": {"value": 1}}
                }},
                {"id": "clip", "class_name": "Frame", "name": "Clipper", "parent": "sg", "properties": {
                    "Position": {"$udim2": [{"$udim": [0, 40]}, {"$udim": [0, 50]}]},
                    "Size": {"$udim2": [{"$udim": [0, 300]}, {"$udim": [0, 200]}]},
                    "AnchorPoint": {"$vector2": [0, 0]},
                    "Rotation": 0, "Visible": true, "ZIndex": 1, "ClipsDescendants": true
                }},
                {"id": "pad", "class_name": "UIPadding", "name": "UIPadding", "parent": "clip", "properties": {
                    "PaddingLeft": {"$udim": [0, 10]}, "PaddingTop": {"$udim": [0, 8]}
                }},
                {"id": "list", "class_name": "UIListLayout", "name": "UIListLayout", "parent": "clip", "properties": {
                    "FillDirection": {"$enum": {"value": 1}}, "SortOrder": {"$enum": {"value": 2}}, "Padding": {"$udim": [0, 4]}
                }},
                {"id": "btn1", "class_name": "TextButton", "name": "First", "parent": "clip", "properties": {
                    "Position": {"$udim2": [{"$udim": [0, 0]}, {"$udim": [0, 0]}]},
                    "Size": {"$udim2": [{"$udim": [0, 120]}, {"$udim": [0, 30]}]},
                    "Visible": true, "ZIndex": 3, "LayoutOrder": 1, "Text": "Click"
                }},
                {"id": "btn2", "class_name": "TextButton", "name": "Second", "parent": "clip", "properties": {
                    "Position": {"$udim2": [{"$udim": [0, 0]}, {"$udim": [0, 0]}]},
                    "Size": {"$udim2": [{"$udim": [0, 120]}, {"$udim": [0, 30]}]},
                    "Visible": true, "ZIndex": 5, "LayoutOrder": 2, "Text": "Next"
                }},
                {"id": "part1", "class_name": "Part", "name": "Floor", "parent": "ws", "properties": {
                    "Position": {"$vector3": [0, 0, 0]}, "Size": {"$vector3": [10, 1, 10]}
                }}
            ]
        }))
        .unwrap();
        let proj_ctx = ProjectionContext::from_parts(Arc::new(HashMap::new()), HashMap::new());
        let shared = SharedWorldView::projected(store.view(), proj_ctx);
        let header = json!({
            "version": 1,
            "sequence": 3,
            "local_player": "player",
            "display": {"size": [800, 600], "device_insets": [0, 0, 0, 0], "core_insets": [0, 0, 0, 0]},
            "services": {"Workspace": "ws", "Players": "players"}
        });
        let lua = mlua::Lua::new();
        let ctx = Rc::new(RefCell::new(
            world::World::from_snapshot(&header, Some(&shared)).unwrap(),
        ));
        super::super::scheduler::install(
            &lua,
            &Rc::new(RefCell::new(super::super::scheduler::Scheduler::new())),
        )
        .unwrap();
        super::super::errors::install(&lua).unwrap();
        super::super::enums::install(&lua).unwrap();
        super::super::numeric::install(&lua).unwrap();
        super::super::value_types::install(&lua).unwrap();
        world::install(&lua, &ctx).unwrap();
        install(&lua, &ctx).unwrap();

        let baseline_materialized = ctx.borrow().nodes.materialized_count();
        for gui_or_part in ["sg", "clip", "pad", "list", "btn1", "btn2", "part1"] {
            assert!(
                !ctx.borrow().nodes.is_materialized(gui_or_part),
                "{gui_or_part} unexpectedly materialized at baseline"
            );
        }

        assert_eq!(layout_bounds(&ctx, "btn1").unwrap(), [50., 58., 120., 30., 0.]);
        assert_eq!(layout_bounds(&ctx, "btn2").unwrap(), [50., 92., 120., 30., 0.]);
        assert!(is_visible(&ctx, "btn2"));

        let hit_names: Vec<String> = lua
            .load(
                r#"
                local pg = game:GetService("Players").tester.PlayerGui
                local hits = pg:GetGuiObjectsAtPosition(80, 70)
                local out = {}
                for i, h in ipairs(hits) do out[i] = h.Name end
                return out
                "#,
            )
            .eval()
            .unwrap();
        assert_eq!(hit_names, vec!["First", "Clipper"]);

        let rendered = render(&ctx).unwrap();
        assert_eq!(rendered["gui"].as_array().unwrap().len(), 3);
        assert_eq!(rendered["parts"].as_array().unwrap().len(), 1);
        assert_eq!(ctx.borrow().nodes.materialized_count(), baseline_materialized);
        for gui_or_part in ["sg", "clip", "pad", "list", "btn1", "btn2", "part1"] {
            assert!(
                !ctx.borrow().nodes.is_materialized(gui_or_part),
                "{gui_or_part} materialized during layout/hit-test/render"
            );
        }
    }
}
