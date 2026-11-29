//! VM-local Drawing objects and bounded vector-scene export.
//!
//! Objects live in the Lua VM's local World. They are never server-owned
//! Instances and never access the operating system or a remote asset service.

use super::{numeric, source_helpers, values, world::WorldRef};
use base64::{engine::general_purpose::STANDARD as BASE64, Engine as _};
use mlua::{
    AnyUserData, Lua, MetaMethod, Result, UserData, UserDataFields, UserDataMethods, Value,
};
use serde_json::{json, Map, Value as Json};
use std::{cell::RefCell, collections::BTreeMap, rc::Rc};

const MAX_OBJECTS: usize = 512;
const MAX_STRING: usize = 128 * 1024;
const MAX_IMAGE_BYTES: usize = 256 * 1024;
const MAX_IMAGE_DIMENSION: u32 = 16_384;
const MAX_SVG: usize = 1024 * 1024;
const MAX_SCENE_BYTES: usize = 1024 * 1024;
const MAX_SURFACE: f64 = 4096.;
const SCENE_KEY: &str = "drawing_scene";

type SceneRef = Rc<RefCell<Scene>>;

struct Scene {
    world: WorldRef,
    next_id: u64,
    objects: BTreeMap<u64, Object>,
}

#[derive(Clone)]
struct Object {
    kind: String,
    properties: Map<String, Json>,
    explicit_size: bool,
}

#[derive(Clone)]
struct DrawingHandle {
    scene: SceneRef,
    id: u64,
}

fn error(message: impl Into<String>) -> mlua::Error {
    mlua::Error::RuntimeError(message.into())
}

fn vector(x: f64, y: f64) -> Json {
    json!({"$vector2":[x,y]})
}

fn color(r: f64, g: f64, b: f64) -> Json {
    json!({"$color3":[r,g,b]})
}

fn defaults(kind: &str) -> Option<Map<String, Json>> {
    let mut properties = Map::from_iter([
        ("Visible".into(), json!(false)),
        ("ZIndex".into(), json!(1)),
        ("Transparency".into(), json!(1)),
        ("Color".into(), color(1., 1., 1.)),
    ]);
    match kind {
        "Line" => {
            properties.insert("From".into(), vector(0., 0.));
            properties.insert("To".into(), vector(0., 0.));
            properties.insert("Thickness".into(), json!(1));
        }
        "Triangle" | "Quad" => {
            for key in ["PointA", "PointB", "PointC"] {
                properties.insert(key.into(), vector(0., 0.));
            }
            if kind == "Quad" {
                properties.insert("PointD".into(), vector(0., 0.));
            }
            properties.insert("Thickness".into(), json!(1));
            properties.insert("Filled".into(), json!(false));
        }
        "Square" | "Circle" | "Text" | "Image" => {
            properties.insert("Position".into(), vector(500., 500.));
            match kind {
                "Square" => {
                    properties.insert("Size".into(), vector(25., 25.));
                    properties.insert("Thickness".into(), json!(1));
                    properties.insert("Filled".into(), json!(false));
                }
                "Circle" => {
                    properties.insert("Radius".into(), json!(5));
                    properties.insert("Thickness".into(), json!(1));
                    properties.insert("Filled".into(), json!(false));
                    properties.insert("NumSides".into(), json!(12));
                }
                "Image" => {
                    properties.insert("Size".into(), vector(64., 64.));
                    properties.insert("Data".into(), json!(""));
                    properties.insert("Rounding".into(), json!(0));
                }
                "Text" => {
                    properties.insert("Text".into(), json!(""));
                    properties.insert("Size".into(), json!(16));
                    properties.insert("Font".into(), json!(0));
                    properties.insert("Center".into(), json!(false));
                    properties.insert("Outline".into(), json!(false));
                    properties.insert("OutlineColor".into(), color(0., 0., 0.));
                    properties.insert("OutlineOpacity".into(), json!(1));
                }
                _ => unreachable!(),
            }
        }
        _ => return None,
    }
    Some(properties)
}

fn is_finite_number(value: &Value) -> Option<f64> {
    let number = match value {
        Value::Integer(value) => *value as f64,
        Value::Number(value) => *value,
        _ => return None,
    };
    number.is_finite().then_some(number)
}

fn property_kind(value: &Json) -> &'static str {
    if value.get("$vector2").is_some() {
        "Vector2"
    } else if value.get("$color3").is_some() {
        "Color3"
    } else if value.is_boolean() {
        "boolean"
    } else if value.is_number() {
        "number"
    } else if value.is_string() || value.get("$bytes_hex").is_some() {
        "string"
    } else {
        "unsupported"
    }
}

fn check_property(_lua: &Lua, key: &str, current: &Json, value: &Value) -> Result<Json> {
    let expected = property_kind(current);
    match expected {
        "number" => {
            let number = is_finite_number(value)
                .ok_or_else(|| error(format!("Drawing {key} must be a finite number")))?;
            if matches!(key, "Radius" | "Thickness" | "Rounding" | "Size") && number < 0. {
                return Err(error(format!("Drawing {key} must be nonnegative")));
            }
            if key == "Transparency" && !(0. ..=1.).contains(&number) {
                return Err(error("Transparency must be 0..1"));
            }
            if key == "OutlineOpacity" && !(0. ..=1.).contains(&number) {
                return Err(error("OutlineOpacity must be 0..1"));
            }
            if key == "NumSides" && (number.fract() != 0. || !(0. ..=1024.).contains(&number)) {
                return Err(error("Circle NumSides must be an integer from 0 to 1024"));
            }
            if key == "Font" && (number.fract() != 0. || !(0. ..=3.).contains(&number)) {
                return Err(error("unknown Drawing font"));
            }
            if matches!(key, "Font" | "NumSides" | "ZIndex")
                && number.fract() == 0.
                && number >= (i64::MIN as f64)
                && number < (i64::MAX as f64)
            {
                Ok(json!(number as i64))
            } else {
                Ok(json!(number))
            }
        }
        "boolean" => match value {
            Value::Boolean(value) => Ok(json!(value)),
            _ => Err(error(format!("Drawing {key} must be a boolean"))),
        },
        "string" => {
            let Value::String(value) = value else {
                return Err(error(format!("Drawing {key} must be a string")));
            };
            let bytes = value.as_bytes();
            let limit = if key == "Data" {
                MAX_IMAGE_BYTES
            } else {
                MAX_STRING
            };
            if bytes.len() > limit {
                return Err(error("Drawing string exceeds limit"));
            }
            match std::str::from_utf8(&bytes) {
                Ok(text) => Ok(Json::String(text.to_owned())),
                Err(_) if key == "Text" => Err(error("Drawing Text must be valid UTF-8")),
                Err(_) => {
                    let mut hex = String::with_capacity(bytes.len() * 2);
                    for byte in bytes.iter() {
                        use std::fmt::Write as _;
                        let _ = write!(&mut hex, "{byte:02x}");
                    }
                    Ok(json!({"$bytes_hex":hex}))
                }
            }
        }
        "Vector2" => {
            let Value::UserData(data) = value else {
                return Err(error(format!("Drawing {key} must be a Vector2")));
            };
            let v2 = data
                .borrow::<numeric::Vector2>()
                .map_err(|_| error(format!("Drawing {key} must be a Vector2")))?;
            if !v2.x.is_finite() || !v2.y.is_finite() || v2.x.abs() >= 1e7 || v2.y.abs() >= 1e7 {
                return Err(error("Drawing coordinates must be finite and bounded"));
            }
            Ok(vector(v2.x, v2.y))
        }
        "Color3" => {
            let Value::UserData(data) = value else {
                return Err(error(format!("Drawing {key} must be a Color3")));
            };
            let c3 = data
                .borrow::<numeric::Color3>()
                .map_err(|_| error(format!("Drawing {key} must be a Color3")))?;
            if !c3.r.is_finite() || !c3.g.is_finite() || !c3.b.is_finite() {
                return Err(error("Drawing color components must be finite"));
            }
            Ok(color(c3.r, c3.g, c3.b))
        }
        _ => Err(error("Drawing property has an unsupported declared type")),
    }
}

fn sync_world(scene: &Scene) {
    let objects = scene_json(scene);
    if objects.to_string().len() > MAX_SCENE_BYTES {
        return;
    }
    scene
        .world
        .borrow_mut()
        .effects
        .insert(SCENE_KEY.into(), objects);
}

fn scene_json(scene: &Scene) -> Json {
    let objects = scene
        .objects
        .iter()
        .map(|(id, object)| json!({"id":id,"kind":object.kind,"properties":object.properties}))
        .collect::<Vec<_>>();
    json!(objects)
}

pub(crate) fn scene(ctx: &WorldRef) -> Json {
    ctx.borrow()
        .effects
        .get(SCENE_KEY)
        .cloned()
        .unwrap_or_else(|| json!([]))
}

/// Republish this VM's persistent drawing scene before frame projection.
/// Session effects are drained after each command, so render calls invoke this
/// after scripts have run and before `gui::render` reads the local scene.
pub fn publish(lua: &Lua) -> Result<()> {
    let scene = scene_ref_from_lua(lua)?;
    sync_world(&scene.borrow());
    Ok(())
}

/// Remove the temporary effect after the frame JSON has copied its drawing
/// payload so it is not returned as a script mutation on the next command.
pub fn clear_published(ctx: &WorldRef) {
    ctx.borrow_mut().effects.remove(SCENE_KEY);
}

/// The old Drawing Circle is backed by a CoreGui Frame, UICorner, and
/// UIStroke. Project that exact supported surface into the regular GUI list;
/// the remaining primitive shapes are carried in the drawings scene payload.
pub(crate) fn project_legacy_circles(ctx: &WorldRef) -> Vec<Json> {
    let current_scene = scene(ctx);
    let Some(objects) = current_scene.as_array().cloned() else {
        return Vec::new();
    };
    objects
        .into_iter()
        .filter_map(|object| {
            if object.get("kind")?.as_str()? != "Circle" {
                return None;
            }
            let id = object.get("id")?.as_u64()?;
            let p = object.get("properties")?.as_object()?;
            if !p.get("Visible")?.as_bool()? {
                return None;
            }
            let (x, y) = point(p, "Position").ok()?;
            let radius = number(p, "Radius", 0.);
            let thickness = number(p, "Thickness", 0.);
            let transparency = number(p, "Transparency", 1.);
            let color = p.get("Color")?.clone();
            let filled = bool_property(p, "Filled");
            let z = p.get("ZIndex").cloned().unwrap_or(json!(1));
            let mut gui = json!({
                "id":format!("drawing:{id}"),
                "class":"Frame",
                "name":"DrawingCircle",
                "box":[x-radius,y-radius,radius*2.,radius*2.,0.],
                "background":color,
                "backgroundTransparency":if filled {1.-transparency} else {1.},
                "z":z,
                "text":"",
                "textColor":{"$color3":[0,0,0]},
                "textSize":14,
                "textScaled":false,
                "image":"",
                "interactive":false,
                "pointerTarget":"",
                "displayOrder":1000,
                "cornerRadius":radius
            });
            if thickness > 0. {
                gui["stroke"] = json!({
                    "color":color,
                    "thickness":thickness,
                    "transparency":1.-transparency,
                    "joins":"round",
                    "sizing":"fixed"
                });
            }
            Some(gui)
        })
        .collect()
}

fn measure_text_bounds(text: &str, size: f64, font: u64) -> (f64, f64) {
    if text.is_empty() || size <= 0. {
        return (0., 0.);
    }
    let mut max_width: f64 = 0.;
    let mut lines: usize = 0;
    for raw_line in text.split('\n') {
        let line = raw_line.strip_suffix('\r').unwrap_or(raw_line);
        let line_units: f64 = if font == 3 {
            line.chars()
                .map(|ch| if ch.len_utf8() >= 3 { 1.0 } else { 0.6 })
                .sum()
        } else {
            let font_scale = match font {
                1 => 0.96,
                2 => 1.02,
                _ => 1.0,
            };
            line.chars()
                .map(|ch| {
                    let base = match ch {
                        ' ' | '\t' => 0.30,
                        'i' | 'l' | '!' | '|' | '.' | ',' | ':' | ';' | '\'' => 0.28,
                        'I' | 'j' | 't' | 'f' | 'r' | '(' | ')' | '[' | ']' => 0.36,
                        'm' | 'w' | 'M' | 'W' | '@' | '%' => 0.82,
                        c if c.is_ascii_uppercase() => 0.64,
                        c if c.len_utf8() >= 3 => 1.0,
                        _ => 0.55,
                    };
                    base * font_scale
                })
                .sum()
        };
        max_width = max_width.max(line_units * size);
        lines += 1;
    }
    (max_width, (lines as f64) * size)
}

fn expect_handle(
    value: &Value,
    expected_scene: &SceneRef,
) -> Result<mlua::UserDataRef<DrawingHandle>> {
    let Value::UserData(userdata) = value else {
        return Err(error("expected Drawing render object"));
    };
    let handle = userdata
        .borrow::<DrawingHandle>()
        .map_err(|_| error("expected Drawing render object"))?;
    if !Rc::ptr_eq(&handle.scene, expected_scene) {
        return Err(error("drawing object belongs to another VM"));
    }
    Ok(handle)
}

fn expect_property_key(key: &Value) -> Result<String> {
    let Value::String(name) = key else {
        return Err(error("Drawing property name must be a string"));
    };
    name.to_str()
        .map(|s| s.to_owned())
        .map_err(|_| error("Drawing property name must be valid UTF-8"))
}

fn get_property(handle: &DrawingHandle, key: &str) -> Result<Option<Json>> {
    let scene = handle.scene.borrow();
    if key == "__OBJECT_EXISTS" {
        return Ok(Some(json!(scene.objects.contains_key(&handle.id))));
    }
    let Some(object) = scene.objects.get(&handle.id) else {
        return Ok(None);
    };
    if key == "TextBounds" && object.kind == "Text" {
        let text = object
            .properties
            .get("Text")
            .and_then(Json::as_str)
            .unwrap_or_default();
        let size = number(&object.properties, "Size", 16.);
        let font = number(&object.properties, "Font", 0.).round() as u64;
        let (w, h) = measure_text_bounds(text, size, font);
        return Ok(Some(vector(w, h)));
    }
    object
        .properties
        .get(key)
        .cloned()
        .map(Some)
        .ok_or_else(|| error(format!("unknown Drawing property: {key}")))
}

fn set_property(lua: &Lua, handle: &DrawingHandle, key: &str, value: &Value) -> Result<()> {
    let mut scene = handle.scene.borrow_mut();
    let (old_value, old_size, old_explicit_size) = {
        let object = scene
            .objects
            .get_mut(&handle.id)
            .ok_or_else(|| error("drawing object is destroyed or invalid"))?;
        if matches!(key, "__OBJECT_EXISTS" | "Remove" | "Destroy")
            || (object.kind == "Text" && key == "TextBounds")
        {
            return Err(error(format!("Drawing property {key} is read-only")));
        }
        let current = object
            .properties
            .get(key)
            .ok_or_else(|| error(format!("unknown Drawing property: {key}")))?;
        let new_value = check_property(lua, key, current, value)?;
        let auto_dimensions = if object.kind == "Image" && key == "Data" {
            let bytes = image_bytes(lua, &new_value)?;
            if bytes.is_empty() {
                None
            } else {
                parse_image_header(&bytes)?.1
            }
        } else {
            None
        };
        let old_value = current.clone();
        let old_size = object.properties.get("Size").cloned();
        let old_explicit_size = object.explicit_size;
        object.properties.insert(key.into(), new_value);
        if object.kind == "Image" {
            if key == "Size" {
                object.explicit_size = true;
            } else if key == "Data" && !object.explicit_size {
                if let Some((w, h)) = auto_dimensions {
                    object
                        .properties
                        .insert("Size".into(), vector(w as f64, h as f64));
                }
            }
        }
        (old_value, old_size, old_explicit_size)
    };
    if scene_json(&scene).to_string().len() > MAX_SCENE_BYTES {
        let object = scene
            .objects
            .get_mut(&handle.id)
            .expect("object exists while setting property");
        object.properties.insert(key.into(), old_value);
        if let Some(size) = old_size {
            object.properties.insert("Size".into(), size);
        }
        object.explicit_size = old_explicit_size;
        return Err(error("Drawing scene exceeds 1 MiB"));
    }
    sync_world(&scene);
    Ok(())
}

fn remove(handle: &DrawingHandle) {
    let mut scene = handle.scene.borrow_mut();
    if scene.objects.remove(&handle.id).is_some() {
        sync_world(&scene);
    }
}

impl UserData for DrawingHandle {
    fn add_fields<F: UserDataFields<Self>>(fields: &mut F) {
        fields.add_meta_field("__type", "DrawingObject");
    }

    fn add_methods<M: UserDataMethods<Self>>(methods: &mut M) {
        methods.add_meta_method(MetaMethod::Index, |lua, this, key: Value| {
            let key = expect_property_key(&key)?;
            if matches!(key.as_str(), "Remove" | "Destroy") {
                let handle = this.clone();
                let func = lua.create_function(move |_, _: Value| {
                    remove(&handle);
                    Ok(())
                })?;
                super::closures::mark_executor_closure(lua, &func)?;
                return Ok(Value::Function(func));
            }
            match get_property(this, &key)? {
                Some(value) => values::from_json(lua, &value),
                None => Ok(Value::Nil),
            }
        });
        methods.add_meta_method_mut(
            MetaMethod::NewIndex,
            |lua, this, (key, value): (Value, Value)| {
                let key = expect_property_key(&key)?;
                set_property(lua, this, &key, &value)
            },
        );
        methods.add_meta_method(MetaMethod::ToString, |_, this, ()| {
            Ok(format!("DrawingObject({})", this.id))
        });
    }
}

fn new_object(lua: &Lua, scene_ref: &SceneRef, kind: &str) -> Result<AnyUserData> {
    let id = {
        let mut scene = scene_ref.borrow_mut();
        if scene.objects.len() >= MAX_OBJECTS {
            return Err(error("drawing object limit exceeded"));
        }
        let properties = defaults(kind).ok_or_else(|| error("unknown Drawing type"))?;
        scene.next_id = scene.next_id.saturating_add(1);
        let id = scene.next_id;
        scene.objects.insert(
            id,
            Object {
                kind: kind.into(),
                properties,
                explicit_size: false,
            },
        );
        sync_world(&scene);
        id
    };
    lua.create_userdata(DrawingHandle {
        scene: scene_ref.clone(),
        id,
    })
}

fn scene_ref_from_lua(lua: &Lua) -> Result<SceneRef> {
    lua.app_data_ref::<SceneRef>()
        .map(|scene| scene.clone())
        .ok_or_else(|| error("Drawing is not installed"))
}

fn vector2(value: &Json) -> Result<(f64, f64)> {
    let pair = value
        .get("$vector2")
        .and_then(Json::as_array)
        .filter(|pair| pair.len() == 2)
        .ok_or_else(|| error("Drawing Vector2 value is malformed"))?;
    Ok((
        pair[0].as_f64().ok_or_else(|| error("invalid Vector2 X"))?,
        pair[1].as_f64().ok_or_else(|| error("invalid Vector2 Y"))?,
    ))
}

fn point(properties: &Map<String, Json>, key: &str) -> Result<(f64, f64)> {
    vector2(
        properties
            .get(key)
            .ok_or_else(|| error(format!("missing Drawing {key}")))?,
    )
}

fn number(properties: &Map<String, Json>, key: &str, fallback: f64) -> f64 {
    properties
        .get(key)
        .and_then(Json::as_f64)
        .unwrap_or(fallback)
}

fn bool_property(properties: &Map<String, Json>, key: &str) -> bool {
    properties.get(key).and_then(Json::as_bool).unwrap_or(false)
}

fn text_property<'a>(properties: &'a Map<String, Json>, key: &str) -> &'a str {
    properties
        .get(key)
        .and_then(Json::as_str)
        .unwrap_or_default()
}

fn escape_xml(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

fn color_css(value: &Json) -> Result<String> {
    let parts = value
        .get("$color3")
        .and_then(Json::as_array)
        .filter(|parts| parts.len() == 3)
        .ok_or_else(|| error("Drawing Color3 value is malformed"))?;
    let channels = parts
        .iter()
        .map(|v| {
            let v = v.as_f64().ok_or_else(|| error("invalid color component"))?;
            Ok((v.clamp(0., 1.) * 255.).round() as u8)
        })
        .collect::<Result<Vec<_>>>()?;
    Ok(format!(
        "rgb({},{},{})",
        channels[0], channels[1], channels[2]
    ))
}

fn svg_style(properties: &Map<String, Json>, filled: bool) -> Result<String> {
    let color = color_css(properties.get("Color").unwrap_or(&Json::Null))?;
    Ok(format!(
        " opacity=\"{}\" stroke=\"{}\" stroke-width=\"{}\" fill=\"{}\"",
        number(properties, "Transparency", 1.),
        color,
        number(properties, "Thickness", 0.),
        if filled { color.as_str() } else { "none" }
    ))
}

fn svg_for_object(lua: &Lua, scene: &Scene, id: u64, object: &Object) -> Result<String> {
    let p = &object.properties;
    let color = color_css(p.get("Color").unwrap_or(&Json::Null))?;
    let style = svg_style(p, bool_property(p, "Filled"))?;
    let output = match object.kind.as_str() {
        "Square" => {
            let (x, y) = point(p, "Position")?;
            let (w, h) = point(p, "Size")?;
            format!(
                "<rect x=\"{x}\" y=\"{y}\" width=\"{}\" height=\"{}\"{style}/>",
                w.max(0.),
                h.max(0.)
            )
        }
        "Line" => {
            let (x1, y1) = point(p, "From")?;
            let (x2, y2) = point(p, "To")?;
            format!("<line x1=\"{x1}\" y1=\"{y1}\" x2=\"{x2}\" y2=\"{y2}\"{style}/>")
        }
        "Circle" => {
            let (x, y) = point(p, "Position")?;
            let radius = number(p, "Radius", 0.);
            let sides = match number(p, "NumSides", 12.) as usize {
                0 => 64,
                n => n.max(3),
            };
            let mut points = Vec::with_capacity(sides);
            for i in 0..sides {
                let angle =
                    i as f64 * std::f64::consts::TAU / sides as f64 - std::f64::consts::FRAC_PI_2;
                points.push(format!(
                    "{},{}",
                    x + angle.cos() * radius,
                    y + angle.sin() * radius
                ));
            }
            format!("<polygon points=\"{}\"{style}/>", points.join(" "))
        }
        "Triangle" | "Quad" => {
            let mut points = Vec::new();
            for key in ["PointA", "PointB", "PointC", "PointD"] {
                if p.contains_key(key) {
                    let (x, y) = point(p, key)?;
                    points.push(format!("{x},{y}"));
                }
            }
            format!("<polygon points=\"{}\"{style}/>", points.join(" "))
        }
        "Text" => {
            let (x, y) = point(p, "Position")?;
            let font = match number(p, "Font", 0.) as usize {
                0 => "Arial, sans-serif",
                1 => "system-ui, sans-serif",
                2 => "IBM Plex Sans, sans-serif",
                _ => "monospace",
            };
            let anchor = if bool_property(p, "Center") {
                "middle"
            } else {
                "start"
            };
            let outline = if bool_property(p, "Outline") {
                format!(
                    " stroke=\"{}\" stroke-width=\"1\" stroke-opacity=\"{}\" paint-order=\"stroke\"",
                    color_css(p.get("OutlineColor").unwrap_or(&Json::Null))?,
                    number(p, "OutlineOpacity", 1.)
                )
            } else {
                String::new()
            };
            let size = number(p, "Size", 16.);
            let raw_text = text_property(p, "Text");
            let body = if raw_text.contains('\n') {
                raw_text
                    .split('\n')
                    .enumerate()
                    .map(|(index, raw_line)| {
                        let line = raw_line.strip_suffix('\r').unwrap_or(raw_line);
                        let dy = if index == 0 { 0. } else { size };
                        format!("<tspan x=\"{x}\" dy=\"{dy}\">{}</tspan>", escape_xml(line))
                    })
                    .collect::<String>()
            } else {
                escape_xml(raw_text)
            };
            format!(
                "<text x=\"{x}\" y=\"{y}\" fill=\"{color}\" opacity=\"{}\" font-family=\"{font}\" font-size=\"{size}\" text-anchor=\"{anchor}\" dominant-baseline=\"hanging\"{outline}>{body}</text>",
                number(p, "Transparency", 1.),
            )
        }
        "Image" => svg_image(lua, scene, id, p)?,
        _ => return Err(error("unsupported Drawing object kind")),
    };
    Ok(output)
}

fn check_image_dimensions(width: u32, height: u32) -> Result<(u32, u32)> {
    if width == 0 || height == 0 || width > MAX_IMAGE_DIMENSION || height > MAX_IMAGE_DIMENSION {
        return Err(error("Drawing Image dimensions are invalid or exceed bounds"));
    }
    Ok((width, height))
}

fn parse_jpeg_dimensions(bytes: &[u8]) -> Result<Option<(u32, u32)>> {
    let mut pos = 2;
    while pos < bytes.len() {
        if bytes[pos] != 0xff {
            pos += 1;
            continue;
        }
        while pos < bytes.len() && bytes[pos] == 0xff {
            pos += 1;
        }
        if pos >= bytes.len() {
            break;
        }
        let marker = bytes[pos];
        pos += 1;
        if matches!(marker, 0xd8 | 0x01 | 0xd0..=0xd7) {
            continue;
        }
        if matches!(marker, 0xd9 | 0xda) {
            break;
        }
        if pos + 2 > bytes.len() {
            return Err(error("Drawing Image JPEG segment header is truncated"));
        }
        let seg_len = u16::from_be_bytes([bytes[pos], bytes[pos + 1]]) as usize;
        if seg_len < 2 || pos + seg_len > bytes.len() {
            return Err(error("Drawing Image JPEG segment length is invalid"));
        }
        if matches!(
            marker,
            0xc0..=0xc3 | 0xc5..=0xc7 | 0xc9..=0xcb | 0xcd..=0xcf
        ) {
            if seg_len < 7 {
                return Err(error("Drawing Image JPEG SOF segment is truncated"));
            }
            let height = u16::from_be_bytes([bytes[pos + 3], bytes[pos + 4]]) as u32;
            let width = u16::from_be_bytes([bytes[pos + 5], bytes[pos + 6]]) as u32;
            return check_image_dimensions(width, height).map(Some);
        }
        pos += seg_len;
    }
    Ok(None)
}

fn parse_webp_dimensions(bytes: &[u8]) -> Result<Option<(u32, u32)>> {
    if bytes.len() < 20 {
        return Err(error("Drawing Image WebP header is truncated"));
    }
    match &bytes[12..16] {
        b"VP8 " => {
            if bytes.len() < 30 || &bytes[23..26] != &[0x9d, 0x01, 0x2a] {
                return Err(error("Drawing Image VP8 header is invalid"));
            }
            let width = (u16::from_le_bytes([bytes[26], bytes[27]]) & 0x3fff) as u32;
            let height = (u16::from_le_bytes([bytes[28], bytes[29]]) & 0x3fff) as u32;
            check_image_dimensions(width, height).map(Some)
        }
        b"VP8L" => {
            if bytes.len() < 25 || bytes[20] != 0x2f {
                return Err(error("Drawing Image VP8L header is invalid"));
            }
            let bits = u32::from_le_bytes([bytes[21], bytes[22], bytes[23], bytes[24]]);
            let width = (bits & 0x3fff) + 1;
            let height = ((bits >> 14) & 0x3fff) + 1;
            check_image_dimensions(width, height).map(Some)
        }
        b"VP8X" => {
            if bytes.len() < 30 {
                return Err(error("Drawing Image VP8X header is truncated"));
            }
            let width = u32::from_le_bytes([bytes[24], bytes[25], bytes[26], 0]) + 1;
            let height = u32::from_le_bytes([bytes[27], bytes[28], bytes[29], 0]) + 1;
            check_image_dimensions(width, height).map(Some)
        }
        _ => Ok(None),
    }
}

fn parse_image_header(bytes: &[u8]) -> Result<(&'static str, Option<(u32, u32)>)> {
    if bytes.len() > MAX_IMAGE_BYTES {
        return Err(error("Drawing Image data exceeds limit"));
    }
    if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        if bytes.len() < 24 || &bytes[12..16] != b"IHDR" {
            return Err(error("Drawing Image PNG header is truncated or invalid"));
        }
        let width = u32::from_be_bytes([bytes[16], bytes[17], bytes[18], bytes[19]]);
        let height = u32::from_be_bytes([bytes[20], bytes[21], bytes[22], bytes[23]]);
        let dims = check_image_dimensions(width, height)?;
        Ok(("image/png", Some(dims)))
    } else if bytes.len() >= 4 && bytes.starts_with(&[0xff, 0xd8, 0xff]) {
        let dims = parse_jpeg_dimensions(bytes)?;
        Ok(("image/jpeg", dims))
    } else if bytes.len() >= 12 && &bytes[0..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        let dims = parse_webp_dimensions(bytes)?;
        Ok(("image/webp", dims))
    } else if bytes.len() >= 10 && (&bytes[0..6] == b"GIF87a" || &bytes[0..6] == b"GIF89a") {
        let width = u16::from_le_bytes([bytes[6], bytes[7]]) as u32;
        let height = u16::from_le_bytes([bytes[8], bytes[9]]) as u32;
        let dims = check_image_dimensions(width, height)?;
        Ok(("image/gif", Some(dims)))
    } else {
        Err(error("Drawing Image requires PNG, JPEG, WebP, or GIF data"))
    }
}

fn image_bytes(lua: &Lua, value: &Json) -> Result<Vec<u8>> {
    if let Some(text) = value.as_str() {
        if text.starts_with("rbxasset://workspace/") {
            let bytes = source_helpers::resolve_workspace_asset(lua, text)
                .ok_or_else(|| error("Drawing Image workspace asset is unavailable"))?;
            if bytes.len() > MAX_IMAGE_BYTES {
                return Err(error("Drawing Image data exceeds limit"));
            }
            return Ok(bytes);
        }
        if text.len() > MAX_IMAGE_BYTES {
            return Err(error("Drawing Image data exceeds limit"));
        }
        return Ok(text.as_bytes().to_vec());
    }
    if let Some(hex) = value.get("$bytes_hex").and_then(Json::as_str) {
        if hex.len() % 2 != 0 || hex.len() > MAX_IMAGE_BYTES * 2 {
            return Err(error("Drawing Image byte string is invalid or too large"));
        }
        return hex
            .as_bytes()
            .chunks_exact(2)
            .map(|pair| {
                let digit = |byte: u8| (byte as char).to_digit(16).map(|v| v as u8);
                Ok(
                    (digit(pair[0]).ok_or_else(|| error("invalid byte hex"))? << 4)
                        | digit(pair[1]).ok_or_else(|| error("invalid byte hex"))?,
                )
            })
            .collect();
    }
    Err(error("Drawing Image data is invalid"))
}

fn svg_image(lua: &Lua, _scene: &Scene, id: u64, p: &Map<String, Json>) -> Result<String> {
    let data = p
        .get("Data")
        .ok_or_else(|| error("Drawing Image data is missing"))?;
    let bytes = image_bytes(lua, data)?;
    if bytes.is_empty() {
        return Ok(String::new());
    }
    let (mime, _) = parse_image_header(&bytes)?;
    let (x, y) = point(p, "Position")?;
    let (w, h) = point(p, "Size")?;
    let w = w.max(0.);
    let h = h.max(0.);
    let rounding = number(p, "Rounding", 0.).min(w / 2.).min(h / 2.);
    let clip = if rounding > 0. && w > 0. && h > 0. {
        format!(
            "<defs><clipPath id=\"drawing-clip-{id}\" clipPathUnits=\"userSpaceOnUse\"><rect x=\"{x}\" y=\"{y}\" width=\"{w}\" height=\"{h}\" rx=\"{rounding}\" ry=\"{rounding}\"/></clipPath></defs>"
        )
    } else {
        String::new()
    };
    let clip_attr = if rounding > 0. && w > 0. && h > 0. {
        format!(" clip-path=\"url(#drawing-clip-{id})\"")
    } else {
        String::new()
    };
    Ok(format!(
        "{clip}<image x=\"{x}\" y=\"{y}\" width=\"{w}\" height=\"{h}\" opacity=\"{}\"{clip_attr} href=\"data:{mime};base64,{}\"/>",
        number(p, "Transparency", 1.),
        BASE64.encode(bytes)
    ))
}

fn svg(scene: &Scene, lua: &Lua, width: Option<f64>, height: Option<f64>) -> Result<String> {
    let (width, height) = (width.unwrap_or(800.), height.unwrap_or(600.));
    if !width.is_finite()
        || !height.is_finite()
        || width <= 0.
        || height <= 0.
        || width > MAX_SURFACE
        || height > MAX_SURFACE
    {
        return Err(error("invalid SVG surface size"));
    }
    let mut visible = scene
        .objects
        .iter()
        .filter(|(_, object)| {
            object
                .properties
                .get("Visible")
                .and_then(Json::as_bool)
                .unwrap_or(false)
        })
        .collect::<Vec<_>>();
    visible.sort_by(|(id_a, a), (id_b, b)| {
        let za = a
            .properties
            .get("ZIndex")
            .and_then(Json::as_f64)
            .unwrap_or(1.);
        let zb = b
            .properties
            .get("ZIndex")
            .and_then(Json::as_f64)
            .unwrap_or(1.);
        za.total_cmp(&zb).then_with(|| id_a.cmp(id_b))
    });
    let mut result = format!(
        "<svg xmlns=\"http://www.w3.org/2000/svg\" width=\"{width}\" height=\"{height}\" viewBox=\"0 0 {width} {height}\">"
    );
    for (id, object) in visible {
        result.push_str(&svg_for_object(lua, scene, *id, object)?);
        if result.len() > MAX_SVG {
            return Err(error("SVG scene exceeds 1 MiB"));
        }
    }
    result.push_str("</svg>");
    if result.len() > MAX_SVG {
        return Err(error("SVG scene exceeds 1 MiB"));
    }
    Ok(result)
}

pub fn install(lua: &Lua, ctx: &WorldRef) -> Result<()> {
    let scene = Rc::new(RefCell::new(Scene {
        world: ctx.clone(),
        next_id: 0,
        objects: BTreeMap::new(),
    }));
    lua.set_app_data(scene.clone());
    let globals = lua.globals();
    let drawing = lua.create_table()?;
    let fonts = lua.create_table()?;
    fonts.set("UI", 0)?;
    fonts.set("System", 1)?;
    fonts.set("Plex", 2)?;
    fonts.set("Monospace", 3)?;
    fonts.set_readonly(true);
    drawing.set("Fonts", fonts)?;
    let scene_for_new = scene.clone();
    let new_fn = lua.create_function(move |lua, kind: String| {
        if !matches!(
            kind.as_str(),
            "Square" | "Line" | "Circle" | "Text" | "Image" | "Triangle" | "Quad"
        ) {
            return Err(error("unknown Drawing type"));
        }
        new_object(lua, &scene_for_new, &kind)
    })?;
    super::closures::mark_executor_closure(lua, &new_fn)?;
    drawing.set("new", new_fn)?;

    let scene_for_svg = scene.clone();
    let to_svg_fn = lua.create_function(
        move |lua, (width, height): (Option<f64>, Option<f64>)| {
            svg(&scene_for_svg.borrow(), lua, width, height)
        },
    )?;
    super::closures::mark_executor_closure(lua, &to_svg_fn)?;
    drawing.set("ToSVG", to_svg_fn)?;
    globals.set("Drawing", drawing)?;

    let scene_for_is_render = scene.clone();
    let is_render_obj = lua.create_function(move |_, object: Value| {
        let Value::UserData(object) = object else {
            return Ok(false);
        };
        Ok(object.borrow::<DrawingHandle>().is_ok_and(|handle| {
            Rc::ptr_eq(&handle.scene, &scene_for_is_render)
                && handle.scene.borrow().objects.contains_key(&handle.id)
        }))
    })?;
    super::closures::mark_executor_closure(lua, &is_render_obj)?;
    globals.set("isrenderobj", is_render_obj)?;

    let scene_for_get = scene.clone();
    let get_render_prop = lua.create_function(move |lua, (value, key): (Value, Value)| {
        let handle = expect_handle(&value, &scene_for_get)?;
        let key = expect_property_key(&key)?;
        match get_property(&handle, &key)? {
            Some(value) => values::from_json(lua, &value),
            None => Ok(Value::Nil),
        }
    })?;
    super::closures::mark_executor_closure(lua, &get_render_prop)?;
    globals.set("getrenderproperty", get_render_prop)?;

    let scene_for_set = scene.clone();
    let set_render_prop = lua.create_function(
        move |lua, (value, key, property): (Value, Value, Value)| {
            let handle = expect_handle(&value, &scene_for_set)?;
            let key = expect_property_key(&key)?;
            set_property(lua, &handle, &key, &property)
        },
    )?;
    super::closures::mark_executor_closure(lua, &set_render_prop)?;
    globals.set("setrenderproperty", set_render_prop)?;

    let clear_draw_cache = lua.create_function(move |_, ()| {
        let mut scene = scene.borrow_mut();
        scene.objects.clear();
        sync_world(&scene);
        Ok(())
    })?;
    super::closures::mark_executor_closure(lua, &clear_draw_cache)?;
    globals.set("cleardrawcache", clear_draw_cache)?;
    Ok(())
}

#[cfg(test)]
#[path = "drawing_tests.rs"]
mod tests;

#[cfg(test)]
mod sunc_parity_tests {
    use super::*;
    use serde_json::json;

    fn full_host_setup() -> Result<(Lua, WorldRef)> {
        let snapshot = json!({
            "version": 1,
            "sequence": 1,
            "root": "game",
            "services": { "Workspace": "workspace" },
            "nodes": [
                { "id": "game", "class_name": "DataModel", "name": "Game", "parent": null, "properties": {} },
                { "id": "workspace", "class_name": "Workspace", "name": "Workspace", "parent": "game", "properties": {} },
                { "id": "part1", "class_name": "Part", "name": "Part", "parent": "workspace", "properties": {} }
            ]
        });
        let world = Rc::new(RefCell::new(
            super::super::world::World::from_snapshot(&snapshot, None).map_err(error)?,
        ));
        let lua = Lua::new();
        super::super::install_bindings(&lua, &world)?;
        Ok((lua, world))
    }

    fn png_header(width: u32, height: u32) -> Vec<u8> {
        let mut bytes = Vec::with_capacity(33);
        bytes.extend_from_slice(b"\x89PNG\r\n\x1a\n");
        bytes.extend_from_slice(&13_u32.to_be_bytes());
        bytes.extend_from_slice(b"IHDR");
        bytes.extend_from_slice(&width.to_be_bytes());
        bytes.extend_from_slice(&height.to_be_bytes());
        bytes.extend_from_slice(&[8, 6, 0, 0, 0, 0, 0, 0, 0]);
        bytes
    }

    fn jpeg_sof0(width: u16, height: u16) -> Vec<u8> {
        let mut bytes = Vec::new();
        bytes.extend_from_slice(&[0xff, 0xd8]); // SOI
        bytes.extend_from_slice(&[0xff, 0xe0, 0x00, 0x04, 0x00, 0x00]); // APP0
        bytes.extend_from_slice(&[0xff, 0xc0, 0x00, 0x0b, 0x08]); // SOF0 length=11, precision=8
        bytes.extend_from_slice(&height.to_be_bytes());
        bytes.extend_from_slice(&width.to_be_bytes());
        bytes.extend_from_slice(&[0x01, 0x01, 0x11, 0x00]);
        bytes.extend_from_slice(&[0xff, 0xd9]); // EOI
        bytes
    }

    fn webp_vp8x(width: u32, height: u32) -> Vec<u8> {
        let w = width - 1;
        let h = height - 1;
        let mut bytes = Vec::with_capacity(30);
        bytes.extend_from_slice(b"RIFF");
        bytes.extend_from_slice(&22_u32.to_le_bytes());
        bytes.extend_from_slice(b"WEBP");
        bytes.extend_from_slice(b"VP8X");
        bytes.extend_from_slice(&10_u32.to_le_bytes());
        bytes.extend_from_slice(&[0, 0, 0, 0]);
        bytes.extend_from_slice(&[w as u8, (w >> 8) as u8, (w >> 16) as u8]);
        bytes.extend_from_slice(&[h as u8, (h >> 8) as u8, (h >> 16) as u8]);
        bytes
    }

    #[test]
    fn executor_closures_are_marked_and_isolated_from_getrenv() -> Result<()> {
        let (lua, _) = full_host_setup()?;
        lua.load(
            r#"
            assert(isexecutorclosure(Drawing.new) == true)
            assert(isexecutorclosure(Drawing.ToSVG) == true)
            assert(isexecutorclosure(isrenderobj) == true)
            assert(isexecutorclosure(getrenderproperty) == true)
            assert(isexecutorclosure(setrenderproperty) == true)
            assert(isexecutorclosure(cleardrawcache) == true)

            local line = Drawing.new("Line")
            assert(isexecutorclosure(line.Remove) == true)
            assert(isexecutorclosure(line.Destroy) == true)
            line:Destroy()

            local renv = getrenv()
            assert(renv.Drawing == nil)
            assert(renv.cleardrawcache == nil)
            assert(renv.isrenderobj == nil)
            assert(renv.getrenderproperty == nil)
            assert(renv.setrenderproperty == nil)

            local genv = getgenv()
            assert(genv.Drawing == Drawing)
            assert(genv.cleardrawcache == cleardrawcache)
            assert(genv.isrenderobj == isrenderobj)
            assert(genv.getrenderproperty == getrenderproperty)
            assert(genv.setrenderproperty == setrenderproperty)
            "#,
        )
        .exec()?;
        Ok(())
    }

    #[test]
    fn isrenderobj_distinguishes_genuine_live_render_objects_from_fakes_and_other_scenes() -> Result<()> {
        let (lua, world) = full_host_setup()?;
        let foreign_scene = Rc::new(RefCell::new(Scene {
            world: world.clone(),
            next_id: 1,
            objects: BTreeMap::from([(
                1,
                Object {
                    kind: "Circle".into(),
                    properties: defaults("Circle").unwrap(),
                    explicit_size: false,
                },
            )]),
        }));
        let foreign_obj = lua.create_userdata(DrawingHandle {
            scene: foreign_scene,
            id: 1,
        })?;
        lua.globals().set("foreign_obj", foreign_obj)?;

        lua.load(
            r#"
            assert(isrenderobj() == false)
            assert(isrenderobj(nil) == false)
            assert(isrenderobj(true) == false)
            assert(isrenderobj(false) == false)
            assert(isrenderobj(0) == false)
            assert(isrenderobj("Square") == false)
            assert(isrenderobj(Drawing) == false)
            assert(isrenderobj(Drawing.Fonts) == false)
            assert(isrenderobj(Drawing.new) == false)
            assert(isrenderobj({ __type = "DrawingObject", __OBJECT_EXISTS = true }) == false)
            assert(isrenderobj(Vector2.new(1, 2)) == false)
            assert(isrenderobj(Color3.new(1, 0, 0)) == false)
            assert(isrenderobj(workspace) == false)
            assert(isrenderobj(workspace.Part) == false)
            assert(isrenderobj(Instance.new("Frame")) == false)
            assert(isrenderobj(foreign_obj) == false)
            assert(not pcall(getrenderproperty, foreign_obj, "Visible"))
            assert(not pcall(setrenderproperty, foreign_obj, "Visible", true))

            local proxy = newproxy(true)
            getmetatable(proxy).__type = "DrawingObject"
            assert(isrenderobj(proxy) == false)

            local quad = Drawing.new("Quad")
            assert(isrenderobj(quad) == true)
            quad.Visible = true
            quad.PointA = Vector2.new(1, 2)
            quad.PointD = Vector2.new(9, 10)
            assert(isrenderobj(quad) == true)
            quad:Destroy()
            assert(isrenderobj(quad) == false)
            assert(quad.__OBJECT_EXISTS == false)
            "#,
        )
        .exec()?;
        Ok(())
    }

    #[test]
    fn get_and_set_renderproperty_match_index_validation_and_reject_invalid_targets() -> Result<()> {
        let (lua, _) = full_host_setup()?;
        lua.load(
            r#"
            local tri = Drawing.new("Triangle")
            assert(getrenderproperty(tri, "Visible") == false)
            assert(getrenderproperty(tri, "__OBJECT_EXISTS") == true)

            setrenderproperty(tri, "Visible", true)
            setrenderproperty(tri, "Filled", true)
            setrenderproperty(tri, "Thickness", 2.5)
            setrenderproperty(tri, "ZIndex", -3)
            setrenderproperty(tri, "Transparency", 0.75)
            setrenderproperty(tri, "Color", Color3.fromRGB(255, 128, 0))
            setrenderproperty(tri, "PointA", Vector2.new(10, 20))
            setrenderproperty(tri, "PointB", Vector2.new(30, 40))
            setrenderproperty(tri, "PointC", Vector2.new(50, 10))

            assert(tri.Visible == true)
            assert(tri.Filled == true)
            assert(tri.Thickness == 2.5)
            assert(tri.ZIndex == -3)
            assert(tri.Transparency == 0.75)
            assert(getrenderproperty(tri, "PointA") == Vector2.new(10, 20))
            assert(getrenderproperty(tri, "PointB") == Vector2.new(30, 40))
            assert(getrenderproperty(tri, "PointC") == Vector2.new(50, 10))

            -- Non-Drawing targets raise clean errors
            for _, invalid in { nil, true, 42, "Line", {}, Vector2.new(), workspace, newproxy(true) } do
                assert(not pcall(getrenderproperty, invalid, "Visible"))
                assert(not pcall(setrenderproperty, invalid, "Visible", true))
            end

            -- Non-string property keys raise clean errors (no numeric coercion)
            assert(not pcall(getrenderproperty, tri, 1))
            assert(not pcall(setrenderproperty, tri, 1, true))
            assert(not pcall(function() return tri[1] end))
            assert(not pcall(function() tri[1] = true end))

            -- Unknown and read-only properties raise clean errors
            assert(not pcall(getrenderproperty, tri, "NonExistent"))
            assert(not pcall(setrenderproperty, tri, "NonExistent", 1))
            assert(not pcall(getrenderproperty, tri, "Remove"))
            assert(not pcall(setrenderproperty, tri, "__OBJECT_EXISTS", false))
            assert(not pcall(function() tri.__OBJECT_EXISTS = false end))
            assert(not pcall(setrenderproperty, tri, "Destroy", function() end))

            local txt = Drawing.new("Text")
            assert(not pcall(setrenderproperty, txt, "TextBounds", Vector2.new(1, 1)))
            assert(not pcall(function() txt.TextBounds = Vector2.new(1, 1) end))
            assert(not pcall(setrenderproperty, txt, "Font", 1.5))
            assert(not pcall(setrenderproperty, txt, "Font", 4))
            "#,
        )
        .exec()?;
        Ok(())
    }

    #[test]
    fn text_bounds_and_fonts_reflect_multiline_metrics_and_font_selection() -> Result<()> {
        let (lua, _) = full_host_setup()?;
        lua.load(
            r#"
            assert(Drawing.Fonts.UI == 0)
            assert(Drawing.Fonts.System == 1)
            assert(Drawing.Fonts.Plex == 2)
            assert(Drawing.Fonts.Monospace == 3)
            assert(not pcall(function() Drawing.Fonts.Custom = 9 end))

            local label = Drawing.new("Text")
            assert(label.TextBounds == Vector2.new(0, 0))
            assert(getrenderproperty(label, "TextBounds") == Vector2.new(0, 0))

            label.Size = 20
            label.Font = Drawing.Fonts.UI
            label.Text = "iiii"
            local narrow_bounds = label.TextBounds
            label.Text = "WWWW"
            local wide_bounds = label.TextBounds
            assert(narrow_bounds.X > 0 and wide_bounds.X > narrow_bounds.X)
            assert(narrow_bounds.Y == 20 and wide_bounds.Y == 20)

            -- Monospace uses uniform glyph advance for narrow and wide ASCII
            label.Font = Drawing.Fonts.Monospace
            label.Text = "iiii"
            local mono_i = label.TextBounds
            label.Text = "WWWW"
            local mono_w = label.TextBounds
            assert(math.abs(mono_i.X - mono_w.X) < 1e-6)
            assert(math.abs(mono_i.X - (4 * 20 * 0.6)) < 1e-6)

            -- Multi-line text scales height by line count and width by widest line
            label.Text = "hi\r\nlonger line\nx"
            local multi = getrenderproperty(label, "TextBounds")
            assert(math.abs(multi.Y - 60) < 1e-6)
            assert(math.abs(multi.X - (11 * 20 * 0.6)) < 1e-6)

            label.Visible = true
            local svg = Drawing.ToSVG(300, 200)
            assert(svg:find("<tspan", 1, true) ~= nil)

            -- Size = 0 yields zero bounds
            label.Size = 0
            assert(label.TextBounds == Vector2.new(0, 0))
            "#,
        )
        .exec()?;
        Ok(())
    }

    #[test]
    fn image_data_validates_headers_updates_auto_size_and_preserves_explicit_size() -> Result<()> {
        let (lua, _) = full_host_setup()?;
        let globals = lua.globals();
        globals.set("png_bytes", lua.create_string(png_header(140, 90))?)?;
        globals.set("jpg_bytes", lua.create_string(jpeg_sof0(320, 180))?)?;
        globals.set("webp_bytes", lua.create_string(webp_vp8x(256, 128))?)?;
        globals.set(
            "oversized_bytes",
            lua.create_string(vec![0_u8; MAX_IMAGE_BYTES + 1])?,
        )?;

        lua.load(
            r#"
            local img = Drawing.new("Image")
            assert(img.Size == Vector2.new(64, 64))

            -- Invalid or oversized bytes are rejected immediately on assignment
            assert(not pcall(function() img.Data = "not an image" end))
            assert(not pcall(setrenderproperty, img, "Data", "\137PNG\r\n\26\ntruncated"))
            assert(not pcall(setrenderproperty, img, "Data", oversized_bytes))

            -- Implicit Size tracks PNG, JPEG, and WebP header dimensions
            img.Data = png_bytes
            assert(img.Size == Vector2.new(140, 90))
            setrenderproperty(img, "Data", jpg_bytes)
            assert(getrenderproperty(img, "Size") == Vector2.new(320, 180))
            img.Data = webp_bytes
            assert(img.Size == Vector2.new(256, 128))

            img.Visible = true
            img.Rounding = 8
            local svg = Drawing.ToSVG(400, 300)
            assert(svg:find("data:image/webp;base64,", 1, true) ~= nil)
            assert(svg:find("width=\"256\" height=\"128\"", 1, true) ~= nil)

            -- Explicit Size set before Data is preserved
            local sized = Drawing.new("Image")
            sized.Size = Vector2.new(48, 36)
            sized.Data = png_bytes
            assert(sized.Size == Vector2.new(48, 36))

            -- Explicit Size set after Data also overrides
            img.Size = Vector2.new(72, 40)
            img.Data = png_bytes
            assert(img.Size == Vector2.new(72, 40))

            -- Clearing Data to empty string is allowed and keeps current Size
            img.Data = ""
            assert(img.Size == Vector2.new(72, 40))
            "#,
        )
        .exec()?;
        Ok(())
    }

    #[test]
    fn all_seven_shapes_publish_destroy_and_cleardrawcache_cleanly() -> Result<()> {
        let (lua, world) = full_host_setup()?;
        lua.globals()
            .set("png_bytes", lua.create_string(png_header(32, 32))?)?;

        lua.load(
            r#"
            local objs = {}
            local line = Drawing.new("Line")
            line.Visible = true
            line.From = Vector2.new(1, 2)
            line.To = Vector2.new(20, 30)
            table.insert(objs, line)

            local text = Drawing.new("Text")
            text.Visible = true
            text.Text = "HUD"
            table.insert(objs, text)

            local image = Drawing.new("Image")
            image.Visible = true
            image.Data = png_bytes
            table.insert(objs, image)

            local circle = Drawing.new("Circle")
            circle.Visible = true
            circle.Position = Vector2.new(50, 60)
            circle.Radius = 12
            circle.Filled = true
            table.insert(objs, circle)

            local square = Drawing.new("Square")
            square.Visible = true
            square.Size = Vector2.new(40, 20)
            table.insert(objs, square)

            local quad = Drawing.new("Quad")
            quad.Visible = true
            quad.PointA = Vector2.new(0, 0)
            quad.PointB = Vector2.new(10, 0)
            quad.PointC = Vector2.new(10, 10)
            quad.PointD = Vector2.new(0, 10)
            table.insert(objs, quad)

            local triangle = Drawing.new("Triangle")
            triangle.Visible = true
            triangle.PointA = Vector2.new(0, 0)
            triangle.PointB = Vector2.new(10, 5)
            triangle.PointC = Vector2.new(0, 10)
            table.insert(objs, triangle)

            _G.saved_objs = objs
            "#,
        )
        .exec()?;

        // Drain effects as session command loop does, then publish + render
        clear_published(&world);
        assert_eq!(scene(&world), json!([]));
        publish(&lua)?;
        let frame = super::super::gui::render(&world)?;
        assert_eq!(frame["drawings"].as_array().unwrap().len(), 7);
        assert_eq!(frame["gui"].as_array().unwrap().len(), 1);

        // Destroy one object via :Destroy() and verify parity with :Remove()
        lua.load(
            r#"
            local tri = _G.saved_objs[7]
            assert(tri.__OBJECT_EXISTS == true)
            assert(isrenderobj(tri) == true)
            tri:Destroy()
            tri:Destroy() -- idempotent
            assert(tri.__OBJECT_EXISTS == false)
            assert(getrenderproperty(tri, "__OBJECT_EXISTS") == false)
            assert(isrenderobj(tri) == false)
            assert(not pcall(setrenderproperty, tri, "Visible", false))
            "#,
        )
        .exec()?;

        publish(&lua)?;
        let frame_after_destroy = super::super::gui::render(&world)?;
        assert_eq!(frame_after_destroy["drawings"].as_array().unwrap().len(), 6);

        // cleardrawcache destroys all remaining objects and publishes an empty scene
        lua.load(
            r#"
            cleardrawcache()
            for _, obj in _G.saved_objs do
                assert(obj.__OBJECT_EXISTS == false)
                assert(getrenderproperty(obj, "__OBJECT_EXISTS") == false)
                assert(isrenderobj(obj) == false)
            end
            -- New object created after cleardrawcache must never revive cleared handles
            local fresh = Drawing.new("Square")
            fresh.Visible = true
            assert(fresh.__OBJECT_EXISTS == true)
            assert(isrenderobj(fresh) == true)
            for _, old in _G.saved_objs do
                assert(old.__OBJECT_EXISTS == false)
                assert(isrenderobj(old) == false)
            end
            fresh:Remove()
            "#,
        )
        .exec()?;

        clear_published(&world);
        publish(&lua)?;
        let cleared_frame = super::super::gui::render(&world)?;
        assert!(cleared_frame["drawings"].as_array().unwrap().is_empty());
        assert!(cleared_frame["gui"].as_array().unwrap().is_empty());
        Ok(())
    }
}
