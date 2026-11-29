//! Bounded conversion between the host's JSON wire values and Luau values.
//!
//! Engine-specific userdata stays owned by its binding module. Those modules
//! register small codecs here so serialization does not depend on world types.

use std::borrow::Cow;

use mlua::{AnyUserData, Lua, Table, Value, Vector};
use serde_json::{Map, Number, Value as Json};

const MAX_DEPTH: usize = 128;
const MAX_ITEMS: usize = 10_000;
const MAX_JSON_ITEMS: usize = 1_000_000;
const MAX_JSON_BYTES: usize = 16 * 1024 * 1024;
const MAX_CAPTURE_BYTES: usize = 96 * 1024;
const MAX_BUFFER_BYTES: usize = 2 * 1024 * 1024;
const INITIAL_CODEC_SLOTS: usize = 64;
const STACK_HEX_BYTES: usize = 512;

#[derive(Clone, Copy)]
pub struct Codec {
    pub key: &'static str,
    pub type_name: &'static str,
    pub decode: fn(&Lua, &Json) -> mlua::Result<Value>,
    pub encode: fn(&AnyUserData) -> mlua::Result<Option<Json>>,
}

#[derive(Clone, Copy, Default)]
struct CodecSlot {
    hash: u64,
    codec: Option<Codec>,
}

/// Compact open-addressed table for O(1) `$tag` decode lookup plus a
/// deduplicated hot-first slice for zero-allocation userdata encoding.
#[derive(Default)]
struct CodecRegistry {
    slots: Vec<CodecSlot>,
    entries: Vec<Codec>,
    encoders: Vec<Codec>,
}

#[inline]
fn fast_tag_hash(key: &str) -> u64 {
    let bytes = key.as_bytes();
    let mut h: u64 = 0xcbf2_9ce4_8422_2325 ^ (bytes.len() as u64);
    let mut i = 0;
    while i + 8 <= bytes.len() {
        let mut word = [0u8; 8];
        word.copy_from_slice(&bytes[i..i + 8]);
        h = (h ^ u64::from_le_bytes(word)).wrapping_mul(0x517c_c1b7_2722_0a95);
        i += 8;
    }
    while i < bytes.len() {
        h = (h ^ u64::from(bytes[i])).wrapping_mul(0x517c_c1b7_2722_0a95);
        i += 1;
    }
    h ^ (h >> 32)
}

impl CodecRegistry {
    fn insert(&mut self, codec: Codec) {
        if let Some(existing) = self.entries.iter_mut().find(|c| c.key == codec.key) {
            *existing = codec;
            let hash = fast_tag_hash(codec.key);
            let mask = self.slots.len() - 1;
            let mut idx = (hash as usize) & mask;
            loop {
                let slot = &mut self.slots[idx];
                if let Some(current) = slot.codec {
                    if slot.hash == hash && current.key == codec.key {
                        slot.codec = Some(codec);
                        break;
                    }
                } else {
                    slot.hash = hash;
                    slot.codec = Some(codec);
                    break;
                }
                idx = (idx + 1) & mask;
            }
            self.rebuild_encoders();
            return;
        }

        self.entries.push(codec);
        let needed_len = self.entries.len();
        if self.slots.is_empty() {
            self.slots = vec![CodecSlot::default(); INITIAL_CODEC_SLOTS];
            for &entry in &self.entries {
                Self::insert_slot(&mut self.slots, entry);
            }
        } else if needed_len * 4 >= self.slots.len() * 3 {
            let new_cap = self.slots.len() * 2;
            self.slots = vec![CodecSlot::default(); new_cap];
            for &entry in &self.entries {
                Self::insert_slot(&mut self.slots, entry);
            }
        } else {
            Self::insert_slot(&mut self.slots, codec);
        }
        self.rebuild_encoders();
    }

    #[inline]
    fn insert_slot(slots: &mut [CodecSlot], codec: Codec) {
        let hash = fast_tag_hash(codec.key);
        let mask = slots.len() - 1;
        let mut idx = (hash as usize) & mask;
        loop {
            if slots[idx].codec.is_none() {
                slots[idx] = CodecSlot {
                    hash,
                    codec: Some(codec),
                };
                return;
            }
            idx = (idx + 1) & mask;
        }
    }

    fn rebuild_encoders(&mut self) {
        const HOT_KEYS: [&str; 9] = [
            "$cframe",
            "$color3",
            "$vector2",
            "$udim2",
            "$udim",
            "$enum",
            "$ref",
            "$vector2int16",
            "$vector3int16",
        ];
        self.encoders.clear();
        self.encoders.reserve(self.entries.len());
        let push_dedup = |codec: Codec, out: &mut Vec<Codec>| {
            if !out
                .iter()
                .any(|existing| std::ptr::fn_addr_eq(existing.encode, codec.encode))
            {
                out.push(codec);
            }
        };
        for hot in HOT_KEYS {
            if let Some(&codec) = self.entries.iter().find(|c| c.key == hot) {
                push_dedup(codec, &mut self.encoders);
            }
        }
        for &codec in &self.entries {
            push_dedup(codec, &mut self.encoders);
        }
    }

    #[inline]
    fn get(&self, key: &str) -> Option<Codec> {
        if self.slots.is_empty() {
            return None;
        }
        let hash = fast_tag_hash(key);
        let mask = self.slots.len() - 1;
        let mut idx = (hash as usize) & mask;
        loop {
            let slot = unsafe { self.slots.get_unchecked(idx) };
            match slot.codec {
                Some(codec) => {
                    if slot.hash == hash && codec.key == key {
                        return Some(codec);
                    }
                }
                None => return None,
            }
            idx = (idx + 1) & mask;
        }
    }
}

pub fn register_codec(lua: &Lua, codec: Codec) -> mlua::Result<()> {
    if lua.app_data_ref::<CodecRegistry>().is_none() {
        lua.set_app_data(CodecRegistry::default());
    }
    lua.app_data_mut::<CodecRegistry>()
        .expect("codec registry was just installed")
        .insert(codec);
    Ok(())
}

#[inline]
fn codec_from(registry: Option<&CodecRegistry>, key: &str) -> Option<Codec> {
    registry.and_then(|r| r.get(key))
}

fn error(message: impl Into<String>) -> mlua::Error {
    mlua::Error::RuntimeError(message.into())
}

const HEX_DECODE_LUT: [u8; 256] = {
    let mut lut = [0xFFu8; 256];
    let mut c = b'0';
    while c <= b'9' {
        lut[c as usize] = c - b'0';
        c += 1;
    }
    let mut c = b'a';
    while c <= b'f' {
        lut[c as usize] = c - b'a' + 10;
        c += 1;
    }
    let mut c = b'A';
    while c <= b'F' {
        lut[c as usize] = c - b'A' + 10;
        c += 1;
    }
    lut
};

#[inline]
fn decode_hex_into(bytes: &[u8], dst: &mut [u8]) -> mlua::Result<()> {
    for (slot, pair) in dst.iter_mut().zip(bytes.chunks_exact(2)) {
        let hi = HEX_DECODE_LUT[pair[0] as usize];
        let lo = HEX_DECODE_LUT[pair[1] as usize];
        if (hi | lo) & 0xF0 != 0 {
            return Err(error("invalid hex byte string"));
        }
        *slot = (hi << 4) | lo;
    }
    Ok(())
}

#[inline]
fn validate_hex(text: &str, limit: usize) -> mlua::Result<()> {
    if text.len() % 2 != 0 || text.len() / 2 > limit {
        return Err(error("invalid or oversized hex byte string"));
    }
    for &b in text.as_bytes() {
        if HEX_DECODE_LUT[b as usize] == 0xFF {
            return Err(error("invalid hex byte string"));
        }
    }
    Ok(())
}

fn decode_hex(text: &str, limit: usize) -> mlua::Result<Vec<u8>> {
    let out_len = text.len() / 2;
    if text.len() % 2 != 0 || out_len > limit {
        return Err(error("invalid or oversized hex byte string"));
    }
    let mut result = vec![0u8; out_len];
    decode_hex_into(text.as_bytes(), &mut result)?;
    Ok(result)
}

#[inline]
fn decode_hex_with<R>(
    text: &str,
    limit: usize,
    f: impl FnOnce(&[u8]) -> mlua::Result<R>,
) -> mlua::Result<(usize, R)> {
    let out_len = text.len() / 2;
    if text.len() % 2 != 0 || out_len > limit {
        return Err(error("invalid or oversized hex byte string"));
    }
    if out_len <= STACK_HEX_BYTES {
        let mut stack = [0u8; STACK_HEX_BYTES];
        decode_hex_into(text.as_bytes(), &mut stack[..out_len])?;
        Ok((out_len, f(&stack[..out_len])?))
    } else {
        let mut heap = vec![0u8; out_len];
        decode_hex_into(text.as_bytes(), &mut heap)?;
        Ok((out_len, f(&heap)?))
    }
}

#[inline]
fn single_tagged_field<'a>(value: &'a Json, expected_key: &str) -> Option<&'a Json> {
    let obj = value.as_object()?;
    if obj.len() != 1 {
        return None;
    }
    let (k, v) = obj.iter().next()?;
    (k == expected_key).then_some(v)
}

#[inline]
fn json_number_tag(tag_val: &Json) -> mlua::Result<f64> {
    match tag_val.as_str() {
        Some("nan") => Ok(f64::NAN),
        Some("inf") => Ok(f64::INFINITY),
        Some("-inf") => Ok(f64::NEG_INFINITY),
        _ => Err(error("invalid $number tag")),
    }
}

#[inline]
fn json_number(value: &Json) -> mlua::Result<f64> {
    if let Some(n) = value.as_f64() {
        return Ok(n);
    }
    if let Some(obj) = value.as_object() {
        let maybe_tag = if obj.len() == 1 {
            obj.iter()
                .next()
                .and_then(|(k, v)| (k == "$number").then_some(v))
        } else {
            obj.get("$number")
        };
        if let Some(tag_val) = maybe_tag {
            return json_number_tag(tag_val);
        }
    }
    Err(error("expected a number"))
}

pub fn from_json(lua: &Lua, value: &Json) -> mlua::Result<Value> {
    let registry = lua.app_data_ref::<CodecRegistry>();
    let registry = registry.as_deref();
    let mut budget = DecodeBudget { items: 0, bytes: 0 };
    decode_inner(lua, registry, value, 0, &mut budget)
}

struct DecodeBudget {
    items: usize,
    bytes: usize,
}

fn decode_dollar_tag(
    lua: &Lua,
    registry: Option<&CodecRegistry>,
    value: &Json,
    key: &str,
    body: &Json,
    depth: usize,
    budget: &mut DecodeBudget,
) -> mlua::Result<Option<Value>> {
    match key {
        "$number" => return Ok(Some(Value::Number(json_number_tag(body)?))),
        "$vector3" => {
            let Some([a, b, c]) = body.as_array().map(Vec::as_slice) else {
                return Err(error("$vector3 requires three components"));
            };
            let x = json_number(a)? as f32;
            let y = json_number(b)? as f32;
            let z = json_number(c)? as f32;
            return Ok(Some(Value::Vector(Vector::new(x, y, z))));
        }
        "$bytes_hex" => {
            let text = body
                .as_str()
                .ok_or_else(|| error("$bytes_hex must be a string"))?;
            let byte_len = text.len() / 2;
            let next_bytes = budget.bytes.saturating_add(byte_len);
            if text.len() % 2 == 0 && byte_len <= MAX_BUFFER_BYTES && next_bytes > MAX_JSON_BYTES {
                validate_hex(text, MAX_BUFFER_BYTES)?;
                return Err(error("JSON byte budget exceeded"));
            }
            let (decoded_len, lua_str) =
                decode_hex_with(text, MAX_BUFFER_BYTES, |bytes| lua.create_string(bytes))?;
            budget.bytes = budget.bytes.saturating_add(decoded_len);
            if budget.bytes > MAX_JSON_BYTES {
                return Err(error("JSON byte budget exceeded"));
            }
            return Ok(Some(Value::String(lua_str)));
        }
        "$buffer_hex" => {
            let text = body
                .as_str()
                .ok_or_else(|| error("$buffer_hex must be a string"))?;
            let byte_len = text.len() / 2;
            let next_bytes = budget.bytes.saturating_add(byte_len);
            if text.len() % 2 == 0 && byte_len <= MAX_BUFFER_BYTES && next_bytes > MAX_JSON_BYTES {
                validate_hex(text, MAX_BUFFER_BYTES)?;
                return Err(error("JSON byte budget exceeded"));
            }
            let (decoded_len, lua_buf) =
                decode_hex_with(text, MAX_BUFFER_BYTES, |bytes| lua.create_buffer(bytes))?;
            budget.bytes = budget.bytes.saturating_add(decoded_len);
            if budget.bytes > MAX_JSON_BYTES {
                return Err(error("JSON byte budget exceeded"));
            }
            return Ok(Some(Value::Buffer(lua_buf)));
        }
        "$remote_array" => {
            let values = body
                .as_array()
                .filter(|v| v.len() <= MAX_ITEMS)
                .ok_or_else(|| error("$remote_array must contain an array"))?;
            let table = lua.create_table_with_capacity(values.len(), 0)?;
            for (i, item) in values.iter().enumerate() {
                table.raw_set(
                    (i + 1) as i64,
                    decode_inner(lua, registry, item, depth + 1, budget)?,
                )?;
            }
            return Ok(Some(Value::Table(table)));
        }
        "$remote_map" => {
            let values = body
                .as_array()
                .filter(|v| v.len() <= MAX_ITEMS)
                .ok_or_else(|| error("$remote_map must contain key/value pairs"))?;
            let table = lua.create_table_with_capacity(0, values.len())?;
            for pair in values {
                let Some([k_json, v_json]) = pair.as_array().map(Vec::as_slice) else {
                    return Err(error("$remote_map item must be a pair"));
                };
                let k = decode_inner(lua, registry, k_json, depth + 1, budget)?;
                if matches!(k, Value::Nil) {
                    return Err(error("table index is nil"));
                }
                table.raw_set(k, decode_inner(lua, registry, v_json, depth + 1, budget)?)?;
            }
            return Ok(Some(Value::Table(table)));
        }
        "$unique_id" => {
            if let Some(codec) = codec_from(registry, key) {
                return (codec.decode)(lua, value).map(Some);
            }
            return decode_unique_id(lua, body).map(Some);
        }
        "$udim3" => {
            if let Some(codec) = codec_from(registry, key) {
                return (codec.decode)(lua, value).map(Some);
            }
            return decode_udim3_table(lua, registry, body, depth, budget).map(Some);
        }
        "$facs" => {
            if let Some(codec) = codec_from(registry, key) {
                return (codec.decode)(lua, value).map(Some);
            }
            return decode_facs_table(lua, body, budget).map(Some);
        }
        "$slim_payload" => {
            if let Some(codec) = codec_from(registry, key) {
                return (codec.decode)(lua, value).map(Some);
            }
            return decode_slim_payload_table(lua, body, budget).map(Some);
        }
        _ => {}
    }
    if let Some(codec) = codec_from(registry, key) {
        if let Some(normalized) = normalize_wire_codec_input(key, body)? {
            return (codec.decode)(lua, &normalized).map(Some);
        }
        return (codec.decode)(lua, value).map(Some);
    }
    Ok(None)
}

fn decode_inner(
    lua: &Lua,
    registry: Option<&CodecRegistry>,
    value: &Json,
    depth: usize,
    budget: &mut DecodeBudget,
) -> mlua::Result<Value> {
    if depth > MAX_DEPTH {
        return Err(error("JSON nesting limit exceeded"));
    }
    budget.items += 1;
    if budget.items > MAX_JSON_ITEMS {
        return Err(error("JSON item limit exceeded"));
    }
    match value {
        Json::Null => Ok(Value::Nil),
        Json::Bool(b) => Ok(Value::Boolean(*b)),
        Json::Number(n) => {
            if let Some(i) = n.as_i64() {
                Ok(Value::Integer(i))
            } else if let Some(u) = n.as_u64().filter(|u| *u <= i64::MAX as u64) {
                Ok(Value::Integer(u as i64))
            } else {
                Ok(Value::Number(
                    n.as_f64().ok_or_else(|| error("invalid JSON number"))?,
                ))
            }
        }
        Json::String(s) => {
            budget.bytes = budget.bytes.saturating_add(s.len());
            if budget.bytes > MAX_JSON_BYTES {
                return Err(error("JSON string budget exceeded"));
            }
            Ok(Value::String(lua.create_string(s.as_bytes())?))
        }
        Json::Array(items) => {
            if items.len() > MAX_ITEMS {
                return Err(error("JSON array item limit exceeded"));
            }
            let table = lua.create_table_with_capacity(items.len(), 0)?;
            for (i, item) in items.iter().enumerate() {
                table.raw_set(
                    (i + 1) as i64,
                    decode_inner(lua, registry, item, depth + 1, budget)?,
                )?;
            }
            Ok(Value::Table(table))
        }
        Json::Object(object) => {
            if object.len() == 1 {
                let (key, body) = object.iter().next().expect("one element");
                if key.as_bytes().first() == Some(&b'$') {
                    if let Some(decoded) =
                        decode_dollar_tag(lua, registry, value, key, body, depth, budget)?
                    {
                        return Ok(decoded);
                    }
                }
                budget.bytes = budget.bytes.saturating_add(key.len());
                if budget.bytes > MAX_JSON_BYTES {
                    return Err(error("JSON key budget exceeded"));
                }
                let table = lua.create_table_with_capacity(0, 1)?;
                table.raw_set(
                    key.as_str(),
                    decode_inner(lua, registry, body, depth + 1, budget)?,
                )?;
                return Ok(Value::Table(table));
            }
            if object.len() > MAX_ITEMS {
                return Err(error("JSON object item limit exceeded"));
            }
            let table = lua.create_table_with_capacity(0, object.len())?;
            for (key, child) in object {
                budget.bytes = budget.bytes.saturating_add(key.len());
                if budget.bytes > MAX_JSON_BYTES {
                    return Err(error("JSON key budget exceeded"));
                }
                table.raw_set(
                    key.as_str(),
                    decode_inner(lua, registry, child, depth + 1, budget)?,
                )?;
            }
            Ok(Value::Table(table))
        }
    }
}

/// Strict equivalent of the standard JSONEncode table rules: arrays must be
/// dense positive integer indices, and objects must use string keys only.
pub fn json_encode_value(lua: &Lua, value: &Value) -> mlua::Result<Json> {
    let registry = lua.app_data_ref::<CodecRegistry>();
    let registry = registry.as_deref();
    let mut budget = EncodeBudget {
        items: 0,
        bytes: 0,
        max_bytes: MAX_JSON_BYTES,
        ancestors: Vec::new(),
    };
    encode_inner(lua, registry, value, 0, &mut budget)
}

/// Matches the legacy world mutation converter: Lua tables become JSON
/// objects, with string keys preserved and numeric keys formatted using the
/// six-decimal spelling used by `std::to_string(double)`.
pub fn mutation_json(lua: &Lua, value: &Value) -> mlua::Result<Json> {
    let registry = lua.app_data_ref::<CodecRegistry>();
    let registry = registry.as_deref();
    let mut budget = EncodeBudget {
        items: 0,
        bytes: 0,
        max_bytes: MAX_CAPTURE_BYTES,
        ancestors: Vec::new(),
    };
    mutation_inner(lua, registry, value, 0, &mut budget)
}

/// Legacy mutation/output capture conversion. Unlike JSONEncode, every Lua
/// table is an object and numeric keys use the original six-decimal format.
pub fn to_json(lua: &Lua, value: &Value) -> mlua::Result<Json> {
    mutation_json(lua, value)
}

fn mutation_inner(
    lua: &Lua,
    registry: Option<&CodecRegistry>,
    value: &Value,
    depth: usize,
    budget: &mut EncodeBudget,
) -> mlua::Result<Json> {
    if depth > MAX_DEPTH {
        return Err(error("mutation value nesting limit exceeded"));
    }
    budget.items += 1;
    if budget.items > 5_000 {
        return Err(error("mutation value item limit exceeded"));
    }
    match value {
        Value::Table(table) => {
            let ptr = table.to_pointer();
            if budget.ancestors.contains(&ptr) {
                return Err(error("mutation value contains a cyclic table"));
            }
            budget.ancestors.push(ptr);
            let mut object = Map::new();
            let mut count = 0usize;
            for pair in table.pairs::<Value, Value>() {
                let (key, item) = pair?;
                count += 1;
                if count > 5_000 {
                    budget.ancestors.pop();
                    return Err(error("table mutation item limit exceeded"));
                }
                let text = match key {
                    Value::String(s) => {
                        let bytes = s.as_bytes();
                        budget.bytes = budget.bytes.saturating_add(bytes.len());
                        if budget.bytes > MAX_CAPTURE_BYTES {
                            budget.ancestors.pop();
                            return Err(error("table key exceeds mutation size limit"));
                        }
                        std::str::from_utf8(&bytes)
                            .map_err(|_| error("mutation table keys must be valid UTF-8"))?
                            .to_owned()
                    }
                    Value::Integer(i) => {
                        if i.unsigned_abs() <= 9_007_199_254_740_991 {
                            format!("{i}.000000")
                        } else {
                            format!("{:.6}", i as f64)
                        }
                    }
                    Value::Number(n) => {
                        if !n.is_finite() {
                            budget.ancestors.pop();
                            return Err(error("mutation table keys must be finite numbers"));
                        }
                        format!("{n:.6}")
                    }
                    _ => {
                        budget.ancestors.pop();
                        return Err(error("table mutation keys must be strings or numbers"));
                    }
                };
                match mutation_inner(lua, registry, &item, depth + 1, budget) {
                    Ok(child) => {
                        object.insert(text, child);
                    }
                    Err(e) => {
                        budget.ancestors.pop();
                        return Err(e);
                    }
                }
            }
            budget.ancestors.pop();
            Ok(Json::Object(object))
        }
        Value::String(s) => {
            let bytes = s.as_bytes();
            budget.bytes = budget.bytes.saturating_add(bytes.len());
            if budget.bytes > MAX_CAPTURE_BYTES {
                return Err(error("mutation value exceeds 96 KiB"));
            }
            match std::str::from_utf8(&bytes) {
                Ok(text) => Ok(Json::String(text.to_owned())),
                Err(_) => Ok(single_json_object("$bytes_hex", Json::String(hex_encode(&bytes)))),
            }
        }
        Value::Buffer(buffer) => {
            let bytes = buffer.to_vec();
            budget.bytes = budget.bytes.saturating_add(bytes.len());
            if budget.bytes > MAX_CAPTURE_BYTES {
                return Err(error("mutation value exceeds 96 KiB"));
            }
            Ok(single_json_object("$buffer_hex", Json::String(hex_encode(&bytes))))
        }
        Value::Vector(v) => Ok(vector_json(v)),
        Value::Number(n) if !n.is_finite() => Ok(tagged_number(*n)),
        Value::Nil => Ok(Json::Null),
        Value::Boolean(value) => Ok(Json::Bool(*value)),
        // Luau's numeric values are doubles. The legacy rich world capture
        // calls lua_tonumber and keeps an integral value as a JSON float.
        Value::Integer(value) => Number::from_f64(*value as f64)
            .map(Json::Number)
            .ok_or_else(|| error("invalid number")),
        Value::Number(value) => Number::from_f64(*value)
            .map(Json::Number)
            .ok_or_else(|| error("invalid number")),
        Value::UserData(value) => encode_userdata(registry, value),
        other => Err(error(format!(
            "unsupported Lua value: {}",
            other.type_name()
        ))),
    }
}

struct EncodeBudget {
    items: usize,
    bytes: usize,
    max_bytes: usize,
    ancestors: Vec<*const std::ffi::c_void>,
}

fn tagged_number(n: f64) -> Json {
    let value = if n.is_nan() {
        "nan"
    } else if n.is_sign_positive() {
        "inf"
    } else {
        "-inf"
    };
    single_json_object("$number", Json::String(value.to_owned()))
}

fn exact_number_json(n: f64) -> mlua::Result<Json> {
    if !n.is_finite() {
        return Err(error("JSON cannot encode NaN or infinity"));
    }
    // Match the legacy JSON encoder: exactly representable integral doubles
    // use integer JSON tokens (7 rather than 7.0).
    const MAX_EXACT_INTEGER: f64 = 9_007_199_254_740_991.0;
    if n.fract() == 0.0 && n.abs() <= MAX_EXACT_INTEGER {
        return Ok(Json::Number(Number::from(n as i64)));
    }
    Number::from_f64(n)
        .map(Json::Number)
        .ok_or_else(|| error("invalid number"))
}

fn json_number_tagged(n: f64) -> Json {
    if n.is_finite() {
        Number::from_f64(n).map(Json::Number).unwrap_or(Json::Null)
    } else {
        tagged_number(n)
    }
}

fn vector_json(v: &Vector) -> Json {
    single_json_object(
        "$vector3",
        Json::Array(vec![
            json_number_tagged(v.x() as f64),
            json_number_tagged(v.y() as f64),
            json_number_tagged(v.z() as f64),
        ]),
    )
}

fn encode_inner(
    lua: &Lua,
    registry: Option<&CodecRegistry>,
    value: &Value,
    depth: usize,
    budget: &mut EncodeBudget,
) -> mlua::Result<Json> {
    if depth > MAX_DEPTH {
        return Err(error("JSON nesting limit exceeded"));
    }
    budget.items += 1;
    if budget.items > MAX_JSON_ITEMS {
        return Err(error("JSON item limit exceeded"));
    }
    match value {
        Value::Nil => Ok(Json::Null),
        Value::Boolean(b) => Ok(Json::Bool(*b)),
        Value::Integer(i) => Ok(Json::Number(Number::from(*i))),
        Value::Number(n) if n.is_finite() => exact_number_json(*n),
        Value::Number(n) => Ok(tagged_number(*n)),
        Value::Vector(v) => Ok(vector_json(v)),
        Value::String(s) => {
            let bytes = s.as_bytes();
            budget.bytes = budget.bytes.saturating_add(bytes.len());
            if budget.bytes > budget.max_bytes {
                return Err(error("encoded value exceeds its byte limit"));
            }
            match std::str::from_utf8(&bytes) {
                Ok(text) => Ok(Json::String(text.to_owned())),
                Err(_) => Ok(single_json_object("$bytes_hex", Json::String(hex_encode(&bytes)))),
            }
        }
        Value::Buffer(buffer) => {
            let bytes = buffer.to_vec();
            budget.bytes = budget.bytes.saturating_add(bytes.len());
            if budget.bytes > budget.max_bytes {
                return Err(error("encoded value exceeds its byte limit"));
            }
            Ok(single_json_object("$buffer_hex", Json::String(hex_encode(&bytes))))
        }
        Value::Table(table) => encode_table(lua, registry, table, depth, budget),
        Value::UserData(userdata) => encode_userdata(registry, userdata),
        other => Err(error(format!(
            "unsupported Lua value: {}",
            other.type_name()
        ))),
    }
}

fn encode_userdata(
    registry: Option<&CodecRegistry>,
    userdata: &AnyUserData,
) -> mlua::Result<Json> {
    if let Some(reg) = registry {
        for codec in &reg.encoders {
            if let Some(value) = (codec.encode)(userdata)
                .map_err(|e| error(format!("{} codec: {e}", codec.type_name)))?
            {
                return Ok(value);
            }
        }
    }
    Err(error(format!(
        "unsupported Lua userdata: {}",
        userdata.type_name()?.to_string_lossy()
    )))
}

#[inline]
fn positive_array_index(key: &Value) -> mlua::Result<usize> {
    match key {
        Value::Integer(i) if *i > 0 => Ok(*i as usize),
        Value::Number(n)
            if n.is_finite() && *n > 0.0 && n.fract() == 0.0 && *n <= usize::MAX as f64 =>
        {
            Ok(*n as usize)
        }
        _ => Err(error("JSON array indices must be positive integers")),
    }
}

fn encode_table(
    lua: &Lua,
    registry: Option<&CodecRegistry>,
    table: &Table,
    depth: usize,
    budget: &mut EncodeBudget,
) -> mlua::Result<Json> {
    enum TableMode {
        Empty,
        DenseArray(Vec<Value>),
        SparseArray(Vec<(usize, Value)>),
        Object(Map<String, Json>),
    }

    let ptr = table.to_pointer();
    if budget.ancestors.contains(&ptr) {
        return Err(error("JSON cannot encode cyclic tables"));
    }
    budget.ancestors.push(ptr);

    let raw_len = table.raw_len();
    if raw_len > MAX_JSON_ITEMS {
        budget.ancestors.pop();
        return Err(error("table item limit exceeded"));
    }

    let mut mode = TableMode::Empty;
    let mut seen = 0usize;

    for pair in table.pairs::<Value, Value>() {
        let (key, val) = match pair {
            Ok(kv) => kv,
            Err(e) => {
                budget.ancestors.pop();
                return Err(e);
            }
        };
        if seen >= MAX_JSON_ITEMS {
            budget.ancestors.pop();
            return Err(error("table item limit exceeded"));
        }
        seen += 1;

        match (&mut mode, key) {
            (TableMode::Empty, k @ (Value::Integer(_) | Value::Number(_))) => {
                let idx = match positive_array_index(&k) {
                    Ok(i) => i,
                    Err(e) => {
                        budget.ancestors.pop();
                        return Err(e);
                    }
                };
                if idx == 1 {
                    let mut items = Vec::with_capacity(raw_len.min(MAX_ITEMS).max(1));
                    items.push(val);
                    mode = TableMode::DenseArray(items);
                } else {
                    let mut items = Vec::with_capacity(raw_len.min(MAX_ITEMS).max(1));
                    items.push((idx, val));
                    mode = TableMode::SparseArray(items);
                }
            }
            (TableMode::DenseArray(items), k @ (Value::Integer(_) | Value::Number(_))) => {
                let idx = match positive_array_index(&k) {
                    Ok(i) => i,
                    Err(e) => {
                        budget.ancestors.pop();
                        return Err(e);
                    }
                };
                if idx == items.len() + 1 {
                    items.push(val);
                } else {
                    let mut sparse: Vec<(usize, Value)> = std::mem::take(items)
                        .into_iter()
                        .enumerate()
                        .map(|(i, v)| (i + 1, v))
                        .collect();
                    sparse.push((idx, val));
                    mode = TableMode::SparseArray(sparse);
                }
            }
            (TableMode::SparseArray(sparse), k @ (Value::Integer(_) | Value::Number(_))) => {
                let idx = match positive_array_index(&k) {
                    Ok(i) => i,
                    Err(e) => {
                        budget.ancestors.pop();
                        return Err(e);
                    }
                };
                sparse.push((idx, val));
            }
            (TableMode::Empty, Value::String(s)) => {
                let text = match s.to_str() {
                    Ok(t) => t.to_owned(),
                    Err(e) => {
                        budget.ancestors.pop();
                        return Err(e);
                    }
                };
                budget.bytes = budget.bytes.saturating_add(text.len());
                if budget.bytes > budget.max_bytes {
                    budget.ancestors.pop();
                    return Err(error("encoded value exceeds its byte limit"));
                }
                let encoded = match encode_inner(lua, registry, &val, depth + 1, budget) {
                    Ok(v) => v,
                    Err(e) => {
                        budget.ancestors.pop();
                        return Err(e);
                    }
                };
                let mut object = Map::new();
                object.insert(text, encoded);
                mode = TableMode::Object(object);
            }
            (TableMode::Object(object), Value::String(s)) => {
                let text = match s.to_str() {
                    Ok(t) => t.to_owned(),
                    Err(e) => {
                        budget.ancestors.pop();
                        return Err(e);
                    }
                };
                budget.bytes = budget.bytes.saturating_add(text.len());
                if budget.bytes > budget.max_bytes {
                    budget.ancestors.pop();
                    return Err(error("encoded value exceeds its byte limit"));
                }
                let encoded = match encode_inner(lua, registry, &val, depth + 1, budget) {
                    Ok(v) => v,
                    Err(e) => {
                        budget.ancestors.pop();
                        return Err(e);
                    }
                };
                object.insert(text, encoded);
            }
            _ => {
                budget.ancestors.pop();
                return Err(error(
                    "JSON table keys must be all positive integers or all strings",
                ));
            }
        }
    }

    let result = match mode {
        TableMode::Empty => Json::Array(Vec::new()),
        TableMode::DenseArray(items) => {
            let mut values = Vec::with_capacity(items.len());
            for item in &items {
                match encode_inner(lua, registry, item, depth + 1, budget) {
                    Ok(v) => values.push(v),
                    Err(e) => {
                        budget.ancestors.pop();
                        return Err(e);
                    }
                }
            }
            Json::Array(values)
        }
        TableMode::SparseArray(mut sparse) => {
            sparse.sort_unstable_by_key(|(idx, _)| *idx);
            if sparse.iter().enumerate().any(|(i, (idx, _))| *idx != i + 1) {
                budget.ancestors.pop();
                return Err(error("JSON array has a hole"));
            }
            let mut values = Vec::with_capacity(sparse.len());
            for (_, item) in &sparse {
                match encode_inner(lua, registry, item, depth + 1, budget) {
                    Ok(v) => values.push(v),
                    Err(e) => {
                        budget.ancestors.pop();
                        return Err(e);
                    }
                }
            }
            Json::Array(values)
        }
        TableMode::Object(object) => Json::Object(object),
    };
    budget.ancestors.pop();
    Ok(result)
}

fn hex_encode(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = vec![0u8; bytes.len() * 2];
    for (pair, &byte) in out.chunks_exact_mut(2).zip(bytes) {
        pair[0] = HEX[(byte >> 4) as usize];
        pair[1] = HEX[(byte & 0x0f) as usize];
    }
    String::from_utf8(out).expect("hex digits are ASCII")
}

/// Rich persistent output capture. It intentionally preserves typed values and
/// binary strings, unlike the strict standalone-result serializer below.
pub fn result_json(lua: &Lua, value: &Value) -> mlua::Result<Json> {
    to_json(lua, value)
}

/// Serializer for the legacy standalone host's small primitive-only results.
pub fn strict_result_json(value: &Value) -> mlua::Result<Json> {
    match value {
        Value::Nil => Ok(Json::Null),
        Value::Boolean(b) => Ok(Json::Bool(*b)),
        Value::Integer(i) => Ok(Json::Number(Number::from(*i))),
        Value::Number(n) if n.is_finite() => exact_number_json(*n),
        Value::Number(_) => Err(error("JSON cannot encode NaN or infinity")),
        Value::String(s) => {
            let bytes = s.as_bytes();
            if bytes.len() > 256 * 1024 {
                return Err(error("result string exceeds 256 KiB"));
            }
            match std::str::from_utf8(&bytes) {
                Ok(text) => Ok(Json::String(text.to_owned())),
                // The original standalone host escapes non-UTF8 bytes as
                // individual U+00XX code points before writing JSON.
                Err(_) => Ok(Json::String(
                    bytes.iter().map(|byte| char::from(*byte)).collect(),
                )),
            }
        }
        other => Err(error(format!(
            "standalone results must be primitive values, got {}",
            other.type_name()
        ))),
    }
}

#[cfg(test)]
#[path = "values_tests.rs"]
mod tests;

fn single_json_object(key: &str, value: Json) -> Json {
    let mut map = Map::with_capacity(1);
    map.insert(key.to_owned(), value);
    Json::Object(map)
}

fn json_u32_field(value: &Json, what: &str) -> mlua::Result<u32> {
    if let Some(u) = value.as_u64() {
        return u32::try_from(u).map_err(|_| error(format!("{what} out of u32 range")));
    }
    if let Some(i) = value.as_i64() {
        return u32::try_from(i).map_err(|_| error(format!("{what} out of u32 range")));
    }
    if let Some(f) = value
        .as_f64()
        .filter(|f| f.is_finite() && f.fract() == 0.0 && *f >= 0.0 && *f <= f64::from(u32::MAX))
    {
        return Ok(f as u32);
    }
    Err(error(format!("invalid {what}")))
}

fn decode_unique_id(lua: &Lua, body: &Json) -> mlua::Result<Value> {
    let Some(obj) = body.as_object().filter(|m| m.len() == 3) else {
        return Err(error("$unique_id requires index, time, and random fields"));
    };
    let mut index_opt = None;
    let mut time_opt = None;
    let mut rand_opt = None;
    for (k, v) in obj {
        match k.as_str() {
            "index" => index_opt = Some(json_u32_field(v, "$unique_id index")?),
            "time" => time_opt = Some(json_u32_field(v, "$unique_id time")?),
            "random" => rand_opt = Some(v),
            _ => return Err(error("$unique_id requires index, time, and random fields")),
        }
    }
    let index = index_opt.ok_or_else(|| error("missing $unique_id index"))?;
    let time = time_opt.ok_or_else(|| error("missing $unique_id time"))?;
    let rand_json = rand_opt.ok_or_else(|| error("missing $unique_id random"))?;
    let random = if let Some(i) = rand_json.as_i64() {
        Value::Integer(i)
    } else if let Some(u) = rand_json.as_u64() {
        if u <= i64::MAX as u64 {
            Value::Integer(u as i64)
        } else {
            Value::Number(u as f64)
        }
    } else if let Some(f) = rand_json
        .as_f64()
        .filter(|f| f.is_finite() && f.fract() == 0.0)
    {
        if f >= i64::MIN as f64 && f < 9_223_372_036_854_775_808.0 {
            Value::Integer(f as i64)
        } else {
            Value::Number(f)
        }
    } else {
        return Err(error("invalid $unique_id random"));
    };
    let table = lua.create_table_with_capacity(0, 3)?;
    table.raw_set("index", Value::Integer(i64::from(index)))?;
    table.raw_set("time", Value::Integer(i64::from(time)))?;
    table.raw_set("random", random)?;
    table.set_readonly(true);
    Ok(Value::Table(table))
}

fn normalize_direction_mask(body: &Json, is_axes: bool, tag: &str) -> mlua::Result<Option<Json>> {
    let max_mask: u64 = if is_axes { 0x07 } else { 0x3f };
    match body {
        Json::Number(n) => {
            if let Some(u) = n.as_u64() {
                if u <= max_mask {
                    return Ok(None);
                }
                return Err(error(format!("{tag} bitmask out of range")));
            }
            if let Some(i) = n.as_i64() {
                if i >= 0 && (i as u64) <= max_mask {
                    return Ok(Some(single_json_object(
                        tag,
                        Json::Number(Number::from(i as u64)),
                    )));
                }
                return Err(error(format!("{tag} bitmask out of range")));
            }
            if let Some(f) = n.as_f64() {
                if f.is_finite() && f.fract() == 0.0 && f >= 0.0 && f <= max_mask as f64 {
                    return Ok(Some(single_json_object(
                        tag,
                        Json::Number(Number::from(f as u64)),
                    )));
                }
            }
            Err(error(format!("invalid {tag} bitmask")))
        }
        Json::Array(items) => {
            let expected = if is_axes { 3 } else { 6 };
            if items.len() != expected {
                return Err(error(format!("{tag} boolean array requires {expected} items")));
            }
            let mut bits = 0u64;
            for (idx, item) in items.iter().enumerate() {
                let flag = item
                    .as_bool()
                    .ok_or_else(|| error(format!("{tag} array item must be boolean")))?;
                if flag {
                    bits |= 1u64 << idx;
                }
            }
            Ok(Some(single_json_object(tag, Json::Number(Number::from(bits)))))
        }
        Json::Object(map) => {
            let mut bits = 0u64;
            for (k, v) in map {
                let flag = v
                    .as_bool()
                    .ok_or_else(|| error(format!("{tag} field must be boolean")))?;
                let bit = if is_axes {
                    match k.as_str() {
                        "X" | "x" => 0u8,
                        "Y" | "y" => 1u8,
                        "Z" | "z" => 2u8,
                        _ => return Err(error(format!("unknown {tag} axis {k}"))),
                    }
                } else {
                    match k.as_str() {
                        "Right" | "right" => 0u8,
                        "Top" | "top" => 1u8,
                        "Back" | "back" => 2u8,
                        "Left" | "left" => 3u8,
                        "Bottom" | "bottom" => 4u8,
                        "Front" | "front" => 5u8,
                        _ => return Err(error(format!("unknown {tag} face {k}"))),
                    }
                };
                if flag {
                    bits |= 1u64 << bit;
                }
            }
            Ok(Some(single_json_object(tag, Json::Number(Number::from(bits)))))
        }
        _ => Err(error(format!("invalid {tag} payload"))),
    }
}

fn normalize_font_payload(body: &Json) -> mlua::Result<Option<Json>> {
    let Some(obj) = body.as_object() else {
        return Ok(None);
    };
    let mut family_raw = None;
    let mut weight_raw = None;
    let mut style_raw = None;
    let mut has_cached = false;
    for (k, v) in obj {
        match k.as_str() {
            "family" => family_raw = Some(v),
            "weight" => weight_raw = Some(v),
            "style" => style_raw = Some(v),
            "cached_face_id" => {
                has_cached = true;
                match v {
                    Json::Null => {}
                    Json::String(s) if s.len() <= 1024 * 1024 => {}
                    other => {
                        if let Some(hex_str) =
                            single_tagged_field(other, "$bytes_hex").and_then(Json::as_str)
                        {
                            validate_hex(hex_str, 1024 * 1024)?;
                        } else {
                            return Err(error("invalid $font cached_face_id"));
                        }
                    }
                }
            }
            _ => return Err(error(format!("unknown $font field {k}"))),
        }
    }

    let family_val = family_raw.ok_or_else(|| error("invalid Font family"))?;
    let (family_str, family_converted): (Cow<'_, str>, bool) = if let Some(s) = family_val.as_str()
    {
        (Cow::Borrowed(s), false)
    } else if let Some(hex_str) =
        single_tagged_field(family_val, "$bytes_hex").and_then(Json::as_str)
    {
        let raw = decode_hex(hex_str, 4096)?;
        let text = String::from_utf8(raw).map_err(|_| error("invalid Font family"))?;
        (Cow::Owned(text), true)
    } else {
        return Err(error("invalid Font family"));
    };

    let weight_val = weight_raw.ok_or_else(|| error("invalid Font weight"))?;
    let (weight_i64, weight_converted) = if let Some(i) = weight_val.as_i64() {
        if i == 0 {
            (400, true)
        } else {
            (i, false)
        }
    } else if let Some(f) = weight_val
        .as_f64()
        .filter(|f| f.is_finite() && f.fract() == 0.0)
    {
        let i = f as i64;
        (if i == 0 { 400 } else { i }, true)
    } else if let Some(s) = weight_val.as_str() {
        let w = match s {
            "Thin" => 100,
            "ExtraLight" => 200,
            "Light" => 300,
            "Regular" => 400,
            "Medium" => 500,
            "SemiBold" => 600,
            "Bold" => 700,
            "ExtraBold" => 800,
            "Heavy" => 900,
            _ => return Err(error("invalid Font weight")),
        };
        (w, true)
    } else if let Some(enum_obj) =
        single_tagged_field(weight_val, "$enum").and_then(Json::as_object)
    {
        if enum_obj.get("type").and_then(Json::as_str) != Some("FontWeight") {
            return Err(error("invalid Font weight"));
        }
        let w = enum_obj
            .get("value")
            .and_then(Json::as_i64)
            .ok_or_else(|| error("invalid Font weight"))?;
        (w, true)
    } else {
        return Err(error("invalid Font weight"));
    };

    let style_val = style_raw.ok_or_else(|| error("invalid Font style"))?;
    let (style_i64, style_converted) = if let Some(i) = style_val.as_i64() {
        (i, false)
    } else if let Some(f) = style_val
        .as_f64()
        .filter(|f| f.is_finite() && f.fract() == 0.0)
    {
        (f as i64, true)
    } else if let Some(s) = style_val.as_str() {
        let st = match s {
            "Normal" => 0,
            "Italic" => 1,
            _ => return Err(error("invalid Font style")),
        };
        (st, true)
    } else if let Some(enum_obj) =
        single_tagged_field(style_val, "$enum").and_then(Json::as_object)
    {
        if enum_obj.get("type").and_then(Json::as_str) != Some("FontStyle") {
            return Err(error("invalid Font style"));
        }
        let st = enum_obj
            .get("value")
            .and_then(Json::as_i64)
            .ok_or_else(|| error("invalid Font style"))?;
        (st, true)
    } else {
        return Err(error("invalid Font style"));
    };

    if !family_converted && !weight_converted && !style_converted && !has_cached {
        return Ok(None);
    }
    let mut inner = Map::new();
    inner.insert("family".to_owned(), Json::String(family_str.into_owned()));
    inner.insert("weight".to_owned(), Json::Number(Number::from(weight_i64)));
    inner.insert("style".to_owned(), Json::Number(Number::from(style_i64)));
    Ok(Some(single_json_object("$font", Json::Object(inner))))
}

fn normalize_wire_codec_input(key: &str, body: &Json) -> mlua::Result<Option<Json>> {
    match key {
        "$faces" => normalize_direction_mask(body, false, "$faces"),
        "$axes" => normalize_direction_mask(body, true, "$axes"),
        "$rect" => {
            let Some([p0, p1]) = body.as_array().map(Vec::as_slice) else {
                return Ok(None);
            };
            let is_v2_obj = |v: &Json| single_tagged_field(v, "$vector2").is_some();
            if is_v2_obj(p0) && is_v2_obj(p1) {
                return Ok(None);
            }
            let wrap = |v: &Json| {
                if is_v2_obj(v) {
                    v.clone()
                } else if v.as_array().is_some_and(|a| a.len() == 2) {
                    single_json_object("$vector2", v.clone())
                } else {
                    v.clone()
                }
            };
            Ok(Some(single_json_object(
                "$rect",
                Json::Array(vec![wrap(p0), wrap(p1)]),
            )))
        }
        "$ray" | "$region3" => {
            let Some([a0, a1]) = body.as_array().map(Vec::as_slice) else {
                return Ok(None);
            };
            let v0 = single_tagged_field(a0, "$vector3");
            let v1 = single_tagged_field(a1, "$vector3");
            if v0.is_none() && v1.is_none() {
                return Ok(None);
            }
            Ok(Some(single_json_object(
                key,
                Json::Array(vec![v0.unwrap_or(a0).clone(), v1.unwrap_or(a1).clone()]),
            )))
        }
        "$font" => normalize_font_payload(body),
        "$path_waypoint" => normalize_path_waypoint_payload(body),
        "$tween_info" => normalize_tween_info_payload(body),
        "$color_keypoint" => normalize_color_keypoint_payload(body),
        "$udim2" => normalize_udim2_payload(body),
        "$physical_properties" => normalize_physical_properties_payload(body),
        "$content" => normalize_content_payload(body),
        _ => Ok(None),
    }
}

fn json_i64_exact(value: &Json, what: &str) -> mlua::Result<i64> {
    if let Some(i) = value.as_i64() {
        return Ok(i);
    }
    if let Some(u) = value.as_u64() {
        return i64::try_from(u).map_err(|_| error(format!("{what} out of range")));
    }
    if let Some(f) = value
        .as_f64()
        .filter(|f| f.is_finite() && f.fract() == 0.0)
    {
        if f >= i64::MIN as f64 && f < 9_223_372_036_854_775_808.0 {
            return Ok(f as i64);
        }
    }
    Err(error(format!("invalid {what}")))
}

fn normalize_path_waypoint_payload(body: &Json) -> mlua::Result<Option<Json>> {
    let Some(obj) = body.as_object() else {
        return Ok(None);
    };
    let mut pos_raw = None;
    let mut action_raw = None;
    let mut label_raw = None;
    let mut label_hex_raw = None;
    for (k, v) in obj {
        match k.as_str() {
            "position" => pos_raw = Some(v),
            "action" => action_raw = Some(v),
            "label" => label_raw = Some(v),
            "label_hex" => label_hex_raw = Some(v),
            _ => return Err(error(format!("unknown $path_waypoint field {k}"))),
        }
    }
    if obj.len() == 3
        && label_hex_raw.is_some()
        && pos_raw.is_some_and(Json::is_array)
        && action_raw.is_some_and(Json::is_i64)
    {
        return Ok(None);
    }
    let pos_val = pos_raw.ok_or_else(|| error("missing $path_waypoint position"))?;
    let pos_arr = single_tagged_field(pos_val, "$vector3")
        .unwrap_or(pos_val)
        .as_array()
        .filter(|a| a.len() == 3)
        .ok_or_else(|| error("invalid $path_waypoint position"))?;
    for comp in pos_arr {
        let _ = json_number(comp)?;
    }

    let action_val = action_raw.ok_or_else(|| error("missing $path_waypoint action"))?;
    let action_i64 = if let Ok(i) = json_i64_exact(action_val, "PathWaypoint action") {
        i
    } else if let Some(s) = action_val.as_str() {
        match s {
            "Walk" => 0,
            "Jump" => 1,
            "Custom" => 2,
            _ => return Err(error("invalid PathWaypoint action")),
        }
    } else if let Some(enum_obj) =
        single_tagged_field(action_val, "$enum").and_then(Json::as_object)
    {
        if enum_obj.get("type").and_then(Json::as_str) != Some("PathWaypointAction") {
            return Err(error("invalid PathWaypoint action"));
        }
        json_i64_exact(
            enum_obj
                .get("value")
                .ok_or_else(|| error("invalid PathWaypoint action"))?,
            "PathWaypoint action",
        )?
    } else {
        return Err(error("invalid PathWaypoint action"));
    };
    if !(0..=2).contains(&action_i64) {
        return Err(error("invalid PathWaypoint action"));
    }

    let label_hex = if let Some(hex_val) = label_hex_raw {
        let hex_str = hex_val
            .as_str()
            .ok_or_else(|| error("invalid PathWaypoint label_hex"))?;
        validate_hex(hex_str, 65_536)?;
        if hex_str.bytes().any(|b| b.is_ascii_uppercase()) {
            hex_str.to_ascii_lowercase()
        } else {
            hex_str.to_owned()
        }
    } else {
        match label_raw {
            None | Some(Json::Null) => String::new(),
            Some(Json::String(s)) => {
                if s.len() > 65_536 {
                    return Err(error("PathWaypoint label exceeds limit"));
                }
                hex_encode(s.as_bytes())
            }
            Some(other) => {
                if let Some(hex_str) =
                    single_tagged_field(other, "$bytes_hex").and_then(Json::as_str)
                {
                    validate_hex(hex_str, 65_536)?;
                    if hex_str.bytes().any(|b| b.is_ascii_uppercase()) {
                        hex_str.to_ascii_lowercase()
                    } else {
                        hex_str.to_owned()
                    }
                } else {
                    return Err(error("invalid PathWaypoint label"));
                }
            }
        }
    };

    let mut inner = Map::new();
    inner.insert("position".to_owned(), Json::Array(pos_arr.clone()));
    inner.insert("action".to_owned(), Json::Number(Number::from(action_i64)));
    inner.insert("label_hex".to_owned(), Json::String(label_hex));
    Ok(Some(single_json_object("$path_waypoint", Json::Object(inner))))
}

fn normalize_tween_info_payload(body: &Json) -> mlua::Result<Option<Json>> {
    if let Some(arr) = body.as_array() {
        let Some([t, st, dir, rep, rev, del]) = arr.as_slice().get(..6) else {
            return Ok(None);
        };
        if arr.len() != 6 {
            return Ok(None);
        }
        if let (Some(s), Some(_), Some(_)) = (st.as_i64(), dir.as_i64(), rep.as_i64()) {
            if !(11..=12).contains(&s) {
                return Ok(None);
            }
        }
        let style = json_i64_exact(st, "TweenInfo easing_style")?;
        if !(0..=12).contains(&style) {
            return Err(error("invalid TweenInfo style"));
        }
        let direction = json_i64_exact(dir, "TweenInfo easing_direction")?;
        let repeats = json_i64_exact(rep, "TweenInfo repeat_count")?;
        return Ok(Some(single_json_object(
            "$tween_info",
            Json::Array(vec![
                t.clone(),
                Json::Number(Number::from(style.min(10))),
                Json::Number(Number::from(direction)),
                Json::Number(Number::from(repeats)),
                rev.clone(),
                del.clone(),
            ]),
        )));
    }
    let Some(obj) = body.as_object() else {
        return Ok(None);
    };
    let mut time_raw = None;
    let mut delay_time_raw = None;
    let mut delay_fallback = None;
    let mut repeat_count_raw = None;
    let mut repeats_fallback = None;
    let mut easing_style_raw = None;
    let mut style_fallback = None;
    let mut easing_dir_raw = None;
    let mut dir_fallback = None;
    let mut reverses_raw = None;
    let mut params_raw = None;
    let mut curve_raw = None;
    let mut curve_mode_raw = None;

    for (k, v) in obj {
        match k.as_str() {
            "time" => time_raw = Some(v),
            "delay_time" => delay_time_raw = Some(v),
            "delay" => delay_fallback = Some(v),
            "repeat_count" => repeat_count_raw = Some(v),
            "repeats" => repeats_fallback = Some(v),
            "easing_style" => easing_style_raw = Some(v),
            "style" => style_fallback = Some(v),
            "easing_direction" => easing_dir_raw = Some(v),
            "direction" => dir_fallback = Some(v),
            "reverses" => reverses_raw = Some(v),
            "params" => params_raw = Some(v),
            "curve" => curve_raw = Some(v),
            "curve_mode" => curve_mode_raw = Some(v),
            _ => return Err(error(format!("unknown $tween_info field {k}"))),
        }
    }

    let time_val = time_raw.ok_or_else(|| error("missing $tween_info time"))?;
    let time = json_number(time_val)?;
    let delay_val = delay_time_raw
        .or(delay_fallback)
        .ok_or_else(|| error("missing $tween_info delay_time"))?;
    let delay = json_number(delay_val)?;
    if !time.is_finite() || time < 0.0 || !delay.is_finite() || delay < 0.0 {
        return Err(error("invalid TweenInfo time or delay_time"));
    }

    let repeat_val = repeat_count_raw
        .or(repeats_fallback)
        .ok_or_else(|| error("missing $tween_info repeat_count"))?;
    let repeats = json_i64_exact(repeat_val, "TweenInfo repeat_count")?;
    if repeats < i64::from(i32::MIN) || repeats > i64::from(i32::MAX) {
        return Err(error("TweenInfo repeat_count out of i32 range"));
    }

    let style_val = easing_style_raw
        .or(style_fallback)
        .ok_or_else(|| error("missing $tween_info easing_style"))?;
    let style_raw = if let Ok(i) = json_i64_exact(style_val, "TweenInfo easing_style") {
        i
    } else if let Some(s) = style_val.as_str() {
        match s {
            "Linear" => 0,
            "Sine" => 1,
            "Back" => 2,
            "Quad" => 3,
            "Quart" => 4,
            "Quint" => 5,
            "Bounce" => 6,
            "Elastic" => 7,
            "Exponential" => 8,
            "Circular" => 9,
            "Cubic" => 10,
            _ => return Err(error("invalid TweenInfo easing_style")),
        }
    } else if let Some(enum_obj) =
        single_tagged_field(style_val, "$enum").and_then(Json::as_object)
    {
        if enum_obj.get("type").and_then(Json::as_str) != Some("EasingStyle") {
            return Err(error("invalid TweenInfo easing_style"));
        }
        json_i64_exact(
            enum_obj
                .get("value")
                .ok_or_else(|| error("invalid TweenInfo easing_style"))?,
            "TweenInfo easing_style",
        )?
    } else {
        return Err(error("invalid TweenInfo easing_style"));
    };
    if !(0..=12).contains(&style_raw) {
        return Err(error("invalid TweenInfo easing_style"));
    }

    let dir_val = easing_dir_raw
        .or(dir_fallback)
        .ok_or_else(|| error("missing $tween_info easing_direction"))?;
    let direction = if let Ok(i) = json_i64_exact(dir_val, "TweenInfo easing_direction") {
        i
    } else if let Some(s) = dir_val.as_str() {
        match s {
            "In" => 0,
            "Out" => 1,
            "InOut" => 2,
            _ => return Err(error("invalid TweenInfo easing_direction")),
        }
    } else if let Some(enum_obj) = single_tagged_field(dir_val, "$enum").and_then(Json::as_object)
    {
        if enum_obj.get("type").and_then(Json::as_str) != Some("EasingDirection") {
            return Err(error("invalid TweenInfo easing_direction"));
        }
        json_i64_exact(
            enum_obj
                .get("value")
                .ok_or_else(|| error("invalid TweenInfo easing_direction"))?,
            "TweenInfo easing_direction",
        )?
    } else {
        return Err(error("invalid TweenInfo easing_direction"));
    };
    if !(0..=2).contains(&direction) {
        return Err(error("invalid TweenInfo easing_direction"));
    }

    let reverses = reverses_raw
        .and_then(Json::as_bool)
        .ok_or_else(|| error("missing or invalid $tween_info reverses"))?;

    if let Some(params) = params_raw {
        let arr = params
            .as_array()
            .filter(|a| matches!(a.len(), 2 | 4))
            .ok_or_else(|| error("invalid $tween_info params"))?;
        for v in arr {
            if !json_number(v)?.is_finite() {
                return Err(error("non-finite $tween_info params"));
            }
        }
    }
    if let Some(curve) = curve_raw {
        let pts = curve
            .as_array()
            .filter(|a| a.len() <= 255)
            .ok_or_else(|| error("invalid $tween_info curve"))?;
        for pt in pts {
            let Some([px, py]) = pt.as_array().map(Vec::as_slice) else {
                return Err(error("invalid $tween_info curve point"));
            };
            if !json_number(px)?.is_finite() || !json_number(py)?.is_finite() {
                return Err(error("non-finite $tween_info curve point"));
            }
        }
    }
    if let Some(mode) = curve_mode_raw {
        let m = json_i64_exact(mode, "TweenInfo curve_mode")?;
        if !(0..=255).contains(&m) {
            return Err(error("invalid $tween_info curve_mode"));
        }
    }

    Ok(Some(single_json_object(
        "$tween_info",
        Json::Array(vec![
            json_number_tagged(time),
            Json::Number(Number::from(style_raw.min(10))),
            Json::Number(Number::from(direction)),
            Json::Number(Number::from(repeats)),
            Json::Bool(reverses),
            json_number_tagged(delay),
        ]),
    )))
}

fn normalize_color_keypoint_payload(body: &Json) -> mlua::Result<Option<Json>> {
    let Some(arr) = body.as_array() else {
        return Ok(None);
    };
    match arr.as_slice() {
        [t, c] if c.is_array() => Ok(Some(single_json_object(
            "$color_keypoint",
            Json::Array(vec![t.clone(), single_json_object("$color3", c.clone())]),
        ))),
        [t, r, g, b, env_json] => {
            let env = json_number(env_json)?;
            if !env.is_finite() {
                return Err(error("non-finite ColorSequenceKeypoint envelope"));
            }
            Ok(Some(single_json_object(
                "$color_keypoint",
                Json::Array(vec![
                    t.clone(),
                    single_json_object(
                        "$color3",
                        Json::Array(vec![r.clone(), g.clone(), b.clone()]),
                    ),
                ]),
            )))
        }
        _ => Ok(None),
    }
}

fn normalize_udim2_payload(body: &Json) -> mlua::Result<Option<Json>> {
    let Some([p0, p1]) = body.as_array().map(Vec::as_slice) else {
        return Ok(None);
    };
    let is_udim_obj = |v: &Json| single_tagged_field(v, "$udim").is_some();
    if is_udim_obj(p0) && is_udim_obj(p1) {
        return Ok(None);
    }
    let wrap = |v: &Json| {
        if is_udim_obj(v) {
            v.clone()
        } else if v.as_array().is_some_and(|a| a.len() == 2) {
            single_json_object("$udim", v.clone())
        } else {
            v.clone()
        }
    };
    Ok(Some(single_json_object(
        "$udim2",
        Json::Array(vec![wrap(p0), wrap(p1)]),
    )))
}

fn normalize_physical_properties_payload(body: &Json) -> mlua::Result<Option<Json>> {
    if let Some(arr) = body.as_array() {
        if let [d, f, e] = arr.as_slice() {
            let one = || Json::Number(Number::from_f64(1.0).unwrap());
            return Ok(Some(single_json_object(
                "$physical_properties",
                Json::Array(vec![d.clone(), f.clone(), e.clone(), one(), one()]),
            )));
        }
        return Ok(None);
    }
    let Some(obj) = body.as_object() else {
        return Ok(None);
    };
    let mut d_raw = None;
    let mut f_raw = None;
    let mut e_raw = None;
    let mut fw_raw = None;
    let mut ew_raw = None;
    let mut ac_raw = None;
    for (k, v) in obj {
        match k.as_str() {
            "density" => d_raw = Some(v),
            "friction" => f_raw = Some(v),
            "elasticity" => e_raw = Some(v),
            "friction_weight" => fw_raw = Some(v),
            "elasticity_weight" => ew_raw = Some(v),
            "acoustic_absorption" => ac_raw = Some(v),
            _ => return Err(error(format!("unknown $physical_properties field {k}"))),
        }
    }
    let d = d_raw.ok_or_else(|| error("missing PhysicalProperties density"))?;
    let f = f_raw.ok_or_else(|| error("missing PhysicalProperties friction"))?;
    let e = e_raw.ok_or_else(|| error("missing PhysicalProperties elasticity"))?;
    let one = || Json::Number(Number::from_f64(1.0).unwrap());
    let fw = fw_raw.cloned().unwrap_or_else(one);
    let ew = ew_raw.cloned().unwrap_or_else(one);
    let items = if let Some(ac) = ac_raw {
        vec![d.clone(), f.clone(), e.clone(), fw, ew, ac.clone()]
    } else {
        vec![d.clone(), f.clone(), e.clone(), fw, ew]
    };
    Ok(Some(single_json_object(
        "$physical_properties",
        Json::Array(items),
    )))
}

fn normalize_content_payload(body: &Json) -> mlua::Result<Option<Json>> {
    let Some(obj) = body.as_object() else {
        return Ok(None);
    };
    if obj.len() != 2 {
        return Ok(None);
    }
    let Some(kind) = obj
        .get("source_type")
        .and_then(|v| json_i64_exact(v, "Content source_type").ok())
    else {
        return Ok(None);
    };
    match kind {
        1 => {
            let Some(uri_val) = obj.get("uri") else {
                return Ok(None);
            };
            let uri_hex = match uri_val {
                Json::String(s) => hex_encode(s.as_bytes()),
                other => {
                    if let Some(h) =
                        single_tagged_field(other, "$bytes_hex").and_then(Json::as_str)
                    {
                        validate_hex(h, MAX_BUFFER_BYTES)?;
                        if h.bytes().any(|b| b.is_ascii_uppercase()) {
                            h.to_ascii_lowercase()
                        } else {
                            h.to_owned()
                        }
                    } else {
                        return Err(error("invalid Content uri"));
                    }
                }
            };
            let mut inner = Map::new();
            inner.insert("source_type".to_owned(), Json::Number(Number::from(1)));
            inner.insert("uri_hex".to_owned(), Json::String(uri_hex));
            Ok(Some(single_json_object("$content", Json::Object(inner))))
        }
        2 => {
            let Some(object_val) = obj.get("object") else {
                return Ok(None);
            };
            let id = match object_val {
                Json::String(s) => s.clone(),
                other => single_tagged_field(other, "$ref")
                    .and_then(Json::as_str)
                    .ok_or_else(|| error("invalid Content object ref"))?
                    .to_owned(),
            };
            let mut inner = Map::new();
            inner.insert("source_type".to_owned(), Json::Number(Number::from(2)));
            inner.insert("object_id".to_owned(), Json::String(id));
            Ok(Some(single_json_object("$content", Json::Object(inner))))
        }
        _ => Ok(None),
    }
}

fn decode_udim3_table(
    lua: &Lua,
    registry: Option<&CodecRegistry>,
    body: &Json,
    depth: usize,
    budget: &mut DecodeBudget,
) -> mlua::Result<Value> {
    let Some([p0, p1, p2]) = body.as_array().map(Vec::as_slice) else {
        return Err(error("$udim3 requires three UDim components"));
    };
    let table = lua.create_table_with_capacity(0, 3)?;
    for (axis, item) in [("X", p0), ("Y", p1), ("Z", p2)] {
        if single_tagged_field(item, "$udim").is_some() {
            table.raw_set(axis, decode_inner(lua, registry, item, depth + 1, budget)?)?;
        } else if item.as_array().is_some_and(|a| a.len() == 2) {
            let wrapped = single_json_object("$udim", item.clone());
            table.raw_set(
                axis,
                decode_inner(lua, registry, &wrapped, depth + 1, budget)?,
            )?;
        } else {
            return Err(error("invalid $udim3 component"));
        }
    }
    table.set_readonly(true);
    Ok(Value::Table(table))
}

fn decode_facs_table(
    lua: &Lua,
    body: &Json,
    budget: &mut DecodeBudget,
) -> mlua::Result<Value> {
    let Some(obj) = body.as_object().filter(|m| m.len() == 3) else {
        return Err(error("$facs requires flags, words, and data"));
    };
    let mut flags_opt = None;
    let mut words_opt = None;
    let mut data_opt = None;
    for (k, v) in obj {
        match k.as_str() {
            "flags" => flags_opt = Some(v),
            "words" => words_opt = Some(v),
            "data" => data_opt = Some(v),
            _ => return Err(error("$facs requires flags, words, and data")),
        }
    }
    let flags = json_i64_exact(
        flags_opt.ok_or_else(|| error("missing $facs flags"))?,
        "$facs flags",
    )?;
    if !(0..=7).contains(&flags) {
        return Err(error("$facs flags out of range"));
    }
    let words_arr = words_opt
        .and_then(Json::as_array)
        .filter(|a| a.len() == 3)
        .ok_or_else(|| error("invalid $facs words"))?;
    let words_tbl = lua.create_table_with_capacity(3, 0)?;
    for (i, w) in words_arr.iter().enumerate() {
        let val = json_i64_exact(w, "$facs word")?;
        if !(0..=65_535).contains(&val) {
            return Err(error("$facs word out of u16 range"));
        }
        words_tbl.raw_set((i + 1) as i64, Value::Integer(val))?;
    }
    words_tbl.set_readonly(true);
    let data_hex = data_opt
        .and_then(Json::as_str)
        .ok_or_else(|| error("invalid $facs data"))?;
    let mut stack_raw = [0u8; 255];
    let raw_len = data_hex.len() / 2;
    if data_hex.len() % 2 != 0 || raw_len > 255 {
        return Err(error("invalid or oversized hex byte string"));
    }
    decode_hex_into(data_hex.as_bytes(), &mut stack_raw[..raw_len])?;
    budget.bytes = budget.bytes.saturating_add(raw_len);
    if budget.bytes > MAX_JSON_BYTES {
        return Err(error("JSON byte budget exceeded"));
    }
    let table = lua.create_table_with_capacity(0, 3)?;
    table.raw_set("flags", Value::Integer(flags))?;
    table.raw_set("words", Value::Table(words_tbl))?;
    table.raw_set("data", Value::String(lua.create_string(&stack_raw[..raw_len])?))?;
    table.set_readonly(true);
    Ok(Value::Table(table))
}

fn decode_slim_payload_table(
    lua: &Lua,
    body: &Json,
    budget: &mut DecodeBudget,
) -> mlua::Result<Value> {
    let items = body
        .as_array()
        .filter(|a| a.len() <= 127)
        .ok_or_else(|| error("$slim_payload requires a bounded entry array"))?;
    let out = lua.create_table_with_capacity(items.len(), 0)?;
    for (i, entry) in items.iter().enumerate() {
        budget.items += 1;
        if budget.items > MAX_JSON_ITEMS {
            return Err(error("JSON item limit exceeded"));
        }
        let map = entry
            .as_object()
            .filter(|m| m.len() == 3)
            .ok_or_else(|| error("invalid $slim_payload entry"))?;
        let mut pos_opt = None;
        let mut quat_opt = None;
        let mut flag_opt = None;
        for (k, v) in map {
            match k.as_str() {
                "pos" => pos_opt = Some(v),
                "quat" => quat_opt = Some(v),
                "flag" => flag_opt = Some(v),
                _ => return Err(error("invalid $slim_payload entry")),
            }
        }
        let pos = pos_opt
            .and_then(Json::as_array)
            .filter(|a| a.len() == 3)
            .ok_or_else(|| error("invalid $slim_payload pos"))?;
        let mut p = [0.0f32; 3];
        for (slot, c) in p.iter_mut().zip(pos) {
            let b = json_i64_exact(c, "$slim_payload pos byte")?;
            if !(0..=255).contains(&b) {
                return Err(error("$slim_payload pos byte out of u8 range"));
            }
            *slot = b as f32;
        }
        let quat = json_u32_field(
            quat_opt.ok_or_else(|| error("missing $slim_payload quat"))?,
            "$slim_payload quat",
        )?;
        let flag = json_i64_exact(
            flag_opt.ok_or_else(|| error("missing $slim_payload flag"))?,
            "$slim_payload flag",
        )?;
        if !(0..=255).contains(&flag) {
            return Err(error("$slim_payload flag out of u8 range"));
        }
        let row = lua.create_table_with_capacity(0, 3)?;
        row.raw_set("pos", Value::Vector(Vector::new(p[0], p[1], p[2])))?;
        row.raw_set("quat", Value::Integer(i64::from(quat)))?;
        row.raw_set("flag", Value::Integer(flag))?;
        row.set_readonly(true);
        out.raw_set((i + 1) as i64, Value::Table(row))?;
    }
    out.set_readonly(true);
    Ok(Value::Table(out))
}

#[cfg(test)]
mod wire_shape_tests {
    use super::*;
    use serde_json::json;
    use std::{cell::RefCell, rc::Rc};

    fn full_host_lua() -> (Lua, super::super::world::WorldRef) {
        let lua = Lua::new();
        super::super::enums::install(&lua).expect("enums install");
        super::super::numeric::install(&lua).expect("numeric install");
        super::super::cframe::install(&lua).expect("cframe install");
        super::super::value_types::install(&lua).expect("value_types install");
        super::super::sequences::install(&lua).expect("sequences install");
        let world = Rc::new(RefCell::new(
            super::super::world::World::from_snapshot(
                &json!({"version": 1, "sequence": 0, "nodes": []}),
                None,
            )
            .expect("minimal world"),
        ));
        super::super::misc_values::install(&lua, &world).expect("misc_values install");
        (lua, world)
    }

    #[test]
    fn wire_and_host_json_shapes_decode_to_genuine_luau_userdata() -> mlua::Result<()> {
        let (lua, _world) = full_host_lua();
        let g = lua.globals();

        // 1. $faces (6-bit bitmask: bit 0 Right, 1 Top, 2 Back, 3 Left, 4 Bottom, 5 Front) + array/object
        g.set("faces_bits", from_json(&lua, &json!({"$faces": 0b10_1001}))?)?;
        g.set(
            "faces_arr",
            from_json(&lua, &json!({"$faces": [true, false, false, true, false, true]}))?,
        )?;
        g.set(
            "faces_obj",
            from_json(&lua, &json!({"$faces": {"Right": true, "Left": true, "Front": true}}))?,
        )?;

        // 2. $axes (3-bit bitmask: bit 0 X, 1 Y, 2 Z) + array/object
        g.set("axes_bits", from_json(&lua, &json!({"$axes": 0b101}))?)?;
        g.set("axes_arr", from_json(&lua, &json!({"$axes": [true, false, true]}))?)?;
        g.set(
            "axes_obj",
            from_json(&lua, &json!({"$axes": {"X": true, "Z": true}}))?,
        )?;

        // 3. $rect: both [[x0,y0],[x1,y1]] and [{"$vector2":[x0,y0]},{"$vector2":[x1,y1]}]
        g.set("rect_wire", from_json(&lua, &json!({"$rect": [[-2.0, 3.0], [8.0, 9.0]]}))?)?;
        g.set(
            "rect_host",
            from_json(
                &lua,
                &json!({"$rect": [{"$vector2": [-2.0, 3.0]}, {"$vector2": [8.0, 9.0]}]}),
            )?,
        )?;

        // 4. $ray: both [{"$vector3":[...]},{"$vector3":[...]}] and [[...],[...]]
        g.set(
            "ray_wire",
            from_json(
                &lua,
                &json!({"$ray": [{"$vector3": [1.0, 2.0, 3.0]}, {"$vector3": [0.0, 1.0, 0.0]}]}),
            )?,
        )?;
        g.set(
            "ray_host",
            from_json(&lua, &json!({"$ray": [[1.0, 2.0, 3.0], [0.0, 1.0, 0.0]]}))?,
        )?;

        // 5. $vector2int16 and $vector3int16
        g.set("v2i", from_json(&lua, &json!({"$vector2int16": [-32768, 32767]}))?)?;
        g.set("v3i", from_json(&lua, &json!({"$vector3int16": [-10, 0, 2048]}))?)?;

        // 6. $region3 and $region3int16: both wire-wrapped and flat array shapes
        g.set(
            "reg3_wire",
            from_json(
                &lua,
                &json!({"$region3": [{"$vector3": [-4.0, 0.0, 2.0]}, {"$vector3": [4.0, 8.0, 10.0]}]}),
            )?,
        )?;
        g.set(
            "reg3_host",
            from_json(&lua, &json!({"$region3": [[-4.0, 0.0, 2.0], [4.0, 8.0, 10.0]]}))?,
        )?;
        g.set(
            "reg3i_wire",
            from_json(
                &lua,
                &json!({
                    "$region3int16": [
                        {"$vector3int16": [-2, 7, 12]},
                        {"$vector3int16": [4, 15, 20]}
                    ]
                }),
            )?,
        )?;
        g.set(
            "reg3i_host",
            from_json(&lua, &json!({"$region3int16": [[-2, 7, 12], [4, 15, 20]]}))?,
        )?;

        // 7. $font with wire cached_face_id + default zero weight + host 3-field shape
        g.set(
            "font_wire",
            from_json(
                &lua,
                &json!({
                    "$font": {
                        "family": "rbxasset://fonts/families/SourceSansPro.json",
                        "weight": 700,
                        "style": 1,
                        "cached_face_id": "rbxasset://fonts/SourceSansPro-BoldItalic.ttf"
                    }
                }),
            )?,
        )?;
        g.set(
            "font_zero_weight",
            from_json(
                &lua,
                &json!({"$font": {"family": "", "weight": 0, "style": 0, "cached_face_id": ""}}),
            )?,
        )?;
        g.set(
            "font_host",
            from_json(
                &lua,
                &json!({
                    "$font": {
                        "family": "rbxasset://fonts/families/SourceSansPro.json",
                        "weight": 700,
                        "style": 1
                    }
                }),
            )?,
        )?;

        // 8. $unique_id (including 64-bit random > i64::MAX) -> frozen read-only Luau table
        g.set(
            "uid",
            from_json(
                &lua,
                &json!({"$unique_id": {"index": 17, "time": 1_700_000_000, "random": 987_654_321}}),
            )?,
        )?;
        g.set(
            "uid_hi",
            from_json(
                &lua,
                &json!({"$unique_id": {"index": 3, "time": 99, "random": 18_446_744_073_709_551_615u64}}),
            )?,
        )?;

        // 9. $path_waypoint (PropertyType 53 wire label + binary $bytes_hex + host label_hex)
        g.set(
            "wp_wire",
            from_json(
                &lua,
                &json!({"$path_waypoint": {"position": [10.0, 20.0, 30.0], "action": 1, "label": "jump"}}),
            )?,
        )?;
        g.set(
            "wp_bin",
            from_json(
                &lua,
                &json!({"$path_waypoint": {"position": {"$vector3": [1.0, 2.0, 3.0]}, "action": 2, "label": {"$bytes_hex": "ff00"}}}),
            )?,
        )?;
        g.set(
            "wp_host",
            from_json(
                &lua,
                &json!({"$path_waypoint": {"position": [10.0, 20.0, 30.0], "action": 1, "label_hex": "6a756d70"}}),
            )?,
        )?;

        // 10. $tween_info (PropertyType 70/71 & AttributeType 36/42 wire object + host 6-tuple)
        g.set(
            "ti_v1",
            from_json(
                &lua,
                &json!({
                    "$tween_info": {
                        "time": 1.5,
                        "delay_time": 0.25,
                        "repeat_count": -1,
                        "easing_style": 2,
                        "easing_direction": 1,
                        "reverses": true
                    }
                }),
            )?,
        )?;
        g.set(
            "ti_v2_curve",
            from_json(
                &lua,
                &json!({
                    "$tween_info": {
                        "time": 0.5,
                        "delay_time": 0.0,
                        "repeat_count": 0,
                        "easing_style": 11,
                        "easing_direction": 2,
                        "reverses": false,
                        "curve": [[0.25, 0.1], [0.25, 1.0]]
                    }
                }),
            )?,
        )?;
        g.set(
            "ti_host",
            from_json(&lua, &json!({"$tween_info": [1.5, 2, 1, -1, true, 0.25]}))?,
        )?;

        // 11. $color_keypoint (PropertyType 39), $udim3 (AttributeType 35), $facs (58), $slim_payload (63)
        g.set(
            "ckp_wire",
            from_json(
                &lua,
                &json!({"$color_keypoint": [0.5, {"$color3": [0.25, 0.5, 1.0]}]}),
            )?,
        )?;
        g.set(
            "ckp_flat",
            from_json(&lua, &json!({"$color_keypoint": [0.5, 0.25, 0.5, 1.0, 0.0]}))?,
        )?;
        g.set(
            "udim3_wire",
            from_json(
                &lua,
                &json!({"$udim3": [{"$udim": [0.5, 10]}, {"$udim": [1.0, -5]}, {"$udim": [0.0, 20]}]}),
            )?,
        )?;
        g.set(
            "facs_wire",
            from_json(
                &lua,
                &json!({"$facs": {"flags": 3, "words": [1, 2, 3], "data": "abcd"}}),
            )?,
        )?;
        g.set(
            "slim_wire",
            from_json(
                &lua,
                &json!({"$slim_payload": [{"pos": [10, 20, 30], "quat": 305419896, "flag": 7}]}),
            )?,
        )?;

        lua.load(
            r#"
            assert(typeof(faces_bits) == "Faces")
            assert(faces_bits.Right and not faces_bits.Top and not faces_bits.Back and faces_bits.Left and not faces_bits.Bottom and faces_bits.Front)
            assert(faces_bits == faces_arr and faces_bits == faces_obj)

            assert(typeof(axes_bits) == "Axes")
            assert(axes_bits.X and not axes_bits.Y and axes_bits.Z)
            assert(axes_bits == axes_arr and axes_bits == axes_obj)

            assert(typeof(rect_wire) == "Rect" and rect_wire == rect_host)
            assert(rect_wire.Min == Vector2.new(-2, 3) and rect_wire.Max == Vector2.new(8, 9))

            assert(typeof(ray_wire) == "Ray" and ray_wire == ray_host)
            assert(ray_wire.Origin == Vector3.new(1, 2, 3) and ray_wire.Direction == Vector3.new(0, 1, 0))

            assert(typeof(v2i) == "Vector2int16" and v2i.X == -32768 and v2i.Y == 32767)
            assert(typeof(v3i) == "Vector3int16" and v3i.X == -10 and v3i.Y == 0 and v3i.Z == 2048)

            assert(typeof(reg3_wire) == "Region3" and reg3_wire == reg3_host)
            assert(reg3_wire.Size == Vector3.new(8, 8, 8))

            assert(typeof(reg3i_wire) == "Region3int16" and reg3i_wire == reg3i_host)
            assert(reg3i_wire.Min == Vector3int16.new(-2, 7, 12) and reg3i_wire.Max == Vector3int16.new(4, 15, 20))

            assert(typeof(font_wire) == "Font" and font_wire == font_host)
            assert(font_wire.Family == "rbxasset://fonts/families/SourceSansPro.json")
            assert(font_wire.Weight == Enum.FontWeight.Bold and font_wire.Style == Enum.FontStyle.Italic and font_wire.Bold)
            assert(typeof(font_zero_weight) == "Font" and font_zero_weight.Weight == Enum.FontWeight.Regular)

            assert(type(uid) == "table" and table.isfrozen(uid))
            assert(uid["$unique_id"] == nil)
            assert(uid.index == 17 and uid.time == 1700000000 and uid.random == 987654321)
            assert(type(uid_hi) == "table" and table.isfrozen(uid_hi) and uid_hi.index == 3 and uid_hi.random > 0)
            assert(not pcall(function() uid.index = 0 end))

            assert(typeof(wp_wire) == "PathWaypoint" and wp_wire == wp_host)
            assert(wp_wire.Position == Vector3.new(10, 20, 30) and wp_wire.Action == Enum.PathWaypointAction.Jump and wp_wire.Label == "jump")
            assert(typeof(wp_bin) == "PathWaypoint" and wp_bin.Action == Enum.PathWaypointAction.Custom and #wp_bin.Label == 2)

            assert(typeof(ti_v1) == "TweenInfo" and ti_v1 == ti_host)
            assert(ti_v1.Time == 1.5 and ti_v1.DelayTime == 0.25 and ti_v1.RepeatCount == -1 and ti_v1.Reverses)
            assert(ti_v1.EasingStyle == Enum.EasingStyle.Back and ti_v1.EasingDirection == Enum.EasingDirection.Out)
            assert(typeof(ti_v2_curve) == "TweenInfo" and ti_v2_curve.EasingStyle == Enum.EasingStyle.Cubic)

            assert(typeof(ckp_wire) == "ColorSequenceKeypoint" and ckp_wire == ckp_flat)
            assert(type(udim3_wire) == "table" and table.isfrozen(udim3_wire) and typeof(udim3_wire.X) == "UDim" and udim3_wire.Y == UDim.new(1, -5))
            assert(type(facs_wire) == "table" and table.isfrozen(facs_wire) and facs_wire.flags == 3 and #facs_wire.data == 2)
            assert(type(slim_wire) == "table" and table.isfrozen(slim_wire) and slim_wire[1].pos == Vector3.new(10, 20, 30) and slim_wire[1].flag == 7)
            "#,
        )
        .exec()?;

        // Reject out-of-range masks, out-of-i16 components, and malformed payloads.
        for bad in [
            json!({"$faces": 64}),
            json!({"$faces": -1}),
            json!({"$axes": 8}),
            json!({"$axes": -1}),
            json!({"$vector2int16": [40000, 0]}),
            json!({"$vector3int16": [0, 0, -40000]}),
            json!({"$region3int16": [{"$vector3int16": [40000, 0, 0]}, {"$vector3int16": [0, 0, 0]}]}),
            json!({"$font": {"family": "ok", "weight": 450, "style": 0}}),
            json!({"$unique_id": {"index": 1, "time": 2}}),
            json!({"$unique_id": {"index": -1, "time": 2, "random": 3}}),
            json!({"$path_waypoint": {"position": [0, 0, 0], "action": 3, "label": "bad"}}),
            json!({"$tween_info": {"time": -1.0, "delay_time": 0.0, "repeat_count": 0, "easing_style": 0, "easing_direction": 0, "reverses": false}}),
            json!({"$tween_info": {"time": 1.0, "delay_time": 0.0, "repeat_count": 0, "easing_style": 13, "easing_direction": 0, "reverses": false}}),
            json!({"$facs": {"flags": 8, "words": [0, 0, 0], "data": ""}}),
        ] {
            assert!(from_json(&lua, &bad).is_err(), "expected error for {bad}");
        }
        Ok(())
    }

    #[test]
    fn fast_codec_registry_single_borrow_hex_and_sparse_table_parity() -> mlua::Result<()> {
        let (lua, _world) = full_host_lua();

        // Nested batch of $-tagged values exercises single-borrow CodecRegistry + deduplicated encoders.
        let nested = json!([
            {"$vector3": [1.5, -2.5, 3.5]},
            {"$cframe": {"position": [10.0, 20.0, 30.0], "rotation": [1.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 1.0]}},
            {"$cframe": {"position": [4.0, 5.0, 6.0], "rotation_id": 2}},
            {"$color3": [0.25, 0.5, 0.75]},
            {"$vector2": [-4.0, 8.0]},
            {"$udim2": [[0.5, 12], [1.0, -4]]},
            {"$udim3": [[0.25, 4], {"$udim": [0.5, -8]}, [1.0, 0]]},
            {"single_plain_key": 99},
            {"$unregistered_custom_tag": 7}
        ]);
        let decoded = from_json(&lua, &nested)?;
        let reencoded = json_encode_value(&lua, &decoded)?;
        let arr = reencoded.as_array().expect("encoded array");
        assert_eq!(arr[0], json!({"$vector3": [1.5, -2.5, 3.5]}));
        assert_eq!(arr[2], json!({"$cframe": {"position": [4.0, 5.0, 6.0], "rotation_id": 2}}));
        assert_eq!(arr[3], json!({"$color3": [0.25, 0.5, 0.75]}));
        assert_eq!(arr[4], json!({"$vector2": [-4.0, 8.0]}));
        assert_eq!(arr[5], json!({"$udim2": [{"$udim": [0.5, 12]}, {"$udim": [1.0, -4]}]}));
        assert_eq!(arr[7], json!({"single_plain_key": 99}));
        assert_eq!(arr[8], json!({"$unregistered_custom_tag": 7}));

        // Stack (<= 512B) and heap (> 512B) hex decode/encode parity.
        let large_bytes: Vec<u8> = (0..700).map(|i| (i % 251) as u8).collect();
        let large_hex = hex_encode(&large_bytes);
        let decoded_buf = from_json(&lua, &json!({"$buffer_hex": large_hex}))?;
        assert_eq!(to_json(&lua, &decoded_buf)?, json!({"$buffer_hex": large_hex}));

        // Out-of-order hash-part integer keys sort cleanly when contiguous, and error on holes.
        let out_of_order: Value = lua
            .load("local t = {}; t[3] = 'c'; t[1] = 'a'; t[2] = 'b'; return t")
            .eval()?;
        assert_eq!(json_encode_value(&lua, &out_of_order)?, json!(["a", "b", "c"]));
        let holed: Value = lua
            .load("local t = {}; t[1] = 'a'; t[3] = 'c'; return t")
            .eval()?;
        assert!(json_encode_value(&lua, &holed).is_err());

        // CodecRegistry dynamic growth (> 64 slots) and key overwrite semantics.
        let mut reg = CodecRegistry::default();
        fn dummy_dec_a(_: &Lua, _: &Json) -> mlua::Result<Value> {
            Ok(Value::Integer(1))
        }
        fn dummy_dec_b(_: &Lua, _: &Json) -> mlua::Result<Value> {
            Ok(Value::Integer(2))
        }
        fn dummy_enc(_: &AnyUserData) -> mlua::Result<Option<Json>> {
            Ok(None)
        }
        for i in 0..80usize {
            let key: &'static str = Box::leak(format!("$dyn_tag_{i}").into_boxed_str());
            reg.insert(Codec {
                key,
                type_name: "Dyn",
                decode: dummy_dec_a,
                encode: dummy_enc,
            });
        }
        assert_eq!(reg.encoders.len(), 1);
        reg.insert(Codec {
            key: "$dyn_tag_42",
            type_name: "DynB",
            decode: dummy_dec_b,
            encode: dummy_enc,
        });
        let got = reg.get("$dyn_tag_42").expect("overwritten codec present");
        assert_eq!(got.type_name, "DynB");
        assert_eq!((got.decode)(&lua, &Json::Null)?, Value::Integer(2));
        assert!(reg.get("$missing_tag").is_none());
        Ok(())
    }
}
