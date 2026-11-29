// One-off: turn rbx_reflection_database's default property values into
// Rove's tagged JSON, for classes a script can create with Instance.new.
use rbx_reflection::{ClassTag, DataType, PropertyKind, PropertySerialization};
use rbx_types::Variant;
use serde_json::{json, Value};
use std::collections::BTreeMap;

/// Colour channels are nearly always whole steps of 1/255 (Color3.fromRGB);
/// emit them exactly so the default equals what a script would build.
fn channel(x: f32) -> f64 {
    let steps = x as f64 * 255.0;
    if (steps - steps.round()).abs() < 1e-3 { steps.round() / 255.0 } else { x as f64 }
}
fn color(c: &rbx_types::Color3) -> Value { json!({"$color3": [channel(c.r), channel(c.g), channel(c.b)]}) }
/// Numbers JSON can't hold (Roblox uses math.huge for "no limit") use Rove's
/// {"$number": "inf"} tag.
fn round(x: f32) -> Value {
    if x.is_finite() { json!(((x as f64) * 1e6).round() / 1e6) }
    else if x.is_nan() { json!({"$number": "nan"}) }
    else if x > 0.0 { json!({"$number": "inf"}) } else { json!({"$number": "-inf"}) }
}

fn convert(v: &Variant, enum_name: Option<&str>) -> Option<Value> {
    Some(match v {
        Variant::Bool(b) => json!(b),
        Variant::Float32(f) => json!(round(*f)),
        Variant::Float64(f) => if f.is_finite() { json!(f) } else { round(*f as f32) },
        Variant::Int32(i) => json!(i),
        Variant::Int64(i) => json!(i),
        Variant::String(s) => json!(s),
        Variant::Color3(c) => color(c),
        Variant::Color3uint8(c) => json!({"$color3": [c.r as f64 / 255.0, c.g as f64 / 255.0, c.b as f64 / 255.0]}),
        Variant::Vector2(v) => json!({"$vector2": [round(v.x), round(v.y)]}),
        Variant::Vector3(v) => json!({"$vector3": [round(v.x), round(v.y), round(v.z)]}),
        Variant::UDim(u) => json!({"$udim": [round(u.scale), u.offset]}),
        Variant::UDim2(u) => json!({"$udim2": [{"$udim": [round(u.x.scale), u.x.offset]}, {"$udim": [round(u.y.scale), u.y.offset]}]}),
        Variant::NumberRange(r) => json!({"$number_range": [round(r.min), round(r.max)]}),
        Variant::NumberSequence(s) => json!({"$number_sequence": s.keypoints.iter().map(|k| json!({"$number_keypoint": [round(k.time), round(k.value), round(k.envelope)]})).collect::<Vec<_>>()}),
        Variant::ColorSequence(s) => json!({"$color_sequence": s.keypoints.iter().map(|k| json!({"$color_keypoint": [round(k.time), color(&k.color)]})).collect::<Vec<_>>()}),
        Variant::Rect(r) => json!({"$rect": [[round(r.min.x), round(r.min.y)], [round(r.max.x), round(r.max.y)]]}),
        Variant::BrickColor(b) => json!({"$brickcolor": *b as u16}),
        Variant::Enum(e) => json!({"$enum": {"type": enum_name?, "value": e.to_u32()}}),
        Variant::Faces(f) => json!({"$faces": f.bits()}),
        Variant::Axes(a) => json!({"$axes": a.bits()}),
        Variant::Font(f) => json!({"$font": {"family": f.family, "weight": f.weight.as_u16(), "style": f.style.as_u8(), "cached_face_id": f.cached_face_id.clone().unwrap_or_default()}}),
        _ => return None,
    })
}

fn main() {
    let db = rbx_reflection_database::get_bundled();
    eprintln!("database version {:?}", db.version);
    let mut out: BTreeMap<(String, String), String> = BTreeMap::new();
    for (class_name, class) in &db.classes {
        // Creatable classes, plus services: Rove creates some services on the
        // client, and those start from Roblox's defaults too.
        if class.tags.contains(&ClassTag::NotCreatable) && !class.tags.contains(&ClassTag::Service) {
            continue;
        }
        // canonical name and data type for every property in the chain
        let mut canon: BTreeMap<String, (String, Option<String>)> = BTreeMap::new();
        let mut cur = Some(*class_name);
        while let Some(c) = cur {
            let Some(desc) = db.classes.get(c) else { break };
            for (pname, p) in &desc.properties {
                let enum_name = match &p.data_type { DataType::Enum(n) => Some(n.to_string()), _ => None };
                if let PropertyKind::Canonical { serialization } = &p.kind {
                    canon.entry(pname.to_string()).or_insert((pname.to_string(), enum_name.clone()));
                    if let PropertySerialization::SerializesAs(alias) = serialization {
                        canon.entry(alias.to_string()).or_insert((pname.to_string(), enum_name));
                    }
                }
            }
            cur = desc.superclass;
        }
        for (key, value) in &class.default_properties {
            let Some((name, enum_name)) = canon.get(*key) else { continue };
            if matches!(name.as_str(), "Name" | "Parent" | "Archivable" | "ClassName" | "SourceAssetId" | "Tags" | "Attributes" | "UniqueId" | "HistoryId" | "Capabilities" | "DefinesCapabilities") {
                continue;
            }
            if let Some(v) = convert(value, enum_name.as_deref()) {
                out.insert((class_name.to_string(), name.clone()), v.to_string());
            }
        }
        // BrickColor is derived from Color; parts default to Medium stone grey.
        if out.get(&(class_name.to_string(), "Color".to_string())).is_some_and(|c| c.contains("0.6392156862745098,0.6352941176470588,0.6470588235294118")) {
            out.entry((class_name.to_string(), "BrickColor".to_string())).or_insert_with(|| json!({"$brickcolor": 194}).to_string());
        }
        // CornerRadius is now derived from the four per-corner radii, which
        // all default to the same value.
        if let Some(v) = out.get(&(class_name.to_string(), "TopLeftRadius".to_string())).cloned() {
            out.entry((class_name.to_string(), "CornerRadius".to_string())).or_insert(v);
        }
    }
    let esc = |s: &str| s.replace('\\', "\\\\").replace('"', "\\\"");
    println!("// Generated from rbx_reflection_database {:?} by a one-off tool; see docs/property-defaults.md.", db.version);
    println!("// (class, property, default as Rove tagged JSON), sorted for binary search.");
    println!("static INSTANCE_NEW_DEFAULTS: &[(&str, &str, &str)] = &[");
    for ((c, k), v) in &out {
        println!("    (\"{}\", \"{}\", \"{}\"),", esc(c), esc(k), esc(v));
    }
    println!("];");
    eprintln!("{} entries across {} classes", out.len(), out.keys().map(|(c, _)| c).collect::<std::collections::BTreeSet<_>>().len());
}
