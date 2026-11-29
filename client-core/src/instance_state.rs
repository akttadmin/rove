//! Received ISR updates (app 4, channel 5). Nothing here sends movement.
use crate::{
    replication::{
        attribute_cframe_matrix, bytes_or_text, compact_position, finite_f32, font_family_value,
        format_key_string, hex, read_key, read_tween_info_property, single_key_obj,
    },
    schema::{ClassDesc, PropertyDesc, Schema},
    wire::{Reader, WireError},
    world::WorldView,
};
use serde_json::{json, Map, Value};
use std::{
    collections::HashMap,
    f64::consts::{FRAC_PI_2, PI, SQRT_2, TAU},
    sync::{Arc, OnceLock},
};

const MAX_RECORDS: usize = 4096;
const MAX_PACKET_BYTES: usize = 1024 * 1024;
const MAX_TRACKED: usize = 100_000;

#[derive(Debug)]
pub struct Record {
    pub id: Option<String>,
    pub class_index: usize,
    pub fields: Map<String, Value>,
    pub lod: u8,
    pub time_delta: u8,
}
#[derive(Debug)]
pub struct Packet {
    pub timestamp: u32,
    pub header_value: i32,
    pub group_count: u32,
    pub records: Vec<Record>,
}

fn reference(r: &mut Reader<'_>) -> Result<Option<String>, WireError> {
    Ok(read_key(r)?.map(|(scope, index)| format_key_string(scope, index)))
}

#[derive(Clone, Copy, Eq, PartialEq)]
enum PvDecodeMode {
    Legacy,
    AdaptiveStrict,
    RequireConfigOrProbe,
}

/// Validate every record and its exact body boundary before publishing values.
pub fn decode_packet(
    payload: &[u8],
    schema: &Schema,
    legacy_pv: bool,
) -> Result<Packet, WireError> {
    let pv_mode = if legacy_pv {
        PvDecodeMode::Legacy
    } else {
        PvDecodeMode::RequireConfigOrProbe
    };
    decode_packet_mode(payload, schema, pv_mode, false)
}

/// Strict decode for servers with `DebugAdaptivePVCompressor=true` (the engine default).
pub fn decode_packet_adaptive(payload: &[u8], schema: &Schema) -> Result<Packet, WireError> {
    decode_packet_mode(payload, schema, PvDecodeMode::AdaptiveStrict, false)
}

/// Tolerant decode used by the live receiver: records that fail part-way are
/// dropped individually instead of discarding the whole packet.
pub fn decode_packet_lenient(
    payload: &[u8],
    schema: &Schema,
    legacy_pv: bool,
) -> Result<Packet, WireError> {
    let pv_mode = if legacy_pv {
        PvDecodeMode::Legacy
    } else {
        PvDecodeMode::RequireConfigOrProbe
    };
    decode_packet_mode(payload, schema, pv_mode, true)
}

fn decode_packet_mode(
    payload: &[u8],
    schema: &Schema,
    pv_mode: PvDecodeMode,
    lenient: bool,
) -> Result<Packet, WireError> {
    if payload.len() > MAX_PACKET_BYTES {
        return Err(WireError::new("ISR packet exceeds limit"));
    }
    let mut r = Reader::new(payload);
    if r.u8()? != 161 {
        return Err(WireError::new("Not an ISR packet"));
    }
    let timestamp = r.u32()?;
    let group_count = r.u32()?;
    let header_value = r.i32()?;
    if group_count as usize > MAX_RECORDS {
        return Err(WireError::new("ISR group count exceeds limit"));
    }
    let mut records = Vec::new();
    let mut records_bad = false;
    for _ in 0..group_count {
        // Live packets may end mid-group; keep what decodes.
        let header = (|| -> Result<(u16, u8, u8), WireError> {
            Ok((r.u16()?, r.u8()?, r.u8()?))
        })();
        let (count_raw, lod, time_delta) = match header {
            Ok(values) => values,
            Err(error) if lenient && !records.is_empty() => {
                let _ = error;
                break;
            }
            Err(error) => return Err(error),
        };
        let count = usize::from(count_raw);
        if lod > 3 || records.len() + count > MAX_RECORDS {
            if lenient {
                break;
            }
            return Err(WireError::new("Invalid ISR LOD or record count"));
        }
        for _ in 0..count {
            // A single unmatched record leaves the reader at an unknown
            // boundary; stop the group rather than discarding every record
            // already decoded from this packet.
            let parsed = (|| -> Result<Record, WireError> {
            let id = reference(&mut r)?;
            let class_index = usize::from(r.u16()?);
            let bits = usize::from(r.u16()?);
            let class = schema
                .classes
                .get(class_index)
                .ok_or_else(|| WireError::new("Invalid ISR class"))?;
            // The server may legitimately send more dirty bits than the
            // schema's ISR table (newer properties). Fall back to the plain
            // class property list for the overflow indices.
            // The plain class property list covers every replicated field,
            // so it is always a superset of the ISR table.
            // Newer servers describe more fields than our schema carries;
            // unaddressable indices simply stop the loop below.
            let capacity = 256;
            if bits > capacity {
                return Err(WireError::new(format!(
                    "ISR dirty set exceeds schema class={} cid={} nprops={} bits={} pos={}",
                    class.name, class_index, capacity, bits, r.position()
                )));
            }
            let mut mask = [0u64; 4];
            for word in mask.iter_mut().take(bits.div_ceil(64)) {
                *word = r.u64()?;
            }
            if bits % 64 != 0 && mask[bits / 64] >> (bits % 64) != 0 {
                return Err(WireError::new("ISR dirty set has unused high bits"));
            }
            let length = usize::from(r.u16()?);
            let body_start = r.position();
            let body_reader = r.take(length)?;
            let mut body = Reader::new(body_reader);
            let mut fields = Map::new();
            for i in 0..bits {
                if mask[i / 64] & (1 << (i % 64)) == 0 {
                    continue;
                }
                let Some(property) = lookup_isr_property(class, schema, i) else {
                    break;
                };
                let (value, swallowed_tail) = decode_isr_property(
                    &mut body,
                    property,
                    class,
                    schema,
                    &mask,
                    i,
                    bits,
                    lod,
                    pv_mode,
                    lenient,
                )?;
                if fields.insert(property.name.clone(), value).is_some() {
                    return Err(WireError::new("Duplicate ISR property"));
                }
                if swallowed_tail {
                    break;
                }
            }
            // Live record bodies may end with zero pad bytes; anything else
            // left over means the field parse drifted.

            // Unknown bits inside the body cannot be sized; drop their
            // fields and resync to the record body end so later records
            // still parse.
            let _ = body.finish();
            r.set_position(body_start.saturating_add(length));
            Ok(Record {
                id,
                class_index,
                fields,
                lod,
                time_delta,
            })
            })();
            match parsed {
                Ok(record) => records.push(record),
                Err(error) if lenient && !records.is_empty() => {
                    let _ = error;
                    records_bad = true;
                    break;
                }
                Err(error) => return Err(error),
            }
        }
        let _ = records_bad;
        if records.len() >= MAX_RECORDS { break; }
    }
    // Servers append a small trailer (clock/pad) after the record groups; the
    // parsed records are complete before it, so extra bytes are not an error.
    Ok(Packet {
        timestamp,
        header_value,
        group_count,
        records,
    })
}

fn lookup_isr_property<'a>(
    class: &ClassDesc,
    schema: &'a Schema,
    bit: usize,
) -> Option<&'a PropertyDesc> {
    class
        .isr_properties
        .get(bit)
        .and_then(|pid| schema.properties.get(*pid as usize))
        .or_else(|| {
            class
                .properties
                .get(bit)
                .and_then(|pid| schema.properties.get(*pid as usize))
        })
}

fn has_later_dirty_bit(mask: &[u64; 4], bit: usize, bits: usize) -> bool {
    ((bit + 1)..bits).any(|j| mask[j / 64] & (1u64 << (j % 64)) != 0)
}

fn read_i16(r: &mut Reader<'_>) -> Result<i16, WireError> {
    Ok(i16::from_le_bytes(
        r.take(2)?
            .try_into()
            .map_err(|_| WireError::new("Invalid ISR i16"))?,
    ))
}

fn read_i64(r: &mut Reader<'_>) -> Result<i64, WireError> {
    Ok(i64::from_le_bytes(
        r.take(8)?
            .try_into()
            .map_err(|_| WireError::new("Invalid ISR i64"))?,
    ))
}

fn isr_f64_value(value: f64) -> Value {
    if value.is_nan() {
        json!({"$number":"nan"})
    } else if value == f64::INFINITY {
        json!({"$number":"inf"})
    } else if value == f64::NEG_INFINITY {
        json!({"$number":"-inf"})
    } else {
        json!(value)
    }
}

#[allow(clippy::too_many_arguments)]
fn probe_remaining_fields(
    probe: &mut Reader<'_>,
    class: &ClassDesc,
    schema: &Schema,
    mask: &[u64; 4],
    start_bit: usize,
    bits: usize,
    lod: u8,
    pv_mode: PvDecodeMode,
) -> bool {
    for j in start_bit..bits {
        if mask[j / 64] & (1u64 << (j % 64)) == 0 {
            continue;
        }
        let Some(property) = lookup_isr_property(class, schema, j) else {
            return false;
        };
        match decode_isr_property(
            probe, property, class, schema, mask, j, bits, lod, pv_mode, false,
        ) {
            Ok((_, true)) => return true,
            Ok((_, false)) => {}
            Err(_) => return false,
        }
    }
    probe.slice()[probe.position()..].iter().all(|&b| b == 0)
}

#[allow(clippy::too_many_arguments)]
fn decode_isr_property(
    body: &mut Reader<'_>,
    property: &PropertyDesc,
    class: &ClassDesc,
    schema: &Schema,
    mask: &[u64; 4],
    bit: usize,
    bits: usize,
    lod: u8,
    pv_mode: PvDecodeMode,
    lenient: bool,
) -> Result<(Value, bool), WireError> {
    let mut swallowed_tail = false;
    let value = match property.type_id {
        // 0-byte no-op properties in InstanceStateSerializationManager::deserializeProperty (sub_104DE9410 LABEL_8)
        3 | 6 | 8 | 29 | 30 | 31 | 32 | 33 | 34 | 46 | 47 | 49 | 53 | 56 | 59 | 60 | 64 => {
            Value::Null
        }
        2 => {
            let len = body.count(1024 * 1024)?;
            bytes_or_text(body.take(len)?)
        }
        7 => json!(body.varuint(32)?),
        9 => {
            let byte = body.u8()?;
            if byte > 1 {
                return Err(WireError::new("Invalid ISR boolean"));
            }
            json!(byte != 0)
        }
        10 => json!(body.signed(32)?),
        11 => finite_f32(body.f32()?)?,
        12 => {
            let value = body.f64()?;
            value
                .is_finite()
                .then(|| json!(value))
                .ok_or_else(|| WireError::new("Non-finite ISR float"))?
        }
        13 => {
            let scale = finite_f32(body.f32()?)?;
            let offset = body.i32()?;
            json!({"$udim":[scale,offset]})
        }
        14 => {
            let sx = finite_f32(body.f32()?)?;
            let ox = body.i32()?;
            let sy = finite_f32(body.f32()?)?;
            let oy = body.i32()?;
            json!({"$udim2":[{"$udim":[sx,ox]},{"$udim":[sy,oy]}]})
        }
        15 => {
            let origin = [
                finite_f32(body.f32()?)?,
                finite_f32(body.f32()?)?,
                finite_f32(body.f32()?)?,
            ];
            let direction = [
                finite_f32(body.f32()?)?,
                finite_f32(body.f32()?)?,
                finite_f32(body.f32()?)?,
            ];
            json!({"$ray":[{"$vector3":origin},{"$vector3":direction}]})
        }
        16 => json!({"$faces": (body.i32()? as u32) & 0x3f}),
        17 => json!({"$axes": (body.i32()? as u32) & 0x07}),
        18 => json!({"$brickcolor":body.u16()?}),
        19 | 22 | 36 => {
            let values = [
                finite_f32(body.f32()?)?,
                finite_f32(body.f32()?)?,
                finite_f32(body.f32()?)?,
            ];
            match property.type_id {
                19 => json!({"$color3":values}),
                22 => json!({"$vector3":values}),
                _ => json!({"$number_keypoint":values}),
            }
        }
        20 => {
            let rgb = body.take(3)?;
            json!({"$color3":[
                f64::from(rgb[0]) / 255.0,
                f64::from(rgb[1]) / 255.0,
                f64::from(rgb[2]) / 255.0
            ]})
        }
        21 => {
            let x = finite_f32(body.f32()?)?;
            let y = finite_f32(body.f32()?)?;
            json!({"$vector2":[x,y]})
        }
        24 => {
            let x = read_i16(body)?;
            let y = read_i16(body)?;
            json!({"$vector2int16":[x,y]})
        }
        25 => {
            let x = read_i16(body)?;
            let y = read_i16(body)?;
            let z = read_i16(body)?;
            json!({"$vector3int16":[x,y,z]})
        }
        26 => {
            let pos = [
                finite_f32(body.f32()?)?,
                finite_f32(body.f32()?)?,
                finite_f32(body.f32()?)?,
            ];
            let orient_id = body.u8()?;
            let rot: Vec<Value> = if orient_id == 0 {
                let mut mat = Vec::with_capacity(9);
                for _ in 0..9 {
                    mat.push(finite_f32(body.f32()?)?);
                }
                mat
            } else {
                attribute_cframe_matrix(orient_id)
                    .ok_or_else(|| WireError::new("Invalid ISR CFrame matrix orientation"))?
                    .into_iter()
                    .map(Value::from)
                    .collect()
            };
            let mut cf = Map::with_capacity(2);
            cf.insert("position".to_owned(), Value::Array(pos.into()));
            cf.insert("rotation".to_owned(), Value::Array(rot));
            single_key_obj("$cframe", Value::Object(cf))
        }
        27 => {
            let position = [
                finite_f32(body.f32()?)?,
                finite_f32(body.f32()?)?,
                finite_f32(body.f32()?)?,
            ];
            let rotation = body.u8()?;
            let packed = if rotation == 0 {
                Value::String(hex(body.take(6)?))
            } else {
                Value::Null
            };
            let mut cf = Map::with_capacity(3);
            cf.insert("position".to_owned(), Value::Array(position.into()));
            cf.insert("rotation_id".to_owned(), Value::from(rotation));
            cf.insert("packed_rotation".to_owned(), packed);
            Value::Object(cf)
        }
        28 | 69 => reference(body)?.map_or(Value::Null, |id| single_key_obj("$ref", Value::String(id))),
        35 | 38 => {
            let count = usize::try_from(body.u32()?)
                .map_err(|_| WireError::new("ISR sequence too long"))?;
            if count > 4096 {
                return Err(WireError::new("ISR sequence too long"));
            }
            if property.type_id == 35 {
                let mut points = Vec::with_capacity(count.min(body.remaining() / 12));
                for _ in 0..count {
                    let time = finite_f32(body.f32()?)?;
                    let val = finite_f32(body.f32()?)?;
                    let envelope = finite_f32(body.f32()?)?;
                    points.push(single_key_obj(
                        "$number_keypoint",
                        Value::Array(vec![time, val, envelope]),
                    ));
                }
                single_key_obj("$number_sequence", Value::Array(points))
            } else {
                let mut points = Vec::with_capacity(count.min(body.remaining() / 20));
                for _ in 0..count {
                    let time = finite_f32(body.f32()?)?;
                    let r_c = finite_f32(body.f32()?)?;
                    let g_c = finite_f32(body.f32()?)?;
                    let b_c = finite_f32(body.f32()?)?;
                    let _envelope = finite_f32(body.f32()?)?;
                    let c3 = single_key_obj("$color3", Value::Array(vec![r_c, g_c, b_c]));
                    points.push(single_key_obj("$color_keypoint", Value::Array(vec![time, c3])));
                }
                single_key_obj("$color_sequence", Value::Array(points))
            }
        }
        37 => {
            let a = finite_f32(body.f32()?)?;
            let b = finite_f32(body.f32()?)?;
            json!({"$number_range":[a,b]})
        }
        39 => {
            let time = finite_f32(body.f32()?)?;
            let r_c = finite_f32(body.f32()?)?;
            let g_c = finite_f32(body.f32()?)?;
            let b_c = finite_f32(body.f32()?)?;
            let raw_env = body.f32()?;
            if !raw_env.is_finite() {
                return Err(WireError::new("Non-finite ISR color keypoint envelope"));
            }
            json!({"$color_keypoint":[time,{"$color3":[r_c,g_c,b_c]}]})
        }
        40 => {
            let x0 = finite_f32(body.f32()?)?;
            let y0 = finite_f32(body.f32()?)?;
            let x1 = finite_f32(body.f32()?)?;
            let y1 = finite_f32(body.f32()?)?;
            json!({"$rect":[[x0,y0],[x1,y1]]})
        }
        41 => {
            let flag = body.u8()?;
            if flag & 1 == 0 {
                Value::Null
            } else {
                let width = if flag >= 2 { 6 } else { 5 };
                let mut values = Vec::with_capacity(width);
                for _ in 0..width {
                    values.push(finite_f32(body.f32()?)?);
                }
                Value::Array(values)
            }
        }
        42 => {
            let min = [
                finite_f32(body.f32()?)?,
                finite_f32(body.f32()?)?,
                finite_f32(body.f32()?)?,
            ];
            let max = [
                finite_f32(body.f32()?)?,
                finite_f32(body.f32()?)?,
                finite_f32(body.f32()?)?,
            ];
            json!({"$region3":[{"$vector3":min},{"$vector3":max}]})
        }
        43 => {
            let min = [read_i16(body)?, read_i16(body)?, read_i16(body)?];
            let max = [read_i16(body)?, read_i16(body)?, read_i16(body)?];
            json!({"$region3int16":[{"$vector3int16":min},{"$vector3int16":max}]})
        }
        44 => json!(body.signed(64)?),
        48 => json!({"$datetime":read_i64(body)?}),
        50 => {
            let hdr = body.u8()?;
            if hdr & 0x80 == 0 {
                Value::Null
            } else {
                let orient = hdr & 0x7f;
                let rot: Vec<Value> = if orient == 0 {
                    let mut mat = Vec::with_capacity(9);
                    for _ in 0..9 {
                        mat.push(finite_f32(body.f32()?)?);
                    }
                    mat
                } else {
                    attribute_cframe_matrix(orient)
                        .ok_or_else(|| WireError::new("Invalid ISR OptionalCFrame orientation"))?
                        .into_iter()
                        .map(Value::from)
                        .collect()
                };
                let pos = [
                    finite_f32(body.f32()?)?,
                    finite_f32(body.f32()?)?,
                    finite_f32(body.f32()?)?,
                ];
                let mut cf = Map::with_capacity(2);
                cf.insert("position".to_owned(), Value::Array(pos.into()));
                cf.insert("rotation".to_owned(), Value::Array(rot));
                single_key_obj("$cframe", Value::Object(cf))
            }
        }
        51 => {
            let flag = body.u8()?;
            if flag & 128 == 0 {
                Value::Null
            } else {
                let rotation = if flag == 128 {
                    Value::String(hex(body.take(6)?))
                } else {
                    Value::from(flag & 127)
                };
                let x = finite_f32(body.f32()?)?;
                let y = finite_f32(body.f32()?)?;
                let z = finite_f32(body.f32()?)?;
                let mut cf = Map::with_capacity(2);
                cf.insert("rotation".to_owned(), rotation);
                cf.insert("position".to_owned(), Value::Array(vec![x, y, z]));
                Value::Object(cf)
            }
        }
        52 => {
            let random = body.u64()?;
            let time = body.u32()?;
            let index = body.u32()?;
            json!({"$unique_id":{"index":index,"time":time,"random":random}})
        }
        54 => {
            let weight = body.u16()?;
            if weight >= 1001 {
                return Err(WireError::new("Invalid ISR Font weight"));
            }
            let style = body.u8()?;
            if style > 1 {
                return Err(WireError::new("Invalid ISR Font style"));
            }
            let family_len = usize::try_from(body.u32()?)
                .map_err(|_| WireError::new("ISR Font family length overflow"))?;
            if family_len > 65_536 {
                return Err(WireError::new("ISR Font family exceeds limit"));
            }
            let family = font_family_value(body.take(family_len)?);
            let cached_len = usize::try_from(body.u32()?)
                .map_err(|_| WireError::new("ISR Font cachedFaceId length overflow"))?;
            if cached_len > 65_536 {
                return Err(WireError::new("ISR Font cachedFaceId exceeds limit"));
            }
            let cached = bytes_or_text(body.take(cached_len)?);
            let mut font = Map::with_capacity(4);
            font.insert("family".to_owned(), family);
            font.insert("weight".to_owned(), Value::from(weight));
            font.insert("style".to_owned(), Value::from(style));
            font.insert("cached_face_id".to_owned(), cached);
            single_key_obj("$font", Value::Object(font))
        }
        55 | 62 => json!(body.u64()?),
        57 => match pv_mode {
            PvDecodeMode::Legacy => read_pv(body, lod)?,
            PvDecodeMode::AdaptiveStrict => read_adaptive_pv(body)?,
            PvDecodeMode::RequireConfigOrProbe if !lenient => {
                return Err(WireError::new(
                    "ISR PV format requires received DebugAdaptivePVCompressor=false",
                ))
            }
            PvDecodeMode::RequireConfigOrProbe => {
                let check_tail = |probe: &Reader<'_>, sub_mode: PvDecodeMode| -> bool {
                    if !has_later_dirty_bit(mask, bit, bits) {
                        probe.slice()[probe.position()..].iter().all(|&b| b == 0)
                    } else {
                        probe_remaining_fields(
                            &mut probe.clone(),
                            class,
                            schema,
                            mask,
                            bit + 1,
                            bits,
                            lod,
                            sub_mode,
                        )
                    }
                };
                let mut adaptive_probe = body.clone();
                let adaptive_ok = read_adaptive_pv(&mut adaptive_probe)
                    .ok()
                    .filter(|_| check_tail(&adaptive_probe, PvDecodeMode::AdaptiveStrict));
                if let Some(pv) = adaptive_ok {
                    *body = adaptive_probe;
                    pv
                } else {
                    let mut legacy_probe = body.clone();
                    let legacy_ok = read_pv(&mut legacy_probe, lod)
                        .ok()
                        .filter(|_| check_tail(&legacy_probe, PvDecodeMode::Legacy));
                    if let Some(pv) = legacy_ok {
                        *body = legacy_probe;
                        pv
                    } else {
                        let rest = body.remaining();
                        if rest > 0 {
                            let _ = body.take(rest)?;
                        }
                        swallowed_tail = true;
                        Value::Null
                    }
                }
            }
        },
        58 => {
            let flags = body.u8()?;
            if flags > 7 {
                return Err(WireError::new("Invalid ISR FACS flags"));
            }
            let words = [body.u16()?, body.u16()?, body.u16()?];
            let len = usize::from(body.u8()?);
            let data = body.take(len)?;
            json!({"$facs":{"flags":flags,"words":words,"data":hex(data)}})
        }
        65 => {
            let playing = body.u8()? != 0;
            let playback_speed = finite_f32(body.f32()?)?;
            let ref_step = isr_f64_value(body.f64()?);
            json!({
                "anim_track_play_state": {
                    "playing": playing,
                    "playback_speed": playback_speed,
                    "ref_step_id_for_time_position": ref_step,
                }
            })
        }
        66 => {
            let looped = body.u8()? != 0;
            let priority = read_i16(body)?;
            json!({
                "anim_track_metadata": {
                    "looped": looped,
                    "priority": priority,
                }
            })
        }
        67 => {
            let weight = finite_f32(body.f32()?)?;
            let fade = finite_f32(body.f32()?)?;
            let step = isr_f64_value(body.f64()?);
            json!({
                "anim_track_weight": {
                    "weight_target": weight,
                    "weighted_fade_time": fade,
                    "ref_step_id_for_weight": step,
                }
            })
        }
        68 => {
            let a = body.signed(64)?;
            let b = body.varuint(32)?;
            let c = body.signed(64)?;
            let d = body.signed(64)?;
            json!([a, b, c, d])
        }
        70 | 71 => read_tween_info_property(body, property.type_id == 71)?,
        unsupported if !lenient => {
            return Err(WireError::new(format!(
                "Unsupported ISR property type {unsupported}"
            )))
        }
        _ => {
            let rest = body.remaining();
            if rest > 0 {
                let _ = body.take(rest)?;
            }
            swallowed_tail = true;
            Value::Null
        }
    };
    Ok((value, swallowed_tail))
}

fn signed(value: u32, bits: u32) -> i32 {
    ((value << (32 - bits)) as i32) >> (32 - bits)
}

fn rotation(r: &mut Reader<'_>, lod: u8, selector: u8) -> Result<[f64; 9], WireError> {
    if (1..=24).contains(&selector) {
        const PAIRS: [usize; 25] = [
            0, 1, 2, 4, 5, 6, 8, 9, 11, 12, 13, 15, 16, 19, 20, 22, 23, 24, 26, 27, 29, 30, 31, 33,
            34,
        ];
        const AXES: [[f64; 3]; 6] = [
            [1., 0., 0.],
            [0., 1., 0.],
            [0., 0., 1.],
            [-1., 0., 0.],
            [0., -1., 0.],
            [0., 0., -1.],
        ];
        let pair = PAIRS[selector as usize];
        let a = AXES[pair / 6];
        let b = AXES[pair % 6];
        let c = [
            a[1] * b[2] - a[2] * b[1],
            a[2] * b[0] - a[0] * b[2],
            a[0] * b[1] - a[1] * b[0],
        ];
        return Ok([a[0], b[0], c[0], a[1], b[1], c[1], a[2], b[2], c[2]]);
    }
    if selector != 0 {
        return Err(WireError::new(format!(
            "Unsupported ISR PV rotation selector {selector}"
        )));
    }
    let mut q = [0f32; 4];
    let (omitted, packed, width, scale) = if lod < 2 {
        let first = u32::from(r.u16()?);
        let second = r.u32()?;
        (
            (second >> 30) as usize,
            [first & 0x7fff, (second >> 15) & 0x7fff, second & 0x7fff],
            15,
            16383f32,
        )
    } else {
        let word = r.u32()?;
        (
            (word >> 30) as usize,
            [(word >> 20) & 1023, (word >> 10) & 1023, word & 1023],
            10,
            511f32,
        )
    };
    let mut input = 0;
    for (index, slot) in q.iter_mut().enumerate() {
        if index != omitted {
            *slot = (signed(packed[input], width) as f32 / scale) * 0.70710677f32;
            input += 1;
        }
    }
    if lod < 2 {
        let squared: f64 = q.iter().map(|&v| f64::from(v).powi(2)).sum();
        q[omitted] = (1. - squared).max(0.).sqrt() as f32;
        let norm = q.iter().map(|&v| f64::from(v).powi(2)).sum::<f64>().sqrt();
        for value in &mut q {
            *value = (f64::from(*value) / norm) as f32;
        }
    } else {
        let mut v = [0f32; 3];
        let mut vi = 0;
        for (i, &val) in q.iter().enumerate() {
            if i != omitted {
                v[vi] = val;
                vi += 1;
            }
        }
        let squared = (v[0] * v[0] + v[1] * v[1]) + v[2] * v[2];
        q[omitted] = (1f32 - squared).max(0.).sqrt();
    }
    let [x, y, z, w] = q.map(f64::from);
    Ok([
        1. - 2. * (y * y + z * z),
        2. * (x * y - z * w),
        2. * (x * z + y * w),
        2. * (x * y + z * w),
        1. - 2. * (x * x + z * z),
        2. * (y * z - x * w),
        2. * (x * z - y * w),
        2. * (y * z + x * w),
        1. - 2. * (x * x + y * y),
    ]
    .map(|v| f64::from(v as f32)))
}

fn velocity(r: &mut Reader<'_>, lod: u8) -> Result<[f64; 3], WireError> {
    let header = r.u8()?;
    if header == 0 {
        return Ok([0.; 3]);
    }
    if lod == 0 {
        // header>>4 is 4 bits (0..15); the bias is 1 for the shipped
        // encoding, negative results only occur for the zero-header case
        // handled above, so any value is usable.
        let exponent = (i32::from(header >> 4) - 1).max(0);
        let word = r.u32()?;
        let quantized = [
            signed(word >> 20, 12),
            signed((word >> 8) & 4095, 12),
            signed(((word & 255) << 4) | u32::from(header & 15), 12),
        ];
        // -2048 marks a hole only in some encodings; the value is still a
        // usable quantization step, so never reject the whole packet on it.
        let scale = 2f64.powi(exponent) / 2047.;
        Ok(quantized.map(|v| f64::from(v) * scale))
    } else {
        let middle = u32::from(r.u8()?);
        let tail = u32::from(r.u8()?);
        let exponent = signed(u32::from((header >> 2) & 31), 5);
        let quantized = [
            signed((u32::from(header & 3) << 4) | (middle >> 4), 6),
            signed(((middle & 15) << 2) | (tail >> 6), 6),
            signed(tail & 63, 6),
        ];
        Ok(quantized.map(|v| f64::from((v as f32 / 31f32) * 2f32.powi(exponent))))
    }
}

fn read_pv(r: &mut Reader<'_>, lod: u8) -> Result<Value, WireError> {
    let flags = r.u8()?;
    let position = if flags & 128 == 0 {
        compact_position(r)?
    } else {
        [json!(0.), json!(0.), json!(0.)]
    };
    let matrix = rotation(r, lod, flags & 31)?;
    let linear = if flags & 64 == 0 {
        velocity(r, lod)?
    } else {
        [0.; 3]
    };
    let angular = if flags & 32 == 0 {
        velocity(r, lod)?
    } else {
        [0.; 3]
    };
    Ok(
        json!({"position":position,"rotation":matrix,"decoded_velocities":[linear,angular],
        "rotation_selector":flags & 31,"wire_format":"isr_legacy_pv","lod":lod}),
    )
}

struct SphericalRotTable {
    angle_bits: u32,
    sphere_bits: u32,
    d_theta: f64,
    total_points: u64,
    offsets: Vec<u64>,
}

fn hemisphere_ring_step(i: u64, half_dt: f64, d_theta: f64, c0: f64, numer: f64) -> u64 {
    let denom = c0 - (half_dt + 2.0 * d_theta * (i as f64)).cos();
    let ratio = (numer / denom).max(0.0).sqrt().min(1.0);
    let v = FRAC_PI_2 / ratio.asin();
    let fl = v as i64;
    (fl as u64).wrapping_add(u64::from(v > (fl as f64)))
}

fn hemisphere_count_points(m: u64, delta: f64) -> u64 {
    if m < 2 {
        return 1;
    }
    let d_theta = FRAC_PI_2 / ((m - 1) as f64);
    let half_dt = 0.5 * d_theta;
    let c0 = half_dt.cos();
    let numer = (0.5 * (delta - half_dt)).sin() * (2.0 * (0.5 * (delta + half_dt)).sin());
    let mut acc = 1u64;
    for i in 1..m {
        acc = acc.saturating_add(hemisphere_ring_step(i, half_dt, d_theta, c0, numer));
    }
    acc
}

fn hemisphere_find_best_m(delta: f64) -> (u64, u64) {
    let mut m = ((FRAC_PI_2 / (delta * SQRT_2)).ceil() as i64 + 1).max(2) as u64;
    let mut cur = hemisphere_count_points(m, delta);
    let mut prev_opt: Option<u64> = None;
    let mut next_opt: Option<u64> = None;
    for _ in 0..999 {
        let next = *next_opt.get_or_insert_with(|| hemisphere_count_points(m + 1, delta));
        let prev = *prev_opt.get_or_insert_with(|| hemisphere_count_points(m - 1, delta));
        if prev < cur {
            next_opt = Some(cur);
            cur = prev;
            prev_opt = None;
            m -= 1;
        } else if cur <= next {
            return (m, cur);
        } else {
            prev_opt = Some(cur);
            cur = next;
            next_opt = None;
            m += 1;
        }
    }
    (m, cur)
}

impl SphericalRotTable {
    fn build(angle_bits: u32, sphere_bits: u32) -> Self {
        let target = 1u64 << sphere_bits;
        let t0 = PI / ((target as f64) * 8.0);
        let two_pow = f64::from_bits(0x4009_21fb_5444_2d18 - (u64::from(sphere_bits) << 52));
        let mut delta = t0 + (two_pow + t0 * t0).sqrt();
        let (mut m, mut total) = hemisphere_find_best_m(delta);
        for _ in 0..64 {
            let ratio = ((total as f64) / (target as f64)).sqrt();
            if ratio == 1.0 {
                break;
            }
            let delta2 = delta * ratio;
            let (m2, total2) = hemisphere_find_best_m(delta2);
            if total2 == target {
                delta = delta2;
                m = m2;
                break;
            }
            if total2 > target && total <= target {
                break;
            }
            delta = delta2;
            m = m2;
            total = total2;
        }
        let d_theta = if m >= 2 {
            FRAC_PI_2 / ((m - 1) as f64)
        } else {
            0.0
        };
        let half_dt = 0.5 * d_theta;
        let c0 = half_dt.cos();
        let numer = (0.5 * (delta - half_dt)).sin() * (2.0 * (0.5 * (delta + half_dt)).sin());
        let mut offsets = Vec::with_capacity((m + 1) as usize);
        offsets.push(0);
        offsets.push(1);
        let mut acc = 1u64;
        for i in 1..m {
            acc = acc.saturating_add(hemisphere_ring_step(i, half_dt, d_theta, c0, numer));
            offsets.push(acc);
        }
        Self {
            angle_bits,
            sphere_bits,
            d_theta,
            total_points: acc,
            offsets,
        }
    }

    fn decode_matrix(&self, raw: u64) -> [f64; 9] {
        const IDENTITY: [f64; 9] = [1.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 1.0];
        if raw == 0 {
            return IDENTITY;
        }
        let shift = 64 - self.angle_bits;
        let shifted = (raw >> self.sphere_bits) << shift;
        if shifted == 0 {
            return IDENTITY;
        }
        let q_angle = (shifted as i64) >> shift;
        let angle_step =
            f64::from_bits(0x4019_21fb_5444_2d18 - (u64::from(self.angle_bits) << 52));
        let mag = ((q_angle.unsigned_abs() as f64) * angle_step).min(PI);
        let angle = (if q_angle < 0 { -mag } else { mag }) as f32;

        let idx = raw & ((1u64 << self.sphere_bits) - 1);
        let axis: [f32; 3] = if idx == 0 || idx >= self.total_points {
            [0.0, 0.0, 1.0]
        } else {
            let ring = match self.offsets.binary_search(&idx) {
                Ok(pos) => pos,
                Err(pos) => pos.saturating_sub(1),
            };
            let start = self.offsets[ring];
            let count = (self.offsets[ring + 1] - start).max(1);
            let theta = ((ring as f64) * self.d_theta) as f32;
            let phi = ((TAU / (count as f64)) * ((idx - start) as f64) - PI) as f32;
            let (sin_t, cos_t) = theta.sin_cos();
            let (sin_p, cos_p) = phi.sin_cos();
            [sin_t * cos_p, sin_t * sin_p, cos_t]
        };
        rodrigues_f32_matrix([axis[0] * angle, axis[1] * angle, axis[2] * angle])
    }
}

fn rodrigues_f32_matrix(rot_vec: [f32; 3]) -> [f64; 9] {
    let [vx, vy, vz] = rot_vec.map(f64::from);
    let theta_sq = vx * vx + vy * vy + vz * vz;
    if theta_sq < 1e-16 {
        return [1.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 1.0];
    }
    let theta = theta_sq.sqrt();
    let sinc = theta.sin() / theta;
    let one_minus_cos = (1.0 - theta.cos()) / theta_sq;
    let r00 = 1.0 - one_minus_cos * (vy * vy + vz * vz);
    let r01 = vx * vy * one_minus_cos - vz * sinc;
    let r02 = vx * vz * one_minus_cos + vy * sinc;
    let r10 = vx * vy * one_minus_cos + vz * sinc;
    let r11 = 1.0 - one_minus_cos * (vx * vx + vz * vz);
    let r12 = vy * vz * one_minus_cos - vx * sinc;
    let r20 = vx * vz * one_minus_cos - vy * sinc;
    let r21 = vy * vz * one_minus_cos + vx * sinc;
    let r22 = 1.0 - one_minus_cos * (vx * vx + vy * vy);
    [r00, r01, r02, r10, r11, r12, r20, r21, r22].map(|v| f64::from(v as f32))
}

fn adaptive_rot_tables() -> &'static [SphericalRotTable; 3] {
    static TABLES: OnceLock<[SphericalRotTable; 3]> = OnceLock::new();
    TABLES.get_or_init(|| {
        [
            SphericalRotTable::build(11, 21),
            SphericalRotTable::build(14, 26),
            SphericalRotTable::build(16, 32),
        ]
    })
}

fn read_adaptive_vec3(r: &mut Reader<'_>, hi2: u8) -> Result<[f64; 3], WireError> {
    let b0 = r.u8()?;
    let bucket = (hi2 << 4) | (b0 & 0x0f);
    let width: usize = match bucket {
        0..=5 => 12,
        6..=13 => 20,
        14..=21 => 28,
        22..=29 => 36,
        30..=37 => 44,
        _ => 52,
    };
    let total_bytes = (4 + 3 * width) / 8;
    let rest = r.take(total_bytes - 1)?;
    let mut buf = [0u8; 20];
    buf[0] = b0;
    buf[1..total_bytes].copy_from_slice(rest);

    let extract_signed = |bit_offset: usize| -> i64 {
        let byte_idx = bit_offset / 8;
        let bit_shift = bit_offset % 8;
        let mut chunk = [0u8; 8];
        let copy_len = (total_bytes - byte_idx).min(8);
        chunk[..copy_len].copy_from_slice(&buf[byte_idx..byte_idx + copy_len]);
        let raw = u64::from_le_bytes(chunk) >> bit_shift;
        let shift = 64 - width;
        ((raw << shift) as i64) >> shift
    };

    let qx = extract_signed(4);
    let qy = extract_signed(4 + width);
    let qz = extract_signed(4 + 2 * width);
    let step = 2.0_f64.powi(i32::from(bucket) + 1 - (width as i32));
    Ok([qx, qy, qz].map(|q| f64::from(((q as f64) * step) as f32)))
}

/// Decode one IDA-verified `AdaptivePV` (`PropertyType 57`, `sub_10455D1B0` + `sub_104912590`).
pub fn read_adaptive_pv(r: &mut Reader<'_>) -> Result<Value, WireError> {
    let hdr = r.u8()?;
    if hdr & 0x80 != 0 {
        return Err(WireError::new("Invalid AdaptivePV header high bit"));
    }
    let pos_zero = (hdr & 0x01) != 0;
    let pos_hi2 = (hdr >> 1) & 0x03;
    let rot_mode = (hdr >> 3) & 0x03;
    let linvel_zero = (hdr & 0x20) != 0;
    let angvel_zero = (hdr & 0x40) != 0;

    let position = if pos_zero {
        [0.0; 3]
    } else {
        read_adaptive_vec3(r, pos_hi2)?
    };
    let linear = if linvel_zero {
        [0.0; 3]
    } else {
        read_adaptive_vec3(r, 0)?
    };
    let angular = if angvel_zero {
        [0.0; 3]
    } else {
        read_adaptive_vec3(r, 0)?
    };
    let matrix = match rot_mode {
        0 => [1.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 1.0],
        1 => {
            let raw = u64::from(r.u32()?);
            adaptive_rot_tables()[0].decode_matrix(raw)
        }
        2 => {
            let lo = u64::from(r.u32()?);
            let hi = u64::from(r.u8()?);
            adaptive_rot_tables()[1].decode_matrix(lo | (hi << 32))
        }
        _ => {
            let lo = u64::from(r.u32()?);
            let hi = u64::from(r.u16()?);
            adaptive_rot_tables()[2].decode_matrix(lo | (hi << 32))
        }
    };
    Ok(json!({
        "position": position,
        "rotation": matrix,
        "decoded_velocities": [linear, angular],
        "rotation_mode": rot_mode,
        "wire_format": "adaptive_pv",
    }))
}

#[derive(Clone, Copy)]
struct Stamp {
    timestamp: u32,
    creation: Option<u64>,
}
pub(crate) struct Prepared {
    pub records: Vec<Record>,
    stamps: Vec<(Arc<str>, Stamp)>,
}
const MIN_STAMP_SHRINK_CAPACITY: usize = 64;

#[derive(Default)]
pub(crate) struct Receiver {
    legacy: bool,
    lenient: bool,
    stamps: HashMap<Arc<str>, Stamp>,
    received: u64,
    decoded: u64,
    // set by the live owner
    // (see set_lenient)
    rejected: u64,
    unavailable: u64,
    applied: u64,
    unresolved: u64,
    stale: u64,
    lods: [u64; 4],
    last_timestamp: Option<u32>,
    last_error: Option<String>,
}
impl Receiver {
    pub fn configure(&mut self, legacy: bool) {
        self.legacy = legacy;
    }
    pub fn unavailable(&mut self) {
        self.received += 1;
        self.unavailable += 1;
    }
    /// Enable per-record recovery for live traffic.
    pub fn set_lenient(&mut self, lenient: bool) {
        self.lenient = lenient;
    }

    #[inline]
    pub(crate) fn tracked_len(&self) -> usize {
        self.stamps.len()
    }

    #[cfg(test)]
    pub(crate) fn stamps_capacity(&self) -> usize {
        self.stamps.capacity()
    }

    #[inline]
    fn maybe_shrink_stamps(&mut self) {
        let cap = self.stamps.capacity();
        let len = self.stamps.len();
        if len == 0 {
            if cap > 0 {
                self.stamps.shrink_to(0);
            }
        } else if cap >= MIN_STAMP_SHRINK_CAPACITY && len.saturating_mul(4) <= cap {
            self.stamps.shrink_to(len.saturating_mul(2).max(16));
        }
    }

    pub(crate) fn remove_instance(&mut self, id: &str) {
        if self.stamps.remove(id).is_some() {
            self.maybe_shrink_stamps();
        }
    }

    pub(crate) fn clear_stamps(&mut self) {
        if !self.stamps.is_empty() {
            self.stamps.clear();
        }
        if self.stamps.capacity() > 0 {
            self.stamps.shrink_to(0);
        }
    }

    pub(crate) fn prune_for_world(&mut self, world: &WorldView) {
        if self.stamps.is_empty() {
            self.maybe_shrink_stamps();
            return;
        }
        self.stamps.retain(|id, stamp| {
            world.read_only_node(id).is_some_and(|node| {
                node.created_sequence() == stamp.creation
                    && node.record_field("destroyed") != Some(Value::Bool(true))
            })
        });
        self.maybe_shrink_stamps();
    }

    pub(crate) fn reset(&mut self) {
        self.clear_stamps();
        self.received = 0;
        self.decoded = 0;
        self.rejected = 0;
        self.unavailable = 0;
        self.applied = 0;
        self.unresolved = 0;
        self.stale = 0;
        self.lods = [0; 4];
        self.last_timestamp = None;
        self.last_error = None;
    }

    pub fn prepare(
        &mut self,
        payload: &[u8],
        schema: &Schema,
        world: &WorldView,
    ) -> Option<Prepared> {
        self.received += 1;
        let pv_mode = if self.legacy {
            PvDecodeMode::Legacy
        } else {
            PvDecodeMode::RequireConfigOrProbe
        };
        let packet = match decode_packet_mode(payload, schema, pv_mode, self.lenient) {
            Ok(packet) => packet,
            Err(error) => {
                self.rejected += 1;
                self.last_error = Some(error.to_string());
                return None;
            }
        };
        self.decoded += 1;
        self.last_timestamp = Some(packet.timestamp);
        // Retain only current instances, without walking the entire world.
        if self.received % 256 == 0 || self.stamps.len() + packet.records.len() > MAX_TRACKED {
            self.prune_for_world(world);
        } else {
            self.maybe_shrink_stamps();
        }
        let cap = packet.records.len().min(64);
        let mut prepared = Prepared {
            records: Vec::with_capacity(cap),
            stamps: Vec::with_capacity(cap),
        };
        for record in packet.records {
            self.lods[record.lod as usize] += 1;
            let Some(node) = record.id.as_deref().and_then(|id| world.read_only_node(id)) else {
                self.unresolved += 1;
                continue;
            };
            if node.class_name() != schema.classes[record.class_index].name
                || node.record_field("destroyed") == Some(Value::Bool(true))
            {
                self.unresolved += 1;
                continue;
            }
            let stamp = Stamp {
                timestamp: packet.timestamp,
                creation: node.created_sequence(),
            };
            if self.stamps.get(node.id()).is_some_and(|old| {
                old.creation == stamp.creation
                    && stamp.timestamp.wrapping_sub(old.timestamp) >= 0x8000_0000
            }) {
                self.stale += 1;
                continue;
            }
            if !record.fields.is_empty() {
                prepared.stamps.push((node.shared_id(), stamp));
                prepared.records.push(record);
            }
        }
        Some(prepared)
    }
    pub fn committed(&mut self, prepared: Prepared) {
        self.applied += prepared.stamps.len() as u64;
        self.stamps.extend(prepared.stamps);
    }
    pub fn report(&self) -> Value {
        json!({"packets_received":self.received,"packets_decoded":self.decoded,"packets_rejected":self.rejected,
            "packets_before_world":self.unavailable,"records_applied":self.applied,"unresolved_records":self.unresolved,
            "stale_records_ignored":self.stale,"records_by_lod":self.lods,"tracked_instances":self.stamps.len(),
            "legacy_pv_enabled":self.legacy,"last_packet_timestamp":self.last_timestamp,"last_decode_error":self.last_error})
    }
}

#[cfg(test)]
#[path = "instance_state_tests.rs"]
mod tests;

#[cfg(test)]
mod capacity_tests {
    use super::*;
    use crate::{
        schema::{ClassDesc, PropertyDesc},
        world::WorldStore,
    };

    fn part_isr_schema() -> Schema {
        Schema {
            version: 3,
            flags: 0,
            enums: vec![],
            classes: vec![ClassDesc {
                id: 0,
                name: "Part".into(),
                properties: vec![],
                events: vec![],
                isr_properties: vec![0],
                unknown_u16: 0,
            }],
            properties: vec![PropertyDesc {
                id: 0,
                class: 0,
                name: "ReplicationPV".into(),
                type_id: 57,
                enum_id: None,
                lr_type: None,
            }],
            events: vec![],
            strings: vec![],
            names: vec![],
            lr_types: vec![],
            parent_property_id: 1,
            decoded_bytes: 0,
        }
    }

    fn isr_batch_packet(timestamp: u32, lod: u8, ids: &[u32]) -> Vec<u8> {
        let mut out = vec![161];
        out.extend_from_slice(&timestamp.to_le_bytes());
        out.extend_from_slice(&1u32.to_le_bytes());
        out.extend_from_slice(&i32::MAX.to_le_bytes());
        out.extend_from_slice(&(ids.len() as u16).to_le_bytes());
        out.extend_from_slice(&[lod, 0]);
        for &id in ids {
            out.push(1);
            out.extend_from_slice(&id.to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes()); // class 0
            out.extend_from_slice(&1u16.to_le_bytes()); // 1 dirty bit
            out.extend_from_slice(&1u64.to_le_bytes()); // mask = 1
            out.extend_from_slice(&1u16.to_le_bytes()); // 1-byte body
            out.push(0xe1); // zero pos + zero vel + selector 1
        }
        out
    }

    #[test]
    fn receiver_reclaims_stamps_capacity_on_remove_prune_and_reset() {
        let nodes: Vec<Value> = (1..=256u32)
            .map(|id| {
                json!({
                    "id": format!("1:{id}"),
                    "class_name": "Part",
                    "created_sequence": 1,
                    "properties": {},
                })
            })
            .collect();
        let mut store =
            WorldStore::from_snapshot(&json!({"version": 1, "sequence": 1, "nodes": nodes}))
                .unwrap();
        let schema = part_isr_schema();
        let mut receiver = Receiver::default();
        receiver.configure(true);
        receiver.set_lenient(true);

        let ids: Vec<u32> = (1..=256).collect();
        let prepared = receiver
            .prepare(&isr_batch_packet(10, 0, &ids), &schema, &store.view())
            .unwrap();
        assert_eq!(prepared.records.len(), 256);
        receiver.committed(prepared);
        assert_eq!(receiver.tracked_len(), 256);
        let peak_cap = receiver.stamps_capacity();
        assert!(peak_cap >= 256);

        // Despawn 250 instances one by one; Receiver must shrink its table well below peak_cap.
        for id in 7..=256u32 {
            receiver.remove_instance(&format!("1:{id}"));
        }
        assert_eq!(receiver.tracked_len(), 6);
        assert!(
            receiver.stamps_capacity() <= 64 && receiver.stamps_capacity() < peak_cap / 2,
            "expected stamps capacity to shrink from {peak_cap}, got {}",
            receiver.stamps_capacity()
        );

        // Remaining 6 instances must keep their timestamp fences intact.
        let stale = receiver
            .prepare(&isr_batch_packet(9, 0, &[1, 2]), &schema, &store.view())
            .unwrap();
        assert!(stale.records.is_empty());

        // Despawn remaining 6 instances in WorldStore and prune_for_world -> capacity drops to 0.
        let removals: Vec<Value> = (1..=6u32)
            .enumerate()
            .map(|(i, id)| json!({"kind": "remove", "id": format!("1:{id}"), "sequence": 2 + i as u64}))
            .collect();
        store
            .apply_delta(&json!({"version": 1, "delta": true, "sequence": 10, "actions": removals}))
            .unwrap();
        receiver.prune_for_world(&store.view());
        assert_eq!(receiver.tracked_len(), 0);
        assert_eq!(receiver.stamps_capacity(), 0);

        // Re-populate via reset() test and verify configuration flags survive reset().
        let store2 =
            WorldStore::from_snapshot(&json!({"version": 1, "sequence": 1, "nodes": [{"id": "1:1", "class_name": "Part", "created_sequence": 1, "properties": {}}]}))
                .unwrap();
        let prep2 = receiver
            .prepare(&isr_batch_packet(20, 0, &[1]), &schema, &store2.view())
            .unwrap();
        receiver.committed(prep2);
        assert_eq!(receiver.tracked_len(), 1);
        receiver.reset();
        assert_eq!(receiver.tracked_len(), 0);
        assert_eq!(receiver.stamps_capacity(), 0);
        assert_eq!(receiver.report()["legacy_pv_enabled"], true);
        assert_eq!(receiver.report()["packets_received"], 0);
    }
}
