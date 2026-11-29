//! decode the data-only replication stream with size limits.
//! each decode owns its delta, events, ping records and new shared strings.
//! apply the world delta first, then commit. bad or rejected data must never
//! move the decoder forward.
use crate::schema::Schema;
use crate::wire::{decompress_bytes, decompress_stream, Reader, WireError};
use crate::{
    packed_properties::{CompactSharedProperty, CompactCreatedProperties, PackedProperties},
    shared_payload::{digest_raw, SharedPayload},
};
use serde_json::{json, Map, Value};
use std::collections::{HashMap, HashSet};
use std::sync::Arc;

const MAX_PACKET: usize = 16 * 1024 * 1024;
const MAX_PROPERTIES: usize = 100_000;
const MAX_SHARED_BYTES: usize = 32 * 1024 * 1024;
/// Multi-property creates at or above this estimated JSON size pack straight
/// into `Arc<PackedProperties>` instead of keeping expanded `Map`s in `SessionDelta`.
const COMPACT_CREATE_MIN_EAGER_BYTES: usize = 96;

#[inline]
pub(crate) fn shrink_vec_excess<T>(vec: &mut Vec<T>) {
    let cap = vec.capacity();
    let len = vec.len();
    if len == 0 {
        if cap > 0 {
            *vec = Vec::new();
        }
    } else if cap >= 32 && cap > len.saturating_add(len / 2) {
        vec.shrink_to_fit();
    }
}

#[inline]
fn write_u64_rev(mut n: u64, buf: &mut [u8], mut end: usize) -> usize {
    loop {
        end -= 1;
        buf[end] = b'0' + (n % 10) as u8;
        n /= 10;
        if n == 0 {
            break;
        }
    }
    end
}

#[inline]
pub(crate) fn format_key_stack(scope: u64, index: u32, buf: &mut [u8; 32]) -> &str {
    let mut pos = write_u64_rev(u64::from(index), buf, 32);
    pos -= 1;
    buf[pos] = b':';
    pos = write_u64_rev(scope, buf, pos);
    std::str::from_utf8(&buf[pos..32]).expect("ascii key")
}

#[inline]
pub(crate) fn format_key_string(scope: u64, index: u32) -> String {
    let mut buf = [0u8; 32];
    format_key_stack(scope, index, &mut buf).to_owned()
}

#[inline]
fn format_i64_stack(value: i64, buf: &mut [u8; 24]) -> &str {
    let neg = value < 0;
    let abs = value.unsigned_abs();
    let mut pos = write_u64_rev(abs, buf, 24);
    if neg {
        pos -= 1;
        buf[pos] = b'-';
    }
    std::str::from_utf8(&buf[pos..24]).expect("ascii i64")
}

#[inline]
pub(crate) fn single_key_obj(key: &str, value: Value) -> Value {
    let mut map = Map::with_capacity(1);
    map.insert(key.to_owned(), value);
    Value::Object(map)
}

#[inline]
fn world_delta_value(sequence: u64, actions: Vec<Value>) -> Value {
    let mut map = Map::with_capacity(4);
    map.insert("version".to_owned(), Value::from(1u64));
    map.insert("delta".to_owned(), Value::Bool(true));
    map.insert("sequence".to_owned(), Value::from(sequence));
    map.insert("actions".to_owned(), Value::Array(actions));
    Value::Object(map)
}

#[derive(Clone, Debug, PartialEq)]
pub struct Globals {
    pub scope: u64,
    pub flags: Vec<bool>,
    /// Root-store normalized create actions; classes are schema names.
    pub world_delta: Value,
    base_sequence: u64,
    next_sequence: u64,
    base_generation: u64,
    next_region: Option<[i32; 3]>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct PacketTransaction {
    pub world_delta: Value,
    pub events: Vec<Value>,
    pub pings: Vec<Value>,
    pub tags: Vec<i32>,
    pub regions: Vec<Value>,
    pub metadata: Vec<Value>,
    pub shared_additions: Vec<([u8; 16], Arc<SharedPayload>)>,
    pub property_changes: Vec<Value>,
    next_sequence: u64,
    base_sequence: u64,
    base_generation: u64,
    next_region: Option<[i32; 3]>,
}

/// Internal SessionCore transaction. Direct shared scalar properties remain
/// typed references until the staged world has accepted the packet.
#[derive(Clone, Debug)]
pub(crate) struct CompactPacketTransaction {
    pub(crate) packet: PacketTransaction,
    pub(crate) shared_properties: Vec<CompactSharedProperty>,
    pub(crate) created_properties: Vec<CompactCreatedProperties>,
}

impl CompactPacketTransaction {
    #[cfg(test)]
    pub(crate) fn into_eager(mut self) -> Result<PacketTransaction, WireError> {
        let actions = self
            .packet
            .world_delta
            .get_mut("actions")
            .and_then(Value::as_array_mut)
            .ok_or_else(|| WireError::new("Compact transaction actions are invalid"))?;
        for binding in self.created_properties {
            let action = actions.get_mut(binding.action_index)
                .ok_or_else(|| WireError::new("Compact create action is missing"))?;
            materialize_created_properties(action, &binding)?;
        }
        for binding in self.shared_properties {
            let action = actions
                .get_mut(binding.action_index)
                .ok_or_else(|| WireError::new("Compact property action is missing"))?;
            materialize_shared_property(action, &binding)?;
        }
        Ok(self.packet)
    }
}

pub(crate) fn materialize_created_properties(
    action: &mut Value, binding: &CompactCreatedProperties,
) -> Result<(), WireError> {
    if action.get("kind").and_then(Value::as_str) != Some("create") {
        return Err(WireError::new("Compact create binding has a different action kind"));
    }
    let properties = action.get_mut("node").and_then(|node| node.get_mut("properties"))
        .filter(|properties| properties.is_object())
        .ok_or_else(|| WireError::new("Compact create properties are missing"))?;
    *properties = Value::Object(binding.properties.unpack());
    Ok(())
}

fn has_pending_shared(value: &Value) -> bool {
    match value {
        Value::Object(values) => values.contains_key("$shared_string") || values.values().any(has_pending_shared),
        Value::Array(values) => values.iter().any(has_pending_shared),
        _ => false,
    }
}

pub(crate) fn materialize_shared_property(
    action: &mut Value,
    binding: &CompactSharedProperty,
) -> Result<(), WireError> {
    let object = action
        .as_object_mut()
        .ok_or_else(|| WireError::new("Compact property action is invalid"))?;
    let kind = object.get("kind").and_then(Value::as_str);
    let target = match kind {
        Some("create") => object
            .get_mut("node")
            .and_then(Value::as_object_mut)
            .and_then(|node| node.get_mut("properties"))
            .and_then(Value::as_object_mut),
        Some("set") => object.get_mut("fields").and_then(Value::as_object_mut),
        _ => None,
    }
    .ok_or_else(|| WireError::new("Compact property target is invalid"))?;
    let value = target
        .get_mut(&binding.property)
        .ok_or_else(|| WireError::new("Compact property placeholder is missing"))?;
    if !value.is_null() {
        return Err(WireError::new("Compact property placeholder was changed"));
    }
    *value = if binding.force_bytes {
        bytes_value(binding.payload.raw())
    } else {
        bytes_or_text(binding.payload.raw())
    };
    Ok(())
}

impl PacketTransaction {
    pub fn world_action_count(&self) -> usize {
        self.world_delta["actions"].as_array().map_or(0, Vec::len)
    }
}

/// Session-local decoding state. It contains only shared strings and the
/// action sequence; instance ownership belongs to `WorldStore`.
pub struct ReplicationDecoder {
    pub schema: Schema,
    client_scope: Option<u64>,
    global_flags: Option<Vec<bool>>,
    shared: HashMap<[u8; 16], Arc<SharedPayload>>,
    shared_bytes: usize,
    shared_stored_bytes: usize,
    sequence: u64,
    generation: u64,
    pub preserve_remote_success_variants: bool,
    pub adaptive_pv: bool,
    last_region: Option<[i32; 3]>,
}

impl ReplicationDecoder {
    pub fn new(schema: Schema) -> Self {
        Self {
            schema,
            client_scope: None,
            global_flags: None,
            shared: HashMap::new(),
            shared_bytes: 0,
            shared_stored_bytes: 0,
            sequence: 0,
            generation: 0,
            preserve_remote_success_variants: false,
            adaptive_pv: false,
            last_region: None,
        }
    }

    pub fn set_adaptive_pv(&mut self, enabled: bool) {
        self.adaptive_pv = enabled;
    }

    pub fn shared_string_count(&self) -> usize {
        self.shared.len()
    }
    /// Logical bytes in retained shared-string payloads; this is payload size,
    /// not an estimate of allocator overhead or process RSS.
    pub fn shared_string_payload_bytes(&self) -> usize {
        self.shared_bytes
    }
    /// Retained raw-or-compressed payload bytes, excluding allocator overhead.
    pub fn shared_string_stored_bytes(&self) -> usize {
        self.shared_stored_bytes
    }
    /// Resolve an exact shared-string payload against committed state and the
    /// additions staged by `transaction`. Building the staged digest index is
    /// O(additions); each property lookup is then O(1) average and clones only
    /// the matching `Arc`, never its payload bytes.
    pub(crate) fn shared_payload_resolver<'a>(
        &'a self,
        transaction: &'a PacketTransaction,
    ) -> impl Fn(&[u8]) -> Option<Arc<SharedPayload>> + 'a {
        let staged = if transaction.shared_additions.is_empty() {
            None
        } else {
            let mut map: HashMap<[u8; 16], (Arc<SharedPayload>, Vec<Arc<SharedPayload>>)> =
                HashMap::with_capacity(transaction.shared_additions.len());
            for (digest, payload) in &transaction.shared_additions {
                map.entry(*digest)
                    .and_modify(|(first, rest)| {
                        if !Arc::ptr_eq(first, payload) {
                            rest.push(Arc::clone(payload));
                        }
                    })
                    .or_insert_with(|| (Arc::clone(payload), Vec::new()));
            }
            Some(map)
        };
        move |bytes| {
            let digest = digest_raw(bytes);
            self.shared
                .get(&digest)
                .filter(|payload| payload.matches_exact(bytes))
                .cloned()
                .or_else(|| {
                    staged.as_ref()?.get(&digest).and_then(|(first, rest)| {
                        if first.matches_exact(bytes) {
                            Some(Arc::clone(first))
                        } else {
                            rest.iter()
                                .find(|payload| payload.matches_exact(bytes))
                                .cloned()
                        }
                    })
                })
        }
    }
    pub fn sequence(&self) -> u64 {
        self.sequence
    }
    pub fn client_scope(&self) -> Option<u64> {
        self.client_scope
    }

    pub(crate) fn reset_state(&mut self) {
        self.client_scope = None;
        self.global_flags = None;
        self.shared.clear();
        self.shared.shrink_to(0);
        self.shared_bytes = 0;
        self.shared_stored_bytes = 0;
        self.sequence = 0;
        self.generation = self.generation.wrapping_add(1);
        self.last_region = None;
    }

    #[cfg(test)]
    pub(crate) fn shared_capacity(&self) -> usize {
        self.shared.capacity()
    }

    pub(crate) fn instance_state_transaction(
        &self,
        records: Vec<crate::instance_state::Record>,
    ) -> Result<CompactPacketTransaction, WireError> {
        let mut sequence = self.sequence;
        let mut actions = Vec::with_capacity(records.len());
        for record in records {
            sequence = sequence
                .checked_add(1)
                .ok_or_else(|| WireError::new("Replication sequence overflow"))?;
            let id = record
                .id
                .ok_or_else(|| WireError::new("ISR target is null"))?;
            let mut action = Map::with_capacity(4);
            action.insert("kind".to_owned(), Value::String("set".to_owned()));
            action.insert("sequence".to_owned(), Value::from(sequence));
            action.insert("id".to_owned(), Value::String(id));
            action.insert("fields".to_owned(), Value::Object(record.fields));
            actions.push(Value::Object(action));
        }
        Ok(CompactPacketTransaction {
            packet: PacketTransaction {
                world_delta: world_delta_value(sequence, actions),
                events: vec![],
                pings: vec![],
                tags: vec![],
                regions: vec![],
                metadata: vec![],
                shared_additions: vec![],
                property_changes: vec![],
                next_sequence: sequence,
                base_sequence: self.sequence,
                base_generation: self.generation,
                next_region: self.last_region,
            },
            shared_properties: vec![],
            created_properties: vec![],
        })
    }
    pub fn global_flags(&self) -> Option<&[bool]> {
        self.global_flags.as_deref()
    }

    pub fn validate_globals(&self, globals: &Globals) -> Result<(), WireError> {
        if globals.base_sequence != self.sequence || globals.base_generation != self.generation {
            return Err(WireError::new("Globals transaction is stale"));
        }
        self.generation
            .checked_add(1)
            .ok_or_else(|| WireError::new("Replication generation overflow"))?;
        Ok(())
    }

    pub fn validate_commit(&self, transaction: &PacketTransaction) -> Result<(), WireError> {
        if transaction.base_sequence != self.sequence
            || transaction.base_generation != self.generation
        {
            return Err(WireError::new("Replication transaction is stale"));
        }
        self.generation
            .checked_add(1)
            .ok_or_else(|| WireError::new("Replication generation overflow"))?;
        if transaction.shared_additions.is_empty() {
            return Ok(());
        }
        let mut staged =
            HashMap::<[u8; 16], &Arc<SharedPayload>>::with_capacity(transaction.shared_additions.len());
        let mut additional = 0usize;
        for (key, value) in &transaction.shared_additions {
            if value.digest() != *key {
                return Err(WireError::new("Shared-string digest mismatch at commit"));
            }
            let in_committed = if let Some(old) = self.shared.get(key) {
                if !old.matches_exact(value.raw().as_ref()) {
                    return Err(WireError::new("Shared-string key collision"));
                }
                true
            } else {
                false
            };
            if let Some(old) = staged.insert(*key, value) {
                if !old.matches_exact(value.raw().as_ref()) {
                    return Err(WireError::new("Shared-string key collision"));
                }
            } else if !in_committed {
                additional = additional
                    .checked_add(value.len())
                    .ok_or_else(|| WireError::new("Shared-string memory limit exceeded"))?;
            }
        }
        if self
            .shared_bytes
            .checked_add(additional)
            .filter(|n| *n <= MAX_SHARED_BYTES)
            .is_none()
        {
            return Err(WireError::new("Shared-string memory limit exceeded"));
        }
        Ok(())
    }

    pub fn globals(&self, payload: &[u8]) -> Result<Globals, WireError> {
        if payload.len() > MAX_PACKET {
            return Err(WireError::new("Globals packet exceeds limit"));
        }
        let mut r = Reader::new(payload);
        if r.u8()? != 129 {
            return Err(WireError::new("Not a globals packet"));
        }
        let raw_flags = r.take(7)?;
        if raw_flags.iter().any(|v| *v > 1) {
            return Err(WireError::new("Invalid globals boolean"));
        }
        let flags = raw_flags.iter().map(|v| *v != 0).collect::<Vec<_>>();
        let scope = r.varuint(32)?;
        if scope == 0 {
            return Err(WireError::new("Invalid client scope"));
        }
        let count = r.count(1000)?;
        let mut ids = HashSet::with_capacity(count);
        let mut actions = Vec::with_capacity(count);
        // Parsing is all local until the trailing-byte and duplicate checks pass.
        for _ in 0..count {
            let key = read_key(&mut r)?.ok_or_else(|| WireError::new("Null top-container reference"))?;
            let class_id = usize::from(r.u16()?);
            let first = r.u8()?;
            let second = r.u8()?;
            let class = self
                .schema
                .classes
                .get(class_id)
                .ok_or_else(|| WireError::new("Invalid top container class"))?;
            if !ids.insert(key) || first > 1 || second > 1 {
                return Err(WireError::new("Invalid or duplicate top container"));
            }
            let id = format_key_string(key.0, key.1);
            let mut node = Map::with_capacity(6);
            node.insert("id".to_owned(), Value::String(id.clone()));
            node.insert("class_name".to_owned(), Value::String(class.name.clone()));
            node.insert("parent".to_owned(), Value::Null);
            node.insert("properties".to_owned(), Value::Object(Map::new()));
            node.insert(
                "top_container_flags".to_owned(),
                Value::Array(vec![Value::Bool(first != 0), Value::Bool(second != 0)]),
            );
            node.insert("constructor_defaults_known".to_owned(), Value::Bool(false));
            let seq = self
                .sequence
                .checked_add(actions.len() as u64 + 1)
                .ok_or_else(|| WireError::new("Replication sequence overflow"))?;
            let mut action = Map::with_capacity(4);
            action.insert("sequence".to_owned(), Value::from(seq));
            action.insert("kind".to_owned(), Value::String("create".to_owned()));
            action.insert("id".to_owned(), Value::String(id));
            action.insert("node".to_owned(), Value::Object(node));
            actions.push(Value::Object(action));
        }
        r.finish()?;
        let final_sequence = self
            .sequence
            .checked_add(actions.len() as u64)
            .ok_or_else(|| WireError::new("Replication sequence overflow"))?;
        Ok(Globals {
            scope,
            flags,
            world_delta: world_delta_value(final_sequence, actions),
            base_sequence: self.sequence,
            next_sequence: final_sequence,
            base_generation: self.generation,
            next_region: self.last_region,
        })
    }

    /// Commit global scope only after `WorldStore::apply_delta` succeeds.
    pub fn commit_globals(&mut self, globals: &Globals) -> Result<(), WireError> {
        self.validate_globals(globals)?;
        self.commit_globals_validated(globals)
    }

    pub(crate) fn commit_globals_validated(&mut self, globals: &Globals) -> Result<(), WireError> {
        let next_generation = self
            .generation
            .checked_add(1)
            .ok_or_else(|| WireError::new("Replication generation overflow"))?;
        self.sequence = globals.next_sequence;
        self.last_region = globals.next_region;
        self.client_scope = Some(globals.scope);
        self.global_flags = Some(globals.flags.clone());
        self.generation = next_generation;
        Ok(())
    }

    /// Decode one ordinary replication packet without committing any state.
    pub fn packet(&self, payload: &[u8]) -> Result<PacketTransaction, WireError> {
        Ok(self.packet_inner(payload, false)?.packet)
    }

    /// Session-only path: direct shared scalar properties stay as typed Arc
    /// bindings through atomic world application. Public packet() stays eager.
    pub(crate) fn packet_compact(
        &self,
        payload: &[u8],
    ) -> Result<CompactPacketTransaction, WireError> {
        self.packet_inner(payload, true)
    }

    fn packet_inner(
        &self,
        payload: &[u8],
        compact_direct_properties: bool,
    ) -> Result<CompactPacketTransaction, WireError> {
        if payload.len() > MAX_PACKET {
            return Err(WireError::new("Replication packet exceeds limit"));
        }
        let mut r = Reader::new(payload);
        if r.u8()? != 131 {
            return Err(WireError::new("Not a replication packet"));
        }
        let mut decoder = PacketParser {
            schema: &self.schema,
            known_shared: &self.shared,
            shared_additions: Vec::new(),
            newly_shared: HashMap::new(),
            actions: Vec::new(),
            events: Vec::new(),
            pings: Vec::new(),
            tags: Vec::new(),
            regions: Vec::new(),
            metadata: Vec::new(),
            property_changes: Vec::new(),
            pending_shared: HashSet::new(),
            next_sequence: self.sequence,
            last_region: self.last_region,
            preserve_remote_success_variants: self.preserve_remote_success_variants,
            adaptive_pv: self.adaptive_pv,
            shared_bytes: 0,
            compact_direct_properties,
            compact_property_keys: Vec::new(),
            created_properties: Vec::new(),
            has_deferred_shared_markers: false,
        };
        let mut terminated = false;
        let mut items = 0usize;
        let trace_env = std::env::var_os("ROVE_TRACE_ITEMS").is_some();
        let trace_items = trace_env
            && payload.len() > 32
            && payload[2] == 0x01
            && payload.len() > 11
            && &payload[11..15] == &[0x28, 0xb5, 0x2f, 0xfd];
        while r.remaining() > 0 {
            items += 1;
            if items > 100_000 {
                return Err(WireError::new("Too many replication items"));
            }
            let op_pos = r.position();
            if trace_env {
                eprintln!("TRACE-ITEM pos={} next8={:02x?}", op_pos,
                    r.slice().get(op_pos..op_pos+8).unwrap_or(&[]));
            }
            if trace_items && items <= 6 {
                eprintln!("ITEM {} at pos={} next8={:02x?}", items, op_pos,
                    r.slice().get(op_pos..op_pos+8).unwrap_or(&[]));
            }
            match r.u8()? {
                0 => {
                    terminated = true;
                    break;
                }
                1 => {
                    if let Some((scope, index)) = read_key(&mut r)? {
                        let mut key_buf = [0u8; 32];
                        let id = format_key_stack(scope, index, &mut key_buf);
                        decoder.push_action("remove", id, None)?;
                    }
                }
                2 => decoder.new_instance(&mut r, 2, true)?,
                3 => decoder.property_change(&mut r)?,
                4 => {
                    let marker_id = r.u32()?;
                    decoder
                        .metadata
                        .push(json!({"kind":"marker","id":marker_id}));
                }
                kind @ (5 | 6) => decoder.ping(&mut r, kind)?,
                7 => decoder.remote_event(&mut r)?,
                8 => {
                    let spawn_flags = r.u32()?;
                    let token_len = usize::try_from(r.u32()?)
                        .map_err(|_| WireError::new("RequestCharacter token length overflow"))?;
                    if token_len > 65_536 {
                        return Err(WireError::new("RequestCharacter token exceeds limit"));
                    }
                    let avatar_token = bytes_or_text(r.take(token_len)?);
                    let key = key_to_value(read_key(&mut r)?);
                    decoder.metadata.push(json!({
                        "kind": "request_character",
                        "key": key,
                        "spawn_flags": spawn_flags,
                        "avatar_token": avatar_token,
                    }));
                }
                9 => {
                    let subtype = r.u8()?;
                    match subtype {
                        4 => decoder
                            .metadata
                            .push(json!({"kind":"pmc_config","subtype":4})),
                        0 => {
                            let words = [r.u32()?, r.u32()?, r.u32()?, r.u32()?, r.u32()?];
                            decoder
                                .metadata
                                .push(json!({"kind":"rocky","subtype":0,"words":words}));
                        }
                        _ => return Err(WireError::new("Unsupported PMC/Rocky item subtype")),
                    }
                }
                10 => {
                    let key = key_to_value(read_key(&mut r)?);
                    let property_index = r.u16()?;
                    let has_version = read_bool(&mut r)?;
                    let version = if has_version {
                        Value::from(r.signed(32)?)
                    } else {
                        Value::Null
                    };
                    let ack_step = r.i32()?;
                    decoder.metadata.push(json!({
                        "kind": "cframe_ack",
                        "key": key,
                        "property_index": property_index,
                        "version": version,
                        "ack_step": ack_step,
                    }));
                }
                kind @ (11 | 13) => decoder.stream_instances(&mut r, kind)?,
                12 => {
                    let key = key_to_value(read_key(&mut r)?);
                    let token = r.varuint(32)?;
                    decoder.metadata.push(json!({
                        "kind": "delete_pure_object",
                        "key": key,
                        "token": token,
                    }));
                }
                14 => decoder.region_removal(&mut r)?,
                15 => {
                    let key = key_to_value(read_key(&mut r)?);
                    decoder
                        .metadata
                        .push(json!({"kind":"remove_instance_gc","key":key}));
                }
                16 => {
                    let tag = r.i32()?;
                    decoder.tags.push(tag);
                    decoder.metadata.push(json!({"kind":"tag","value":tag}));
                }
                17 => decoder.statistics(&mut r)?,
                18 => {
                    let count = r.u8()?;
                    if count == 0xff {
                        let skip_words = usize::from(r.u8()?);
                        let _ = r.take(4 * skip_words + 4)?;
                        decoder
                            .metadata
                            .push(json!({"kind":"client_other_4","count":count,"words":Value::Null}));
                    } else {
                        let _ = r.take(4 * usize::from(count) + 4)?;
                        let words = [r.u64()?, r.u64()?, r.u64()?];
                        decoder
                            .metadata
                            .push(json!({"kind":"client_other_4","count":count,"words":words}));
                    }
                }
                19 => {
                    let key = read_key(&mut r)?;
                    let parent = key_to_value(read_key(&mut r)?);
                    if let Some((scope, index)) = key {
                        let mut key_buf = [0u8; 32];
                        let id = format_key_stack(scope, index, &mut key_buf);
                        decoder.push_action("set", id, Some(single_key_obj("Parent", parent)))?;
                    }
                }
                20 => decoder.region(&mut r)?,
                21 => decoder.attribute(&mut r)?,
                22 => decoder.cached_instances(&mut r)?,
                24 => decoder.prefetch_info(&mut r)?,
                25 => decoder.prefetch_request(&mut r)?,
                26 => decoder.focus(&mut r)?,
                27 => decoder.batched_remove(&mut r)?,
                28 => {
                    let flags = r.u8()?;
                    let memory_level = r.i32()?;
                    let max_regions = r.u16()?;
                    decoder.metadata.push(json!({
                        "kind": "stream_capacity_update",
                        "flags": flags,
                        "memory_level": memory_level,
                        "max_regions": max_regions,
                    }));
                }
                kind @ (29 | 30) => {
                    let key = key_to_value(read_key(&mut r)?);
                    decoder.metadata.push(json!({"kind":if kind == 29 {"persistent_player_add"} else {"persistent_player_remove"},"key":key}));
                }
                31 => decoder.qos(&mut r)?,
                32 => decoder.replicator_data(&mut r)?,
                35 => {
                    let value = r.i32()?;
                    decoder
                        .metadata
                        .push(json!({"kind":"server_step","value":value}));
                }
                kind @ (36 | 40) => {
                    let focus = r.u32()?;
                    decoder.metadata.push(json!({"kind":if kind == 36 {"remove_focus"} else {"remove_frustum"},"id":focus}));
                }
                37 => decoder.stream_pin(&mut r)?,
                39 => decoder.focus_frustum(&mut r)?,
                41 => decoder.instance_intents(&mut r)?,
                43 => {
                    let xyz = read_stream_region_id(&mut r)?;
                    let lod = r.u8()?;
                    decoder.metadata.push(json!({
                        "kind": "remove_region_terrain_lod",
                        "coordinate": xyz,
                        "lod": lod,
                    }));
                }
                op => {
                    if items > 1
                        && std::env::var_os("ROVE_TOLERATE_UNKNOWN_SETS")
                            .is_some_and(|v| v != "0")
                    {
                        decoder.metadata.push(json!({
                            "kind": "skipped_tail_opcode",
                            "opcode": op,
                            "offset": op_pos,
                        }));
                        terminated = true;
                        r.set_position(r.slice().len());
                        break;
                    }
                    return Err(WireError::new("Unsupported replication item"));
                }
            }
        }
        if !terminated {
            return Err(WireError::new("Missing replication terminator"));
        }
        r.finish()?;
        if !decoder.pending_shared.is_empty() {
            return Err(WireError::new("Unresolved shared-string reference"));
        }
        let staged_shared_bytes = decoder.shared_bytes;
        if self
            .shared_bytes
            .checked_add(staged_shared_bytes)
            .filter(|n| *n <= MAX_SHARED_BYTES)
            .is_none()
        {
            return Err(WireError::new(
                "Session shared-string memory limit exceeded",
            ));
        }
        let mut actions = std::mem::take(&mut decoder.actions);
        shrink_vec_excess(&mut actions);
        shrink_vec_excess(&mut decoder.events);
        shrink_vec_excess(&mut decoder.pings);
        shrink_vec_excess(&mut decoder.tags);
        shrink_vec_excess(&mut decoder.regions);
        shrink_vec_excess(&mut decoder.metadata);
        shrink_vec_excess(&mut decoder.shared_additions);
        shrink_vec_excess(&mut decoder.property_changes);
        shrink_vec_excess(&mut decoder.created_properties);
        let packet = PacketTransaction {
            world_delta: world_delta_value(decoder.next_sequence, actions),
            events: decoder.events,
            pings: decoder.pings,
            tags: decoder.tags,
            regions: decoder.regions,
            metadata: decoder.metadata,
            shared_additions: decoder.shared_additions,
            property_changes: decoder.property_changes,
            next_sequence: decoder.next_sequence,
            base_sequence: self.sequence,
            base_generation: self.generation,
            next_region: decoder.last_region,
        };
        let mut shared_properties = decoder
            .compact_property_keys
            .into_iter()
            .map(|binding| {
                let payload = decoder
                    .newly_shared
                    .get(&binding.key)
                    .or_else(|| self.shared.get(&binding.key))
                    .cloned()
                    .unwrap_or_else(|| SharedPayload::from_raw(Vec::new()));
                Ok(CompactSharedProperty {
                    action_index: binding.action_index,
                    property: binding.property,
                    payload,
                    force_bytes: binding.force_bytes,
                })
            })
            .collect::<Result<Vec<_>, WireError>>()?;
        shrink_vec_excess(&mut shared_properties);
        Ok(CompactPacketTransaction {
            packet,
            shared_properties,
            created_properties: decoder.created_properties,
        })
    }

    /// Call only after the normalized world delta has been accepted.
    pub fn commit(&mut self, transaction: &PacketTransaction) -> Result<(), WireError> {
        self.validate_commit(transaction)?;
        self.commit_validated(transaction)
    }

    pub(crate) fn commit_validated(
        &mut self,
        transaction: &PacketTransaction,
    ) -> Result<(), WireError> {
        let next_generation = self
            .generation
            .checked_add(1)
            .ok_or_else(|| WireError::new("Replication generation overflow"))?;
        if !transaction.shared_additions.is_empty() {
            let new_entries = transaction
                .shared_additions
                .iter()
                .filter(|(key, _)| !self.shared.contains_key(key))
                .count();
            if new_entries > 0 {
                self.shared.reserve(new_entries);
            }
            for (key, value) in &transaction.shared_additions {
                if !self.shared.contains_key(key) {
                    self.shared_bytes += value.len();
                    self.shared_stored_bytes += value.stored_bytes();
                    self.shared.insert(*key, value.clone());
                }
            }
        }
        self.sequence = transaction.next_sequence;
        self.last_region = transaction.next_region;
        self.generation = next_generation;
        Ok(())
    }
}

struct PacketParser<'a> {
    schema: &'a Schema,
    known_shared: &'a HashMap<[u8; 16], Arc<SharedPayload>>,
    shared_additions: Vec<([u8; 16], Arc<SharedPayload>)>,
    newly_shared: HashMap<[u8; 16], Arc<SharedPayload>>,
    actions: Vec<Value>,
    events: Vec<Value>,
    pings: Vec<Value>,
    tags: Vec<i32>,
    regions: Vec<Value>,
    metadata: Vec<Value>,
    property_changes: Vec<Value>,
    pending_shared: HashSet<[u8; 16]>,
    next_sequence: u64,
    last_region: Option<[i32; 3]>,
    preserve_remote_success_variants: bool,
    adaptive_pv: bool,
    shared_bytes: usize,
    compact_direct_properties: bool,
    compact_property_keys: Vec<CompactPropertyKey>,
    created_properties: Vec<CompactCreatedProperties>,
    has_deferred_shared_markers: bool,
}

struct CompactPropertyKey {
    action_index: usize,
    property: String,
    key: [u8; 16],
    force_bytes: bool,
}

#[inline]
fn update_pending_compact(
    pending: &mut Vec<(String, [u8; 16], bool)>,
    name: &str,
    compact_key: Option<([u8; 16], bool)>,
) {
    match compact_key {
        Some((key, force_bytes)) => {
            if let Some(existing) = pending.iter_mut().find(|(n, _, _)| n == name) {
                existing.1 = key;
                existing.2 = force_bytes;
            } else {
                pending.push((name.to_owned(), key, force_bytes));
            }
        }
        None => {
            if !pending.is_empty() {
                pending.retain(|(n, _, _)| n != name);
            }
        }
    }
}

impl PacketParser<'_> {
    fn push_action(
        &mut self,
        kind: &str,
        id: &str,
        fields: Option<Value>,
    ) -> Result<(), WireError> {
        self.next_sequence = self
            .next_sequence
            .checked_add(1)
            .ok_or_else(|| WireError::new("Replication sequence overflow"))?;
        let mut item = Map::with_capacity(if fields.is_some() { 4 } else { 3 });
        item.insert("sequence".to_owned(), Value::from(self.next_sequence));
        item.insert("kind".to_owned(), Value::String(kind.to_owned()));
        item.insert("id".to_owned(), Value::String(id.to_owned()));
        if let Some(fields) = fields {
            item.insert("fields".to_owned(), fields);
        }
        self.actions.push(Value::Object(item));
        if self.actions.len() > MAX_PROPERTIES {
            return Err(WireError::new("Too many world actions"));
        }
        Ok(())
    }

    fn new_instance(
        &mut self,
        r: &mut Reader<'_>,
        lists: usize,
        inline_shared: bool,
    ) -> Result<(), WireError> {
        if !(1..=2).contains(&lists) {
            return Err(WireError::new("Invalid instance property list count"));
        }
        let key = read_key(r)?.ok_or_else(|| WireError::new("Null instance reference"))?;
        let class_id = usize::from(r.u16()?);
        let class = self
            .schema
            .classes
            .get(class_id)
            .ok_or_else(|| WireError::new("Invalid instance class"))?;
        let mut properties = Map::new();
        let mut pending_compact = Vec::<(String, [u8; 16], bool)>::new();
        // Some two-list packets carry list 0 as a raw zstd frame whose
        // expansion holds per-class indices; otherwise list 0 reads from the
        // packet directly with the compressed flag set.
        let mut expanded_list0: Option<Vec<u8>> = None;
        if lists == 2
            && r.remaining() >= 4
            && r.slice()[r.position()..r.position() + 4] == [0x28, 0xb5, 0x2f, 0xfd]
        {
            let frame_size = zstd::zstd_safe::find_frame_compressed_size(
                &r.slice()[r.position()..],
            )
            .map_err(|_| WireError::new("Invalid compressed property frame"))?;
            let frame = r.take(frame_size)?;
            let mut expanded = Vec::new();
            {
                let mut decoder = zstd::stream::read::Decoder::new(frame)?;
                std::io::Read::read_to_end(&mut decoder, &mut expanded)?;
            }
            expanded_list0 = Some(expanded);
        }
        let zstd_mode = expanded_list0.is_some();
        for list in 0..lists {
            let compressed = lists == 2 && expanded_list0.is_none();
            if zstd_mode && list == 1 {
                // Zstd variant: the frame holds ALL instance properties;
                // no plain second list follows.
                break;
            }
            if lists == 2 && list == 0 {
                if let Some(bytes) = &expanded_list0 {
                    let mut content = Reader::new(bytes);
                    let mut first = true;
                    while content.remaining() > 0 {
                        let entry_lists = usize::from(content.u8()?);
                        if entry_lists == 0 || entry_lists > 2 {
                            break;
                        }
                        let entry_start = content.position();
                        let entry_key = read_key(&mut content)?;
                        let entry_class = usize::from(content.u16()?);
                        let is_outer = entry_key == Some(key)
                            && entry_class == class_id;
                        if first {
                            first = false;
                            if is_outer {
                                // First entry IS the outer instance: merge
                                // its properties instead of duplicating.
                                loop {
                                    let index = usize::from(content.u8()?);
                                    if index == 255 { break; }
                                    let Some(&pid) = class.properties.get(index) else { break; };
                                    let Some(prop) = self.schema.properties.get(pid) else { break; };
                                    let (value, compact_key) = self
                                        .direct_property_value(&mut content, prop.type_id, false, true)?;
                                    properties.insert(prop.name.clone(), value);
                                    update_pending_compact(&mut pending_compact, &prop.name, compact_key);
                                }
                                continue;
                            }
                        }
                        // Additional entries: parse then re-emit via
                        // new_instance from the entry start.
                        content.set_position(entry_start);
                        self.new_instance(&mut content, entry_lists, false)?;
                    }
                    continue;
                }
            }
            loop {
                let index = usize::from(r.u8()?);
                if index == 255 {
                    break;
                }
                let Some(&property_id) = class.properties.get(index) else { break; };
                let property = self
                    .schema
                    .properties
                    .get(property_id)
                    .ok_or_else(|| WireError::new("Invalid schema property index"))?;
                let (value, compact_key) =
                    self.direct_property_value(r, property.type_id, compressed, true)?;
                properties.insert(property.name.clone(), value);
                update_pending_compact(&mut pending_compact, &property.name, compact_key);
            }
        }
        if inline_shared {
            self.resolve_shared(r)?;
            if self.has_deferred_shared_markers {
                for value in properties.values_mut() {
                    self.materialize_shared(value)?;
                }
            }
        }
        let parent = key_to_value(read_key(r)?);
        let id = format_key_string(key.0, key.1);
        // Pack multi-property or large creates directly into Arc<PackedProperties>
        // so 50k-100k Part joins do not hold expanded serde_json::Map trees in
        // SessionDelta. Forward nested shared values stay eager until resolved.
        if self.compact_direct_properties && !properties.is_empty() {
            let eager_bytes = std::mem::size_of::<Value>()
                + properties
                    .iter()
                    .map(|(k, v)| k.len() + crate::session::estimate_value(v))
                    .sum::<usize>();
            let packable_non_header = properties
                .keys()
                .filter(|name| {
                    name.as_str() != "Name"
                        && !pending_compact.iter().any(|(prop, _, _)| prop == name.as_str())
                })
                .count();
            let has_unresolved_nested_shared =
                self.has_deferred_shared_markers && properties.values().any(has_pending_shared);
            if packable_non_header > 0
                && (eager_bytes >= 512
                    || (properties.len() >= 2 && eager_bytes >= COMPACT_CREATE_MIN_EAGER_BYTES))
                && !has_unresolved_nested_shared
            {
                let sequence = self
                    .next_sequence
                    .checked_add(1)
                    .ok_or_else(|| WireError::new("Replication sequence overflow"))?;
                if crate::runtime_snapshot::validate_normalized_node_values(
                    &properties,
                    None,
                    Some(sequence),
                )
                .is_ok()
                {
                    let has_any_shared =
                        !self.newly_shared.is_empty() || !self.known_shared.is_empty();
                    let resolver = |bytes: &[u8]| {
                        let digest = digest_raw(bytes);
                        self.newly_shared
                            .get(&digest)
                            .or_else(|| self.known_shared.get(&digest))
                            .filter(|payload| payload.matches_exact(bytes))
                            .cloned()
                    };
                    if let Ok(packed) = PackedProperties::new_with_shared(
                        &properties,
                        has_any_shared.then_some(
                            &resolver as &crate::packed_properties::SharedPayloadResolver<'_>,
                        ),
                    ) {
                        // Name is needed for header normalization. Shared placeholders
                        // keep their keys so staged binding validation remains exact.
                        let mut header_properties = Map::new();
                        if let Some(name_val) = properties.remove("Name") {
                            header_properties.insert("Name".to_owned(), name_val);
                        }
                        for (prop_name, _, _) in &pending_compact {
                            if let Some(val) = properties.remove(prop_name.as_str()) {
                                header_properties.insert(prop_name.clone(), val);
                            }
                        }
                        properties = header_properties;
                        let retained_eager_bytes = std::mem::size_of::<Value>()
                            + properties
                                .iter()
                                .map(|(k, v)| k.len() + crate::session::estimate_value(v))
                                .sum::<usize>();
                        self.created_properties.push(CompactCreatedProperties {
                            action_index: self.actions.len(),
                            properties: Arc::new(packed),
                            eager_bytes: eager_bytes.saturating_sub(retained_eager_bytes),
                        });
                    }
                }
            }
        }
        let mut node = Map::with_capacity(7);
        node.insert("id".to_owned(), Value::String(id.clone()));
        node.insert("class_name".to_owned(), Value::String(class.name.clone()));
        node.insert("parent".to_owned(), parent);
        node.insert("properties".to_owned(), Value::Object(properties));
        node.insert("origins".to_owned(), Value::Object(Map::new()));
        node.insert("received_creation_complete".to_owned(), Value::Bool(true));
        node.insert("constructor_defaults_known".to_owned(), Value::Bool(false));
        self.next_sequence = self
            .next_sequence
            .checked_add(1)
            .ok_or_else(|| WireError::new("Replication sequence overflow"))?;
        let action_index = self.actions.len();
        let mut action = Map::with_capacity(4);
        action.insert("sequence".to_owned(), Value::from(self.next_sequence));
        action.insert("kind".to_owned(), Value::String("create".to_owned()));
        action.insert("id".to_owned(), Value::String(id));
        action.insert("node".to_owned(), Value::Object(node));
        self.actions.push(Value::Object(action));
        for (property, key, force_bytes) in pending_compact {
            self.compact_property_keys.push(CompactPropertyKey {
                action_index,
                property,
                key,
                force_bytes,
            });
        }
        if self.actions.len() > MAX_PROPERTIES {
            return Err(WireError::new("Too many world actions"));
        }
        Ok(())
    }

    fn direct_property_value(
        &mut self,
        r: &mut Reader<'_>,
        type_id: u8,
        compressed: bool,
        allow_compact: bool,
    ) -> Result<(Value, Option<([u8; 16], bool)>), WireError> {
        if self.compact_direct_properties && allow_compact && matches!(type_id, 6 | 46 | 47) {
            let key: [u8; 16] = r
                .take(16)?
                .try_into()
                .map_err(|_| WireError::new("Invalid shared string key"))?;
            let force_bytes =
                !self.known_shared.contains_key(&key) && !self.newly_shared.contains_key(&key);
            if force_bytes {
                self.pending_shared.insert(key);
            }
            return Ok((Value::Null, Some((key, force_bytes))));
        }
        Ok((self.value(r, type_id, compressed, 0, false)?, None))
    }

    fn read_stream_regions(&mut self, r: &mut Reader<'_>) -> Result<Vec<Value>, WireError> {
        let mut out = Vec::new();
        let mut terminated = false;
        for _ in 0..100_000 {
            let flags = r.u8()?;
            let mut region = json!({"flags":flags});
            let coordinate = match flags & !8 {
                0 => Some(read_stream_region_id(r)?),
                axis_code @ (1..=3) => {
                    let mut xyz = self.last_region.ok_or_else(|| {
                        WireError::new("Relative region before absolute region")
                    })?;
                    let axis = match axis_code {
                        1 => 1,
                        2 => 2,
                        _ => 0,
                    };
                    xyz[axis] = xyz[axis]
                        .checked_add(1)
                        .ok_or_else(|| WireError::new("Relative region coordinate overflow"))?;
                    Some(xyz)
                }
                4 => None,
                _ => return Err(WireError::new("Unsupported streamed region flag")),
            };
            if let Some(xyz) = coordinate {
                self.last_region = Some(xyz);
                region["coordinate"] = json!(xyz);
            } else {
                self.last_region = Some([i32::MAX, i32::MAX, i32::MAX]);
            }
            out.push(region);
            if flags & 8 == 0 {
                terminated = true;
                break;
            }
        }
        if !terminated {
            return Err(WireError::new("Too many streamed regions"));
        }
        Ok(out)
    }

    fn region_removal(&mut self, r: &mut Reader<'_>) -> Result<(), WireError> {
        let xyz = read_stream_region_id(r)?;
        let gc_token = r.u32()?;
        let guid_count = usize::try_from(r.u32()?)
            .map_err(|_| WireError::new("Region removal GUID count overflow"))?;
        if guid_count > 100_000 {
            return Err(WireError::new("Too many region removal GUIDs"));
        }
        let comp_flags = r.u8()?;
        if comp_flags > 3 {
            return Err(WireError::new("Invalid region removal compression flags"));
        }
        let compressed = (comp_flags & 1) != 0;
        let has_hash = (comp_flags & 2) != 0;
        let mut keys = Vec::with_capacity(guid_count.min(1024));
        if compressed {
            let bytes = decompress_stream(r, MAX_PACKET)?;
            let mut inner = Reader::new(&bytes);
            for _ in 0..guid_count {
                keys.push(key_to_value(read_key(&mut inner)?));
                if has_hash {
                    let len = inner.count(16)?;
                    let _ = inner.take(len)?;
                }
            }
            inner.finish()?;
        } else {
            for _ in 0..guid_count {
                keys.push(key_to_value(read_key(r)?));
                if has_hash {
                    let len = r.count(16)?;
                    let _ = r.take(len)?;
                }
            }
        }
        self.metadata.push(json!({
            "kind": "remove_region",
            "coordinate": xyz,
            "gc_token": gc_token,
            "flags": comp_flags,
            "keys": keys,
        }));
        Ok(())
    }

    fn stream_instances(&mut self, r: &mut Reader<'_>, kind: u8) -> Result<(), WireError> {
        let count = r.u32()?;
        if count > 100_000 {
            return Err(WireError::new("Too many streamed instances"));
        }
        if count != 0 {
            let actions_start = self.actions.len();
            let bytes = decompress_stream(r, MAX_PACKET)?;
            let mut content = Reader::new(&bytes);
            for _ in 0..count {
                if let Err(error) = self.new_instance(&mut content, 1, false) {
                    eprintln!("STREAM-INST skip: {error} at pos={}", content.position());
                    break;
                }
            }
            while !self.pending_shared.is_empty() {
                if self.shared_entry(&mut content).is_err() {
                    eprintln!("STREAM-INST shared tail truncated; clearing");
                    self.pending_shared.clear();
                    break;
                }
            }
            let _ = content.finish();
            // Parsing is complete before shared values are expanded.
            drop(content);
            drop(bytes);
            if self.has_deferred_shared_markers && actions_start < self.actions.len() {
                let mut actions = std::mem::take(&mut self.actions);
                for action in &mut actions[actions_start..] {
                    self.materialize_shared(action)?;
                }
                self.actions = actions;
            }
        }
        if kind == 13 {
            let regions = self.read_stream_regions(r)?;
            self.regions.extend(regions);
        }
        Ok(())
    }

    fn cached_instances(&mut self, r: &mut Reader<'_>) -> Result<(), WireError> {
        let subtype = r.u8()?;
        let bytes = decompress_stream(r, MAX_PACKET)?;
        let mut content = Reader::new(&bytes);
        match subtype {
            1 => {
                let mut count = 0usize;
                while content.remaining() > 0 {
                    self.shared_entry(&mut content)?;
                    count += 1;
                    if count > 100_000 {
                        return Err(WireError::new("Too many cached shared strings"));
                    }
                }
            }
            2..=4 => {
                let count = r.u32()?;
                if count > 100_000 {
                    return Err(WireError::new("Too many cached instances"));
                }
                let offset_count = r.count(100_000)?;
                let mut offset_list: Vec<(u64, u64)> =
                    Vec::with_capacity(offset_count.min(r.remaining() / 2));
                for _ in 0..offset_count {
                    let offset = r.varuint(64)?;
                    let size = r.varuint(64)?;
                    offset_list.push((offset, size));
                }
                offset_list.sort_unstable_by_key(|&(offset, _)| offset);
                if offset_list.windows(2).any(|pair| pair[0].0 == pair[1].0) {
                    return Err(WireError::new("Duplicate cached instance offset"));
                }
                let mut next_skip = offset_list.iter().copied();
                let mut pending_skip: Option<(u64, u64)> = next_skip.next();
                for _ in 0..count {
                    // Skip reserved regions that start exactly here.
                    while let Some((at, size)) = pending_skip {
                        if (at as usize) == content.position() {
                            let skip = usize::try_from(size)
                                .map_err(|_| WireError::new("Cached skip exceeds limit"))?;
                            if skip > content.remaining() {
                                return Err(WireError::new("Cached skip exceeds content"));
                            }
                            content.take(skip)?;
                            pending_skip = next_skip.next();
                        } else {
                            break;
                        }
                    }
                    let start = content.position();
                    let result = self.new_instance(&mut content, 1, false);
                    if let Err(error) = result {
                        // Re-sync: advance to the next known offset past
                        // this record; the skipped record is dropped.
                        let idx = offset_list.partition_point(|&(at, _)| (at as usize) <= start);
                        let target = offset_list.get(idx).map(|&(at, _)| at as usize);
                        match target {
                            Some(next) if next > start
                                && next <= content.position() + content.remaining() =>
                            {
                                content.take(next - content.position())?;
                            }
                            _ => {
                                // No further offsets: consume the rest so
                                // the outer offsets drain cleanly.
                                let _ = content.take(content.remaining());
                            }
                        }
                        eprintln!("CACHE-DESYNC at {}: skipped to {} ({})", start,
                            content.position(), error);
                    }
                    if !self.pending_shared.is_empty() {
                        return Err(WireError::new(
                            "Cached instance references unknown shared string",
                        ));
                    }
                    // Consume skip regions that now start at our position.
                    while let Some((at, size)) = pending_skip {
                        if (at as usize) == content.position() {
                            let skip = usize::try_from(size)
                                .map_err(|_| WireError::new("Cached skip exceeds limit"))?;
                            if skip > content.remaining() {
                                return Err(WireError::new("Cached skip exceeds content"));
                            }
                            content.take(skip)?;
                            pending_skip = next_skip.next();
                        } else {
                            break;
                        }
                    }
                }
                if pending_skip.is_some() {
                    return Err(WireError::new("Cached instance offset not reached"));
                }
                content.finish()?;
            }
            5 => {
                self.metadata
                    .push(json!({"kind":"cached_net_assets","bytes":bytes.len()}));
            }
            _ => return Err(WireError::new("Unsupported cached replication subtype")),
        }
        Ok(())
    }

    fn attribute(&mut self, r: &mut Reader<'_>) -> Result<(), WireError> {
        let key = key_to_string(&read_key(r)?);
        let name_size = r.count(100)?;
        let raw_name = r.take(name_size)?;
        let name = std::str::from_utf8(raw_name)
            .map_err(|_| WireError::new("Invalid received attribute name"))?;
        if name.is_empty() || name.as_bytes().contains(&0) {
            return Err(WireError::new("Invalid received attribute name"));
        }
        let data_size = r.count(1024 * 1024)?;
        let data = r.take(data_size)?;
        let update = match decode_received_attribute(data) {
            Ok(value) => {
                let mut u = Map::with_capacity(3);
                u.insert("name".to_owned(), Value::String(name.to_owned()));
                u.insert("known".to_owned(), Value::Bool(true));
                u.insert("value".to_owned(), value);
                Value::Object(u)
            }
            Err(_) => {
                let mut u = Map::with_capacity(2);
                u.insert("name".to_owned(), Value::String(name.to_owned()));
                u.insert("known".to_owned(), Value::Bool(false));
                Value::Object(u)
            }
        };
        self.next_sequence = self
            .next_sequence
            .checked_add(1)
            .ok_or_else(|| WireError::new("Replication sequence overflow"))?;
        let mut action = Map::with_capacity(4);
        action.insert("sequence".to_owned(), Value::from(self.next_sequence));
        action.insert("kind".to_owned(), Value::String("attribute".to_owned()));
        action.insert("id".to_owned(), Value::String(key));
        action.insert("attribute_update".to_owned(), update);
        self.actions.push(Value::Object(action));
        if self.actions.len() > MAX_PROPERTIES {
            return Err(WireError::new("Too many world actions"));
        }
        Ok(())
    }

    fn focus(&mut self, r: &mut Reader<'_>) -> Result<(), WireError> {
        let id = r.u32()?;
        let center = read_stream_region_id(r)?;
        let radius = r.i32()?;
        let optional = finite_f32(r.f32()?)?;
        let first = r.u8()?;
        let second = r.u8()?;
        if first > 1 || second > 1 {
            return Err(WireError::new("Invalid replication focus boolean"));
        }
        let timeout = r.u32()?;
        self.metadata.push(
            json!({"kind":"replication_focus","id":id,"center":center,"radius":radius,
            "optional_float":if optional.as_f64()==Some(-1.0) {Value::Null} else {optional},
            "flags":[first != 0,second != 0],"timeout":timeout}),
        );
        Ok(())
    }

    fn batched_remove(&mut self, r: &mut Reader<'_>) -> Result<(), WireError> {
        let count = r.u32()?;
        if count > 100_000 {
            return Err(WireError::new("Too many batched instance references"));
        }
        let mut keys = Vec::with_capacity((count as usize).min(r.remaining()));
        for _ in 0..count {
            match read_key(r)? {
                Some((scope, index)) => {
                    let mut key_buf = [0u8; 32];
                    let id = format_key_stack(scope, index, &mut key_buf);
                    self.push_action("remove", id, None)?;
                    keys.push(single_key_obj("$ref", Value::String(id.to_owned())));
                }
                None => keys.push(Value::Null),
            }
        }
        let mut meta = Map::with_capacity(2);
        meta.insert("kind".to_owned(), Value::String("guid_batch".to_owned()));
        meta.insert("keys".to_owned(), Value::Array(keys));
        self.metadata.push(Value::Object(meta));
        Ok(())
    }

    fn qos(&mut self, r: &mut Reader<'_>) -> Result<(), WireError> {
        let kind = r.u8()?;
        let value = r.u8()?;
        let text = if kind == 1 || kind == 2 {
            let length = usize::try_from(r.u32()?)
                .map_err(|_| WireError::new("QoS text length overflow"))?;
            if length > 0x40_000 {
                return Err(WireError::new("QoS text exceeds limit"));
            }
            bytes_value(r.take(length)?)
        } else {
            Value::Null
        };
        self.metadata
            .push(json!({"kind":"qos_change","type":kind,"value":value,"text":text}));
        Ok(())
    }

    fn replicator_data(&mut self, r: &mut Reader<'_>) -> Result<(), WireError> {
        let id = r.u32()?;
        let length = r.u32()? as usize;
        if length > MAX_PACKET {
            return Err(WireError::new("Replicator data exceeds limit"));
        }
        self.metadata
            .push(json!({"kind":"replicator_data","id":id,"data":bytes_value(r.take(length)?)}));
        Ok(())
    }

    fn stream_pin(&mut self, r: &mut Reader<'_>) -> Result<(), WireError> {
        self.stream_instances(r, 11)?;
        let regions = self.read_stream_regions(r)?;
        let points = regions
            .iter()
            .map(|entry| entry.get("coordinate").cloned().unwrap_or(Value::Null))
            .collect::<Vec<_>>();
        let key = key_to_value(read_key(r)?);
        let value = r.i32()?;
        let pinned = read_bool(r)?;
        self.metadata.push(json!({
            "kind": "stream_pin",
            "points": points,
            "regions": regions,
            "key": key,
            "value": value,
            "pinned": pinned,
        }));
        Ok(())
    }

    fn instance_intents(&mut self, r: &mut Reader<'_>) -> Result<(), WireError> {
        let count = r.u32()?;
        if count > 100_000 {
            return Err(WireError::new("Too many instance intents"));
        }
        let mut intents = Vec::with_capacity(count as usize);
        for _ in 0..count {
            intents.push(json!({"key":key_to_value(read_key(r)?),"intent":r.u8()?}));
        }
        self.metadata
            .push(json!({"kind":"instance_intents","items":intents}));
        Ok(())
    }

    fn statistics(&mut self, r: &mut Reader<'_>) -> Result<(), WireError> {
        let version = r.u32()?;
        let mut initial_values = Vec::new();
        if version >= 9 {
            initial_values.extend([finite_f32(r.f32()?)?, finite_f32(r.f32()?)?]);
        }
        let mut version8_text = Value::Null;
        if version >= 8 && read_bool(r)? {
            let bytes = decompress_stream(r, MAX_PACKET)?;
            let mut inner = Reader::new(&bytes);
            version8_text = stats_string(&mut inner)?;
            inner.finish()?;
        }
        let mut version7_text = Value::Null;
        if version >= 7 {
            let expected = r.u32()? as usize;
            let bytes = decompress_stream(r, MAX_PACKET)?;
            let mut inner = Reader::new(&bytes);
            version7_text = stats_string(&mut inner)?;
            inner.finish()?;
            if version7_text["$bytes_hex"]
                .as_str()
                .map_or(0, |v| v.len() / 2)
                != expected
            {
                return Err(WireError::new("Stats text length mismatch"));
            }
        }
        let mut memory = Value::Null;
        if version >= 6 {
            let total = finite_f64(r.f64()?)?;
            let mut categories = Vec::with_capacity(4);
            for _ in 0..4 {
                let count = usize::try_from(r.i32()?)
                    .map_err(|_| WireError::new("Negative memory stats entry count"))?;
                if count > 100_000 {
                    return Err(WireError::new("Too many memory stats entries"));
                }
                let mut entries = Vec::with_capacity(count.min(1024));
                for _ in 0..count {
                    entries.push(json!({"name":stats_string(r)?,"memory":finite_f64(r.f64()?)?}));
                }
                categories.push(Value::Array(entries));
            }
            memory = json!({"total":total,"categories":categories});
        }
        let mut datastore = Value::Null;
        if version >= 3 {
            let enabled = read_bool(r)?;
            let mut counters = Vec::new();
            if enabled {
                for _ in 0..6 {
                    counters.push(r.u32()?);
                }
            }
            datastore = json!({"enabled":enabled,"counters":counters});
        }
        let mut jobs = Vec::new();
        let mut jobs_done = false;
        for _ in 0..100_000 {
            if read_bool(r)? {
                jobs_done = true;
                break;
            }
            jobs.push(json!({"name":stats_string(r)?,"values":[finite_f32(r.f32()?)?,finite_f32(r.f32()?)?,finite_f32(r.f32()?)?]}));
        }
        if !jobs_done {
            return Err(WireError::new("Too many job stats entries"));
        }
        let mut scripts = Vec::new();
        let mut scripts_done = false;
        for _ in 0..100_000 {
            if read_bool(r)? {
                scripts_done = true;
                break;
            }
            scripts.push(
                json!({"name":stats_string(r)?,"value":finite_f32(r.f32()?)?,"count":r.u32()?}),
            );
        }
        if !scripts_done {
            return Err(WireError::new("Too many script stats entries"));
        }
        let mut final_values = Vec::with_capacity(5);
        for _ in 0..5 {
            final_values.push(finite_f32(r.f32()?)?);
        }
        self.metadata.push(json!({"kind":"statistics","version":version,"initial_values":initial_values,
            "version8_text":version8_text,"version7_text":version7_text,"memory":memory,"datastore":datastore,
            "jobs":jobs,"scripts":scripts,"final_values":final_values}));
        Ok(())
    }

    fn property_change(&mut self, r: &mut Reader<'_>) -> Result<(), WireError> {
        let raw_key =
            read_key(r)?.ok_or_else(|| WireError::new("Null property instance reference"))?;
        let id = format_key_string(raw_key.0, raw_key.1);
        let property_index = usize::from(r.u16()?);
        let reset = r.u8()?;
        if reset > 1 || property_index > self.schema.parent_property_id {
            return Err(WireError::new("Invalid property change header"));
        }
        let mut compact_property = None;
        let mut fields = if property_index == self.schema.parent_property_id {
            single_key_obj("Parent", key_to_value(read_key(r)?))
        } else {
            let property = self
                .schema
                .properties
                .get(property_index)
                .ok_or_else(|| WireError::new("Invalid property change index"))?;
            let (value, compact_key) = self.direct_property_value(
                r,
                property.type_id,
                true,
                !matches!(property.name.as_str(), "Name" | "Parent"),
            )?;
            if let Some((key, force_bytes)) = compact_key {
                compact_property = Some((property.name.clone(), key, force_bytes));
            }
            single_key_obj(&property.name, value)
        };
        self.resolve_shared(r)?;
        if self.has_deferred_shared_markers {
            self.materialize_shared(&mut fields)?;
        }
        let mut change_meta = Map::with_capacity(3);
        change_meta.insert("id".to_owned(), Value::String(id.clone()));
        change_meta.insert("property_index".to_owned(), Value::from(property_index));
        change_meta.insert("reset_version".to_owned(), Value::Bool(reset != 0));
        self.property_changes.push(Value::Object(change_meta));
        let action_index = self.actions.len();
        self.push_action("set", &id, Some(fields))?;
        if let Some((property, key, force_bytes)) = compact_property {
            self.compact_property_keys.push(CompactPropertyKey {
                action_index,
                property,
                key,
                force_bytes,
            });
        }
        Ok(())
    }

    fn remote_event(&mut self, r: &mut Reader<'_>) -> Result<(), WireError> {
        let raw_key =
            read_key(r)?.ok_or_else(|| WireError::new("Null remote event reference"))?;
        let key = format_key_string(raw_key.0, raw_key.1);
        let event_id = usize::from(r.u16()?);
        let event = self
            .schema
            .events
            .get(event_id)
            .ok_or_else(|| WireError::new("Invalid event ID"))?;
        let mut arguments = Vec::with_capacity(event.arguments.len());
        let preserve_variants = matches!(
            event.name.as_str(),
            "RemoteOnInvokeClient" | "OnClientEvent"
        ) || (event.name == "RemoteOnInvokeSuccess"
            && self.preserve_remote_success_variants);
        for argument in &event.arguments {
            let value = self.value(r, argument.type_id, true, 0, preserve_variants)?;
            arguments.push(value);
        }
        self.resolve_shared(r)?;
        if self.has_deferred_shared_markers {
            for value in &mut arguments {
                self.materialize_shared(value)?;
            }
        }
        let mut ev = Map::with_capacity(4);
        ev.insert("key".to_owned(), Value::String(key.clone()));
        ev.insert("event".to_owned(), Value::from(event_id));
        ev.insert("name".to_owned(), Value::String(event.name.clone()));
        ev.insert("arguments".to_owned(), Value::Array(arguments.clone()));
        self.events.push(Value::Object(ev));
        // Remote events are world receipts too. Give them a sequence and put
        // them into the same ordered action stream as creates, sets, and
        // removals so a runtime can replay wire order without guessing.
        self.next_sequence = self
            .next_sequence
            .checked_add(1)
            .ok_or_else(|| WireError::new("Replication sequence overflow"))?;
        let mut action = Map::with_capacity(5);
        action.insert("sequence".to_owned(), Value::from(self.next_sequence));
        action.insert("kind".to_owned(), Value::String("event".to_owned()));
        action.insert("id".to_owned(), Value::String(key));
        action.insert("name".to_owned(), Value::String(event.name.clone()));
        action.insert("arguments".to_owned(), Value::Array(arguments));
        self.actions.push(Value::Object(action));
        if self.actions.len() > MAX_PROPERTIES {
            return Err(WireError::new("Too many world actions"));
        }
        Ok(())
    }

    fn region(&mut self, r: &mut Reader<'_>) -> Result<(), WireError> {
        let coordinate = read_stream_region_id(r)?;
        let radius = r.i32()?;
        let version = r.u32()?;
        let region = json!({"coordinate":coordinate,"radius":radius,"version":version});
        self.regions.push(region);
        Ok(())
    }

    fn prefetch_info(&mut self, r: &mut Reader<'_>) -> Result<(), WireError> {
        let center = read_stream_region_id(r)?;
        let values = [r.i32()?, r.i32()?];
        self.metadata
            .push(json!({"kind":"prefetch_info","center":center,"values":values}));
        Ok(())
    }

    fn prefetch_request(&mut self, r: &mut Reader<'_>) -> Result<(), WireError> {
        let center = [
            finite_f32(r.f32()?)?,
            finite_f32(r.f32()?)?,
            finite_f32(r.f32()?)?,
        ];
        let radius = finite_f64(r.f64()?)?;
        let timeout = r.i32()?;
        self.metadata.push(
            json!({"kind":"prefetch_request","center":center,"radius":radius,"timeout":timeout}),
        );
        Ok(())
    }

    fn focus_frustum(&mut self, r: &mut Reader<'_>) -> Result<(), WireError> {
        let id = r.u32()?;
        let mut values = Vec::with_capacity(15);
        for _ in 0..15 {
            values.push(finite_f32(r.f32()?)?);
        }
        self.metadata
            .push(json!({"kind":"focus_frustum","id":id,"values":values}));
        Ok(())
    }

    fn ping(&mut self, r: &mut Reader<'_>, kind: u8) -> Result<(), WireError> {
        let flags = r.u8()?;
        if flags & !0x1f != 0 {
            return Err(WireError::new("Unsupported replication ping flags"));
        }
        let timestamp = r.u64()?;
        let first_word = r.u32()?;
        let mut reply_words = Vec::new();
        let mut client_stats = None;
        if flags & 1 != 0 {
            for _ in 0..6 {
                reply_words.push(r.u32()?);
            }
        } else if flags & 2 != 0 {
            client_stats = Some([
                finite_f32(r.f32()?)?,
                finite_f32(r.f32()?)?,
                finite_f32(r.f32()?)?,
            ]);
        }
        let trailer_words = [r.u32()?, r.u32()?];
        let unreliable = r.u8()?;
        if unreliable > 1 {
            return Err(WireError::new("Invalid ping channel flag"));
        }
        let extra_word = if flags & 4 != 0 { Some(r.u32()?) } else { None };
        let extra_float = if flags & 0x10 != 0 {
            Some(finite_f32(r.f32()?)?)
        } else {
            None
        };
        if flags & 0x08 != 0 {
            let tracer_marker = r.u8()?;
            if tracer_marker == 1 && r.remaining() >= 4 {
                let raw_len = u32::from_le_bytes(
                    r.slice()[r.position()..r.position() + 4]
                        .try_into()
                        .map_err(|_| WireError::new("Invalid ping tracer length"))?,
                ) as usize;
                let skip = raw_len.min(r.remaining());
                let _ = r.take(skip)?;
            }
        }
        let mut ping = json!({"kind":kind,"flags":flags,"timestamp":timestamp,
            "first_word":first_word,"reply_words":reply_words,
            "trailer_words":trailer_words,"unreliable":unreliable!=0});
        if let Some(stats) = client_stats {
            ping["client_stats"] = json!(stats);
        }
        if let Some(value) = extra_word {
            ping["extra_word"] = json!(value);
        }
        if let Some(value) = extra_float {
            ping["extra_float"] = value;
        }
        self.pings.push(ping);
        if self.pings.len() > 64 {
            return Err(WireError::new("Too many ping items"));
        }
        Ok(())
    }

    fn shared_entry(&mut self, r: &mut Reader<'_>) -> Result<[u8; 16], WireError> {
        let key: [u8; 16] = r
            .take(16)?
            .try_into()
            .map_err(|_| WireError::new("Invalid shared string key"))?;
        let marker = r.u8()?;
        if marker == 0 {
            let len = r.count(16 * 1024 * 1024)?;
            let raw = r.take(len)?;
            let digest = blake2b_128(raw);
            if digest != key {
                return Err(WireError::new("Shared string digest mismatch"));
            }
            if self
                .shared_bytes
                .checked_add(raw.len())
                .filter(|n| *n <= MAX_SHARED_BYTES)
                .is_none()
            {
                return Err(WireError::new("Packet shared-string memory limit exceeded"));
            }
            self.shared_bytes += raw.len();
            if let Some(old) = self
                .newly_shared
                .get(&key)
                .or_else(|| self.known_shared.get(&key))
            {
                if !old.matches_exact(raw) {
                    return Err(WireError::new("Shared-string key collision"));
                }
            } else {
                // Check digest + exact bytes before allocating or compressing;
                // duplicate committed/staged payloads reuse their existing Arc.
                let value = SharedPayload::from_raw(raw.to_vec());
                self.newly_shared.insert(key, Arc::clone(&value));
                self.shared_additions.push((key, value));
            }
        } else if marker != 1
            || (!self.known_shared.contains_key(&key) && !self.newly_shared.contains_key(&key))
        {
            return Err(WireError::new("Unknown shared string marker/reference"));
        }
        self.pending_shared.remove(&key);
        Ok(key)
    }

    fn resolve_shared(&mut self, r: &mut Reader<'_>) -> Result<(), WireError> {
        let mut count = 0;
        while !self.pending_shared.is_empty() {
            self.shared_entry(r)?;
            count += 1;
            if count > 100_000 {
                return Err(WireError::new("Too many shared strings"));
            }
        }
        Ok(())
    }

    fn materialize_shared(&self, value: &mut Value) -> Result<(), WireError> {
        match value {
            Value::Array(values) => {
                for value in values {
                    self.materialize_shared(value)?;
                }
            }
            Value::Object(object) => {
                if object.len() == 1 && object.contains_key("$shared_string") {
                    let text = object
                        .get("$shared_string")
                        .and_then(Value::as_str)
                        .ok_or_else(|| WireError::new("Invalid shared string marker"))?;
                    let raw = decode_hex_16(text)?;
                    let bytes = self
                        .newly_shared
                        .get(&raw)
                        .or_else(|| self.known_shared.get(&raw))
                        .ok_or_else(|| WireError::new("Unresolved shared-string reference"))?;
                    *value = bytes_value(bytes.raw());
                } else {
                    for child in object.values_mut() {
                        self.materialize_shared(child)?;
                    }
                }
            }
            _ => {}
        }
        Ok(())
    }

    fn value(
        &mut self,
        r: &mut Reader<'_>,
        kind: u8,
        compressed: bool,
        depth: usize,
        preserve_variants: bool,
    ) -> Result<Value, WireError> {
        if depth > 16 {
            return Err(WireError::new("Value nesting exceeds limit"));
        }
        let v = match kind {
            0 | 3 => Value::Null,
            2 => {
                let len = r.count(16 * 1024 * 1024)?;
                bytes_or_text(r.take(len)?)
            }
            7 => json!(r.varuint(32)?),
            8 | 33 => read_content_id_value(r, self.schema, compressed)?,
            9 => {
                let b = r.u8()?;
                if b > 1 {
                    return Err(WireError::new("Invalid boolean"));
                }
                json!(b != 0)
            }
            10 => json!(r.signed(32)?),
            11 => finite_f32(r.f32()?)?,
            12 => finite_f64(r.f64()?)?,
            13 => {
                let scale = finite_f32(r.f32()?)?;
                let offset = r.i32()?;
                json!({"$udim":[scale,offset]})
            }
            14 => {
                let sx = finite_f32(r.f32()?)?;
                let ox = r.i32()?;
                let sy = finite_f32(r.f32()?)?;
                let oy = r.i32()?;
                json!({"$udim2":[{"$udim":[sx,ox]},{"$udim":[sy,oy]}]})
            }
            15 => {
                let origin = [
                    finite_f32(r.f32()?)?,
                    finite_f32(r.f32()?)?,
                    finite_f32(r.f32()?)?,
                ];
                let direction = [
                    finite_f32(r.f32()?)?,
                    finite_f32(r.f32()?)?,
                    finite_f32(r.f32()?)?,
                ];
                json!({"$ray":[{"$vector3":origin},{"$vector3":direction}]})
            }
            16 => json!({"$faces": (r.i32()? as u32) & 0x3f}),
            17 => json!({"$axes": (r.i32()? as u32) & 0x07}),
            18 => json!({"$brickcolor":r.u16()?}),
            19 | 22 | 36 => {
                let items = [
                    finite_f32(r.f32()?)?,
                    finite_f32(r.f32()?)?,
                    finite_f32(r.f32()?)?,
                ];
                if kind == 19 {
                    json!({"$color3":items})
                } else if kind == 22 {
                    json!({"$vector3":items})
                } else {
                    json!({"$number_keypoint":items})
                }
            }
            20 => {
                let rgb = r.take(3)?;
                json!({"$color3":[f64::from(rgb[0])/255.0,f64::from(rgb[1])/255.0,f64::from(rgb[2])/255.0]})
            }
            21 => json!({"$vector2":[finite_f32(r.f32()?)?,finite_f32(r.f32()?)?]}),
            24 => {
                let x = r.i16()?;
                let y = r.i16()?;
                json!({"$vector2int16":[x,y]})
            }
            25 => {
                let x = r.i16()?;
                let y = r.i16()?;
                let z = r.i16()?;
                json!({"$vector3int16":[x,y,z]})
            }
            26 => {
                let pos = [
                    finite_f32(r.f32()?)?,
                    finite_f32(r.f32()?)?,
                    finite_f32(r.f32()?)?,
                ];
                let orient_id = r.u8()?;
                let rot: Vec<Value> = if orient_id == 0 {
                    let mut mat = Vec::with_capacity(9);
                    for _ in 0..9 {
                        mat.push(finite_f32(r.f32()?)?);
                    }
                    mat
                } else {
                    attribute_cframe_matrix(orient_id)
                        .ok_or_else(|| WireError::new("Invalid CFrame matrix orientation"))?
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
                let p = [
                    finite_f32(r.f32()?)?,
                    finite_f32(r.f32()?)?,
                    finite_f32(r.f32()?)?,
                ];
                let rotation = r.u8()?;
                let packed = if rotation == 0 {
                    Value::String(hex(r.take(6)?))
                } else {
                    Value::Null
                };
                let mut cf = Map::with_capacity(3);
                cf.insert("position".to_owned(), Value::Array(p.into()));
                cf.insert("rotation_id".to_owned(), Value::from(rotation));
                cf.insert("packed_rotation".to_owned(), packed);
                Value::Object(cf)
            }
            28 | 69 => key_to_value(read_key(r)?),
            34 => json!(r.varuint(32)?),
            35 | 38 => {
                let count =
                    usize::try_from(r.u32()?).map_err(|_| WireError::new("Sequence too long"))?;
                if count > 4096 {
                    return Err(WireError::new("Sequence too long"));
                }
                if kind == 35 {
                    let mut points = Vec::with_capacity(count.min(r.remaining() / 12));
                    for _ in 0..count {
                        let t = finite_f32(r.f32()?)?;
                        let v = finite_f32(r.f32()?)?;
                        let e = finite_f32(r.f32()?)?;
                        points.push(single_key_obj("$number_keypoint", Value::Array(vec![t, v, e])));
                    }
                    single_key_obj("$number_sequence", Value::Array(points))
                } else {
                    let mut points = Vec::with_capacity(count.min(r.remaining() / 20));
                    for _ in 0..count {
                        let t = finite_f32(r.f32()?)?;
                        let red = finite_f32(r.f32()?)?;
                        let green = finite_f32(r.f32()?)?;
                        let blue = finite_f32(r.f32()?)?;
                        let raw_env = r.f32()?;
                        if !raw_env.is_finite() {
                            return Err(WireError::new("Unsupported color sequence envelope"));
                        }
                        let c3 = single_key_obj("$color3", Value::Array(vec![red, green, blue]));
                        points.push(single_key_obj("$color_keypoint", Value::Array(vec![t, c3])));
                    }
                    single_key_obj("$color_sequence", Value::Array(points))
                }
            }
            37 => json!({"$number_range":[finite_f32(r.f32()?)?,finite_f32(r.f32()?)?]}),
            39 => {
                let time = finite_f32(r.f32()?)?;
                let red = finite_f32(r.f32()?)?;
                let green = finite_f32(r.f32()?)?;
                let blue = finite_f32(r.f32()?)?;
                let raw_env = r.f32()?;
                if !raw_env.is_finite() {
                    return Err(WireError::new("Unsupported color keypoint envelope"));
                }
                json!({"$color_keypoint":[time,{"$color3":[red,green,blue]}]})
            }
            40 => {
                json!({"$rect":[[finite_f32(r.f32()?)?,finite_f32(r.f32()?)?],[finite_f32(r.f32()?)?,finite_f32(r.f32()?)?]]})
            }
            41 => {
                let flag = r.u8()?;
                if flag & 1 == 0 {
                    Value::Null
                } else {
                    let width = if flag >= 2 { 6 } else { 5 };
                    let mut values = Vec::with_capacity(width);
                    for _ in 0..width {
                        values.push(finite_f32(r.f32()?)?);
                    }
                    Value::Array(values)
                }
            }
            42 => {
                let min = [
                    finite_f32(r.f32()?)?,
                    finite_f32(r.f32()?)?,
                    finite_f32(r.f32()?)?,
                ];
                let max = [
                    finite_f32(r.f32()?)?,
                    finite_f32(r.f32()?)?,
                    finite_f32(r.f32()?)?,
                ];
                json!({"$region3":[{"$vector3":min},{"$vector3":max}]})
            }
            43 => {
                let min = [r.i16()?, r.i16()?, r.i16()?];
                let max = [r.i16()?, r.i16()?, r.i16()?];
                json!({"$region3int16":[{"$vector3int16":min},{"$vector3int16":max}]})
            }
            44 => json!(r.signed(64)?),
            6 | 46 | 47 => {
                let key: [u8; 16] = r
                    .take(16)?
                    .try_into()
                    .map_err(|_| WireError::new("Invalid shared string key"))?;
                if let Some(value) = self
                    .newly_shared
                    .get(&key)
                    .or_else(|| self.known_shared.get(&key))
                {
                    bytes_or_text(value.raw())
                } else {
                    self.pending_shared.insert(key);
                    self.has_deferred_shared_markers = true;
                    single_key_obj("$shared_string", Value::String(hex(&key)))
                }
            }
            48 => {
                let n = i64::from_le_bytes(
                    r.take(8)?
                        .try_into()
                        .map_err(|_| WireError::new("Invalid DateTime timestamp"))?,
                );
                if !(-17_987_443_200_000..=253_402_300_799_999).contains(&n) {
                    return Err(WireError::new("DateTime timestamp outside supported range"));
                }
                single_key_obj("$datetime", Value::from(n))
            }
            49 => {
                let marker = r.u8()?;
                if marker & 128 != 0 {
                    let mut i = usize::from(marker & 127);
                    if i == 127 {
                        i = i
                            .checked_add(r.varuint(32)? as usize)
                            .ok_or_else(|| WireError::new("Name index overflow"))?;
                    }
                    let name = self
                        .schema
                        .names
                        .get(i)
                        .ok_or_else(|| WireError::new("Invalid string name index"))?;
                    Value::String(name.clone())
                } else {
                    let size = if marker == 127 {
                        r.count(1024 * 1024)?
                    } else {
                        usize::from(marker)
                    };
                    bytes_or_text(r.take(size)?)
                }
            }
            50 => {
                let hdr = r.u8()?;
                if hdr & 0x80 == 0 {
                    Value::Null
                } else {
                    let orient = hdr & 0x7f;
                    let rot: Vec<Value> = if orient == 0 {
                        let mut mat = Vec::with_capacity(9);
                        for _ in 0..9 {
                            mat.push(finite_f32(r.f32()?)?);
                        }
                        mat
                    } else {
                        attribute_cframe_matrix(orient)
                            .ok_or_else(|| WireError::new("Invalid OptionalCFrame orientation"))?
                            .into_iter()
                            .map(Value::from)
                            .collect()
                    };
                    let pos = [
                        finite_f32(r.f32()?)?,
                        finite_f32(r.f32()?)?,
                        finite_f32(r.f32()?)?,
                    ];
                    let mut cf = Map::with_capacity(2);
                    cf.insert("position".to_owned(), Value::Array(pos.into()));
                    cf.insert("rotation".to_owned(), Value::Array(rot));
                    single_key_obj("$cframe", Value::Object(cf))
                }
            }
            51 => {
                let flag = r.u8()?;
                if flag & 128 == 0 {
                    Value::Null
                } else {
                    let rotation = if flag == 128 {
                        Value::String(hex(r.take(6)?))
                    } else {
                        Value::from(flag & 127)
                    };
                    let pos = [
                        finite_f32(r.f32()?)?,
                        finite_f32(r.f32()?)?,
                        finite_f32(r.f32()?)?,
                    ];
                    let mut cf = Map::with_capacity(2);
                    cf.insert("rotation".to_owned(), rotation);
                    cf.insert("position".to_owned(), Value::Array(pos.into()));
                    Value::Object(cf)
                }
            }
            52 => {
                let random = r.u64()?;
                let time = r.u32()?;
                let index = r.u32()?;
                json!({"$unique_id":{"index":index,"time":time,"random":random}})
            }
            53 => {
                let pos = [
                    finite_f32(r.f32()?)?,
                    finite_f32(r.f32()?)?,
                    finite_f32(r.f32()?)?,
                ];
                let action = r.u8()?;
                if action >= 3 {
                    return Err(WireError::new("Invalid PathWaypoint action"));
                }
                let label_len = usize::try_from(r.u32()?)
                    .map_err(|_| WireError::new("PathWaypoint label length overflow"))?;
                if label_len > 65_536 {
                    return Err(WireError::new("PathWaypoint label exceeds limit"));
                }
                let label = bytes_or_text(r.take(label_len)?);
                let mut wp = Map::with_capacity(3);
                wp.insert("position".to_owned(), Value::Array(pos.into()));
                wp.insert("action".to_owned(), Value::from(action));
                wp.insert("label".to_owned(), label);
                single_key_obj("$path_waypoint", Value::Object(wp))
            }
            54 => {
                let weight = r.u16()?;
                if weight >= 1001 {
                    return Err(WireError::new("Invalid Font weight"));
                }
                let style = r.u8()?;
                if style > 1 {
                    return Err(WireError::new("Invalid Font style"));
                }
                let family_len = usize::try_from(r.u32()?)
                    .map_err(|_| WireError::new("Font family length overflow"))?;
                if family_len > 65_536 {
                    return Err(WireError::new("Font family exceeds limit"));
                }
                let family = font_family_value(r.take(family_len)?);
                let cached_len = usize::try_from(r.u32()?)
                    .map_err(|_| WireError::new("Font cachedFaceId length overflow"))?;
                if cached_len > 65_536 {
                    return Err(WireError::new("Font cachedFaceId exceeds limit"));
                }
                let cached = bytes_or_text(r.take(cached_len)?);
                let mut font = Map::with_capacity(4);
                font.insert("family".to_owned(), family);
                font.insert("weight".to_owned(), Value::from(weight));
                font.insert("style".to_owned(), Value::from(style));
                font.insert("cached_face_id".to_owned(), cached);
                single_key_obj("$font", Value::Object(font))
            }
            55 | 62 => json!(r.u64()?),
            56 => {
                let encoded = r.count(1024 * 1024)?;
                let expanded = r.count(1024 * 1024)?;
                let hex_str = if encoded == 0 {
                    hex(r.take(expanded)?)
                } else {
                    let data = decompress_bytes(r.take(encoded)?, expanded, 1024 * 1024)?;
                    hex(&data)
                };
                single_key_obj("$buffer_hex", Value::String(hex_str))
            }
            57 if self.adaptive_pv => crate::instance_state::read_adaptive_pv(r)?,
            57 => {
                let flags = r.u8()?;
                let pos = if flags & 128 != 0 {
                    [json!(0.0), json!(0.0), json!(0.0)]
                } else {
                    compact_position(r)?
                };
                let rot = flags & 31;
                let rotation = if rot == 31 {
                    let mut x = Vec::with_capacity(7);
                    for _ in 0..7 {
                        x.push(finite_f32(r.f32()?)?);
                    }
                    json!(x)
                } else if rot == 0 {
                    json!(hex(&r.take(6)?))
                } else {
                    json!(rot)
                };
                let mut velocities = Vec::with_capacity(2);
                for mask in [64u8, 32u8] {
                    if flags & mask != 0 {
                        velocities.push(Value::Null)
                    } else {
                        let b = r.u8()?;
                        velocities.push(json!([b, if b == 0 { 0 } else { r.u32()? }]));
                    }
                }
                json!({"position":pos,"rotation":rotation,"packed_velocities":velocities,"position_present":flags&128==0})
            }
            58 => {
                let flags = r.u8()?;
                if flags > 7 {
                    return Err(WireError::new("Invalid FACS flags"));
                }
                let words = [r.u16()?, r.u16()?, r.u16()?];
                let len = usize::from(r.u8()?);
                let data = r.take(len)?;
                json!({"$facs":{"flags":flags,"words":words,"data":hex(data)}})
            }
            59 | 60 => {
                if !self.schema.lr_types.is_empty() {
                    let schema_idx = r.varuint(16)?;
                    if schema_idx == 0xffff {
                        Value::Null
                    } else {
                        let idx = usize::try_from(schema_idx)
                            .ok()
                            .filter(|&i| i < self.schema.lr_types.len())
                            .ok_or_else(|| WireError::new("Invalid LR network type"))?;
                        let identity = r.u64()?;
                        let index = r.varuint(32)?;
                        let type_word = self.schema.lr_types[idx].first().copied().unwrap_or(schema_idx);
                        json!({"lr_reference":{"identity":identity,"index":index,"type_word":type_word,"schema_index":idx}})
                    }
                } else {
                    json!({"lr_reference":{"identity":r.u64()?,"index":r.varuint(32)?,"type_word":r.u64()?}})
                }
            }
            61 => match r.varuint(32)? {
                0 => Value::Null,
                1 => read_content_id_value(r, self.schema, compressed)?,
                2 => key_to_value(read_key(r)?),
                3 => {
                    let len = r.count(16 * 1024 * 1024)?;
                    bytes_or_text(r.take(len)?)
                }
                _ => return Err(WireError::new("Unsupported content marker")),
            },
            63 => {
                let count = r.i8()?;
                if count <= 0 {
                    single_key_obj("$slim_payload", Value::Array(Vec::new()))
                } else {
                    let n = count as usize;
                    let pose_bytes = r.take(7 * n)?;
                    let extra = r.take(n)?;
                    let mut items = Vec::with_capacity(n);
                    for idx in 0..n {
                        let base = idx * 7;
                        let pos = Value::Array(vec![
                            Value::from(pose_bytes[base]),
                            Value::from(pose_bytes[base + 1]),
                            Value::from(pose_bytes[base + 2]),
                        ]);
                        let quat = u32::from_le_bytes([
                            pose_bytes[base + 3],
                            pose_bytes[base + 4],
                            pose_bytes[base + 5],
                            pose_bytes[base + 6],
                        ]);
                        let mut entry = Map::with_capacity(3);
                        entry.insert("pos".to_owned(), pos);
                        entry.insert("quat".to_owned(), Value::from(quat));
                        entry.insert("flag".to_owned(), Value::from(extra[idx]));
                        items.push(Value::Object(entry));
                    }
                    single_key_obj("$slim_payload", Value::Array(items))
                }
            }
            29 | 30 => {
                let count = r.count(1_000_000)?;
                let mut values = Vec::with_capacity(count);
                for _ in 0..count {
                    values.push(self.variant(r, depth + 1, preserve_variants)?);
                }
                Value::Array(values)
            }
            31 | 32 => {
                let count = r.count(1_000_000)?;
                let mut values = Vec::with_capacity(count);
                for _ in 0..count {
                    let size = r.count(16 * 1024 * 1024)?;
                    let key = r.take(size)?;
                    values.push(json!([
                        bytes_or_text(key),
                        self.variant(r, depth + 1, preserve_variants)?
                    ]));
                }
                Value::Array(values)
            }
            65 => {
                let playing = r.u8()? != 0;
                let playback_speed = finite_f32(r.f32()?)?;
                let ref_step = finite_f64(f64::from_le_bytes(
                    r.take(8)?
                        .try_into()
                        .map_err(|_| WireError::new("Invalid animation reference step"))?,
                ))?;
                json!({"anim_track_play_state":{"playing":playing,"playback_speed":playback_speed,"ref_step_id_for_time_position":ref_step}})
            }
            66 => {
                let looped = r.u8()? != 0;
                let priority = i16::from_le_bytes(
                    r.take(2)?
                        .try_into()
                        .map_err(|_| WireError::new("Invalid animation priority"))?,
                );
                json!({"anim_track_metadata":{"looped":looped,"priority":priority}})
            }
            67 => {
                let weight = finite_f32(r.f32()?)?;
                let fade = finite_f32(r.f32()?)?;
                let step = finite_f64(f64::from_le_bytes(
                    r.take(8)?
                        .try_into()
                        .map_err(|_| WireError::new("Invalid animation reference step"))?,
                ))?;
                json!({"anim_track_weight":{"weight_target":weight,"weighted_fade_time":fade,"ref_step_id_for_weight":step}})
            }
            68 => json!([r.signed(64)?, r.varuint(32)?, r.signed(64)?, r.signed(64)?]),
            70 | 71 => read_tween_info_property(r, kind == 71)?,
            kind => return Err(WireError::new(format!("Unsupported property type {kind}"))),
        };
        Ok(v)
    }

    fn variant(
        &mut self,
        r: &mut Reader<'_>,
        depth: usize,
        preserve_variants: bool,
    ) -> Result<Value, WireError> {
        if depth > 16 {
            return Err(WireError::new("Value nesting exceeds limit"));
        }
        let kind = r.u8()?;
        if kind == 7 {
            let _enum_id = r.u16()?;
        }
        let value = self.value(r, kind, false, depth, preserve_variants)?;
        if preserve_variants {
            Ok(json!({"$remote_variant":{"type":kind,"value":value}}))
        } else {
            Ok(value)
        }
    }
}

pub(crate) fn read_key(r: &mut Reader<'_>) -> Result<Option<(u64, u32)>, WireError> {
    let scope = r.varuint(32)?;
    if scope == 0 {
        Ok(None)
    } else {
        Ok(Some((
            scope,
            u32::from_le_bytes(
                r.take(4)?
                    .try_into()
                    .map_err(|_| WireError::new("Invalid key"))?,
            ),
        )))
    }
}
pub(crate) fn compact_position(r: &mut Reader<'_>) -> Result<[Value; 3], WireError> {
    let b = r.u8()?;
    let sx = b & 4 != 0;
    let sy = b & 2 != 0;
    let sz = b & 1 != 0;
    let xyz: [i32; 3] = if b <= 0x27 {
        let n = r.u32()?;
        let x = n.wrapping_mul(2) | ((sx as u32) << 31);
        let y = (n.wrapping_shl(11) & 0x7fe0_0000) | ((sy as u32) << 31);
        let z = ((sz as u32) << 31) | ((n & 1023) << 21);
        [(x as i32) >> 21, (y as i32) >> 21, (z as i32) >> 21]
    } else if b <= 0x57 {
        let mut xyz = [0i32; 3];
        for (slot, sign) in xyz.iter_mut().zip([sx, sy, sz]) {
            *slot = ((((sign as u32) << 31) | (u32::from(r.u16()?) << 15)) as i32) >> 15;
        }
        xyz
    } else {
        let n = r.u32()?;
        let m = r.u32()?;
        let raw_x = (((u64::from(b >> 2)) << 32) | u64::from(n)) >> 1;
        let raw_y = ((sy as u32) << 31) | ((((n & 2047) << 10) | (m >> 21)) << 10);
        let raw_z = ((sz as u32) << 31) | ((m & 0x1f_ffff) << 10);
        [
            raw_x as u32 as i32 >> 10,
            (raw_y as i32) >> 10,
            (raw_z as i32) >> 10,
        ]
    };
    let divisor = if b <= 0x27 {
        1023.0
    } else if b <= 0x57 {
        65535.0
    } else {
        2097151.0
    };
    let scale = 2f64.powi(i32::from(b >> 3));
    Ok(xyz.map(|v| json!((f64::from(v) / divisor) * scale)))
}
fn key_to_string(key: &Option<(u64, u32)>) -> String {
    key.map_or_else(String::new, |(s, i)| format_key_string(s, i))
}
pub(crate) fn font_family_value(raw: &[u8]) -> Value {
    if !raw.contains(&b'\\') {
        return bytes_or_text(raw);
    }
    let mut normalized = raw.to_vec();
    for byte in &mut normalized {
        if *byte == b'\\' {
            *byte = b'/';
        }
    }
    match String::from_utf8(normalized) {
        Ok(text) => Value::String(text),
        Err(err) => bytes_value(err.as_bytes()),
    }
}
fn read_content_id_value(
    r: &mut Reader<'_>,
    schema: &Schema,
    compressed: bool,
) -> Result<Value, WireError> {
    if !compressed {
        let len = r.count(16 * 1024 * 1024)?;
        return Ok(bytes_or_text(r.take(len)?));
    }
    let marker = r.u8()?;
    let index = usize::from(marker >> 1);
    let prefix = schema
        .strings
        .get(index)
        .ok_or_else(|| WireError::new("Invalid content prefix index"))?
        .as_str();
    if marker & 1 != 0 {
        let mut num_buf = [0u8; 24];
        let suffix = format_i64_stack(r.signed(64)?, &mut num_buf);
        let mut out = String::with_capacity(prefix.len() + suffix.len());
        out.push_str(prefix);
        out.push_str(suffix);
        return Ok(Value::String(out));
    }
    let len = r.count(16 * 1024 * 1024)?;
    let suffix_raw = r.take(len)?;
    if prefix.is_empty() {
        return Ok(bytes_or_text(suffix_raw));
    }
    match std::str::from_utf8(suffix_raw) {
        Ok(suffix_str) => {
            let mut out = String::with_capacity(prefix.len() + suffix_str.len());
            out.push_str(prefix);
            out.push_str(suffix_str);
            Ok(Value::String(out))
        }
        Err(_) => {
            const TABLE: &[u8; 16] = b"0123456789abcdef";
            let mut hex_out = String::with_capacity((prefix.len() + suffix_raw.len()) * 2);
            for &b in prefix.as_bytes().iter().chain(suffix_raw.iter()) {
                hex_out.push(TABLE[usize::from(b >> 4)] as char);
                hex_out.push(TABLE[usize::from(b & 15)] as char);
            }
            Ok(single_key_obj("$bytes_hex", Value::String(hex_out)))
        }
    }
}
fn read_bool(r: &mut Reader<'_>) -> Result<bool, WireError> {
    match r.u8()? {
        0 => Ok(false),
        1 => Ok(true),
        _ => Err(WireError::new("Invalid boolean")),
    }
}
fn stats_string(r: &mut Reader<'_>) -> Result<Value, WireError> {
    let size = r.u32()? as usize;
    if size > MAX_PACKET {
        return Err(WireError::new("Stats string exceeds limit"));
    }
    Ok(bytes_value(r.take(size)?))
}
fn decode_received_attribute(data: &[u8]) -> Result<Value, WireError> {
    if data.len() > 1024 * 1024 {
        return Err(WireError::new("Invalid attribute value blob"));
    }
    if data == [1] {
        return Ok(Value::Null);
    }
    let mut r = Reader::new(data);
    let result = read_attribute_value(&mut r)?;
    r.finish()?;
    Ok(result)
}

fn read_attr_f32(r: &mut Reader<'_>) -> Result<f32, WireError> {
    let n = r.f32()?;
    if !n.is_finite() {
        return Err(WireError::new("Nonfinite attribute value"));
    }
    Ok(n)
}

pub(crate) fn read_stream_region_id(r: &mut Reader<'_>) -> Result<[i32; 3], WireError> {
    let wide = r.u8()?;
    if wide > 1 {
        return Err(WireError::new("Invalid region coordinate width"));
    }
    let mut xyz = [0i32; 3];
    for item in &mut xyz {
        *item = if wide == 1 {
            r.i32()?
        } else {
            i32::from(r.i8()?)
        };
    }
    Ok(xyz)
}

pub(crate) fn read_tween_info_property(
    r: &mut Reader<'_>,
    v2: bool,
) -> Result<Value, WireError> {
    let time = finite_f32(r.f32()?)?;
    let delay_time = finite_f32(r.f32()?)?;
    let repeat_count = r.i32()?;
    let easing_style = r.u8()?;
    let max_style = if v2 { 13 } else { 11 };
    if easing_style >= max_style {
        return Err(WireError::new("Invalid TweenInfo easingStyle"));
    }
    let easing_direction = r.u8()?;
    if easing_direction >= 3 {
        return Err(WireError::new("Invalid TweenInfo easingDirection"));
    }
    let reverses = read_bool(r)?;
    let mut obj = Map::with_capacity(7);
    obj.insert("time".into(), time);
    obj.insert("delay_time".into(), delay_time);
    obj.insert("repeat_count".into(), json!(repeat_count));
    obj.insert("easing_style".into(), json!(easing_style));
    obj.insert("easing_direction".into(), json!(easing_direction));
    obj.insert("reverses".into(), json!(reverses));
    if v2 {
        if easing_style == 12 {
            obj.insert(
                "params".into(),
                json!([finite_f32(r.f32()?)?, finite_f32(r.f32()?)?]),
            );
        } else if easing_style == 11 {
            let count = usize::from(r.u8()?);
            let mut points = Vec::with_capacity(count);
            for _ in 0..count {
                points.push(json!([finite_f32(r.f32()?)?, finite_f32(r.f32()?)?]));
            }
            obj.insert("curve".into(), Value::Array(points));
        }
    }
    Ok(single_key_obj("$tween_info", Value::Object(obj)))
}

pub(crate) fn attribute_cframe_matrix(selector: u8) -> Option<[f32; 9]> {
    if !(1..=36).contains(&selector) {
        return None;
    }
    let code = usize::from(selector - 1);
    let axes: [[f32; 3]; 6] = [
        [1.0, 0.0, 0.0],
        [0.0, 1.0, 0.0],
        [0.0, 0.0, 1.0],
        [-1.0, 0.0, 0.0],
        [0.0, -1.0, 0.0],
        [0.0, 0.0, -1.0],
    ];
    let first = axes[code / 6];
    let second = axes[code % 6];
    let dot = first[0] * second[0] + first[1] * second[1] + first[2] * second[2];
    if dot != 0.0 {
        return None;
    }
    let cross = [
        first[1] * second[2] - first[2] * second[1],
        first[2] * second[0] - first[0] * second[2],
        first[0] * second[1] - first[1] * second[0],
    ];
    Some([
        first[0], second[0], cross[0],
        first[1], second[1], cross[1],
        first[2], second[2], cross[2],
    ])
}

fn read_attr_bytes<'a>(r: &mut Reader<'a>) -> Result<&'a [u8], WireError> {
    let size = usize::try_from(r.u32()?)
        .map_err(|_| WireError::new("Attribute string exceeds limit"))?;
    if size > 65_536 {
        return Err(WireError::new("Attribute string exceeds limit"));
    }
    r.take(size)
}

pub(crate) fn read_attribute_value(r: &mut Reader<'_>) -> Result<Value, WireError> {
    read_attribute_value_depth(r, 0)
}

fn read_attribute_value_depth(r: &mut Reader<'_>, depth: usize) -> Result<Value, WireError> {
    if depth > 16 {
        return Err(WireError::new("Attribute value nesting exceeds limit"));
    }
    let kind = r.u8()?;
    let result = match kind {
        1 | 22 => Value::Null,
        2 => bytes_or_text(read_attr_bytes(r)?),
        3 => Value::Bool(read_bool(r)?),
        4 => Value::from(r.i32()?),
        5 => Value::from(read_attr_f32(r)?),
        6 => {
            let n = r.f64()?;
            if !n.is_finite() {
                return Err(WireError::new("Nonfinite attribute value"));
            }
            Value::from(n)
        }
        7 => {
            let count = usize::try_from(r.u32()?)
                .map_err(|_| WireError::new("Attribute array exceeds limit"))?;
            if count > 4096 {
                return Err(WireError::new("Attribute array exceeds limit"));
            }
            let mut items = Vec::with_capacity(count.min(r.remaining()));
            for _ in 0..count {
                items.push(read_attribute_value_depth(r, depth + 1)?);
            }
            Value::Array(items)
        }
        8 => {
            let count = usize::try_from(r.u32()?)
                .map_err(|_| WireError::new("Attribute map exceeds limit"))?;
            if count > 4096 {
                return Err(WireError::new("Attribute map exceeds limit"));
            }
            let mut entries = Map::with_capacity(count.min(r.remaining() / 5));
            for _ in 0..count {
                let raw_key = read_attr_bytes(r)?;
                let key = std::str::from_utf8(raw_key)
                    .map_err(|_| WireError::new("Invalid attribute map key"))?
                    .to_owned();
                let val = read_attribute_value_depth(r, depth + 1)?;
                entries.insert(key, val);
            }
            Value::Object(entries)
        }
        9 => {
            let scale = read_attr_f32(r)?;
            let offset = r.i32()?;
            json!({"$udim":[scale,offset]})
        }
        10 => {
            let mut values = Vec::with_capacity(2);
            for _ in 0..2 {
                let scale = read_attr_f32(r)?;
                let offset = r.i32()?;
                values.push(json!({"$udim":[scale,offset]}));
            }
            json!({"$udim2":values})
        }
        11 => {
            let origin = [read_attr_f32(r)?, read_attr_f32(r)?, read_attr_f32(r)?];
            let direction = [read_attr_f32(r)?, read_attr_f32(r)?, read_attr_f32(r)?];
            json!({"$ray":[{"$vector3":origin},{"$vector3":direction}]})
        }
        12 => json!({"$faces": r.u32()? & 0x3f}),
        13 => json!({"$axes": r.u32()? & 0x07}),
        14 => json!({"$brickcolor":r.u32()?}),
        15 | 16 | 17 => {
            let count = if kind == 16 { 2 } else { 3 };
            let mut values = Vec::with_capacity(count);
            for _ in 0..count {
                values.push(read_attr_f32(r)?);
            }
            let tag = match kind {
                15 => "$color3",
                16 => "$vector2",
                _ => "$vector3",
            };
            json!({tag:values})
        }
        18 => {
            let x = r.i16()?;
            let y = r.i16()?;
            json!({"$vector2int16":[x,y]})
        }
        19 => {
            let x = r.i16()?;
            let y = r.i16()?;
            let z = r.i16()?;
            json!({"$vector3int16":[x,y,z]})
        }
        20 => {
            let pos = [
                Value::from(read_attr_f32(r)?),
                Value::from(read_attr_f32(r)?),
                Value::from(read_attr_f32(r)?),
            ];
            let orient_id = r.u8()?;
            let rot: Vec<Value> = if orient_id == 0 {
                let mut mat = Vec::with_capacity(9);
                for _ in 0..9 {
                    mat.push(Value::from(read_attr_f32(r)?));
                }
                mat
            } else {
                attribute_cframe_matrix(orient_id)
                    .ok_or_else(|| WireError::new("Invalid attribute CFrame orientation"))?
                    .into_iter()
                    .map(Value::from)
                    .collect()
            };
            let mut cf = Map::with_capacity(2);
            cf.insert("position".to_owned(), Value::Array(pos.into()));
            cf.insert("rotation".to_owned(), Value::Array(rot));
            single_key_obj("$cframe", Value::Object(cf))
        }
        21 => {
            let family_len = usize::try_from(r.u32()?)
                .map_err(|_| WireError::new("Invalid attribute enum family"))?;
            if !(1..=256).contains(&family_len) {
                return Err(WireError::new("Invalid attribute enum family"));
            }
            let family = std::str::from_utf8(r.take(family_len)?)
                .map_err(|_| WireError::new("Invalid attribute enum family"))?;
            let value = r.u32()?;
            json!({"$enum":{"type":family,"value":value}})
        }
        23 | 25 => {
            let count = r.u32()? as usize;
            if !(2..=4096).contains(&count) {
                return Err(WireError::new("Invalid attribute sequence count"));
            }
            let stride = if kind == 23 { 12 } else { 20 };
            let mut points = Vec::with_capacity(count.min(r.remaining() / stride));
            for _ in 0..count {
                let envelope = r.f32()?;
                let time = r.f32()?;
                if !envelope.is_finite() || !time.is_finite() {
                    return Err(WireError::new("Nonfinite attribute sequence"));
                }
                if kind == 23 {
                    let value = r.f32()?;
                    if !value.is_finite() {
                        return Err(WireError::new("Nonfinite attribute sequence"));
                    }
                    points.push(json!({"$number_keypoint":[time,value,envelope]}));
                } else {
                    let mut rgb = Vec::with_capacity(3);
                    for _ in 0..3 {
                        let n = r.f32()?;
                        if !n.is_finite() {
                            return Err(WireError::new("Nonfinite attribute sequence"));
                        }
                        rgb.push(n);
                    }
                    points.push(json!({"$color_keypoint":[time,{"$color3":rgb}]}));
                }
            }
            if kind == 23 {
                single_key_obj("$number_sequence", Value::Array(points))
            } else {
                single_key_obj("$color_sequence", Value::Array(points))
            }
        }
        24 => {
            let envelope = read_attr_f32(r)?;
            let time = read_attr_f32(r)?;
            let value = read_attr_f32(r)?;
            json!({"$number_keypoint":[time,value,envelope]})
        }
        26 => {
            let _envelope = read_attr_f32(r)?;
            let time = read_attr_f32(r)?;
            let rgb = [read_attr_f32(r)?, read_attr_f32(r)?, read_attr_f32(r)?];
            json!({"$color_keypoint":[time,{"$color3":rgb}]})
        }
        27 => {
            let mut v = Vec::with_capacity(2);
            for _ in 0..2 {
                v.push(read_attr_f32(r)?);
            }
            json!({"$number_range":v})
        }
        28 => {
            let mut points = Vec::with_capacity(2);
            for _ in 0..2 {
                let mut pair = Vec::with_capacity(2);
                for _ in 0..2 {
                    pair.push(read_attr_f32(r)?);
                }
                points.push(json!({"$vector2":pair}));
            }
            json!({"$rect":points})
        }
        29 => match r.u8()? {
            0 => Value::Null,
            flag @ (1 | 2) => {
                let width = if flag == 2 { 6 } else { 5 };
                let mut vals = Vec::with_capacity(width);
                for _ in 0..width {
                    vals.push(read_attr_f32(r)?);
                }
                json!({"$physical_properties":vals})
            }
            _ => return Err(WireError::new("Invalid attribute PhysicalProperties flag")),
        },
        30 => {
            let rgb = r.take(3)?;
            json!({"$color3":[
                f64::from(rgb[0]) / 255.0,
                f64::from(rgb[1]) / 255.0,
                f64::from(rgb[2]) / 255.0,
            ]})
        }
        31 => {
            let min = [read_attr_f32(r)?, read_attr_f32(r)?, read_attr_f32(r)?];
            let max = [read_attr_f32(r)?, read_attr_f32(r)?, read_attr_f32(r)?];
            json!({"$region3":[{"$vector3":min},{"$vector3":max}]})
        }
        32 => {
            let min = [r.i16()?, r.i16()?, r.i16()?];
            let max = [r.i16()?, r.i16()?, r.i16()?];
            json!({"$region3int16":[{"$vector3int16":min},{"$vector3int16":max}]})
        }
        33 => {
            let weight = r.u16()?;
            if weight >= 1001 {
                return Err(WireError::new("Invalid attribute font weight"));
            }
            let style = r.u8()?;
            if style > 1 {
                return Err(WireError::new("Invalid attribute font style"));
            }
            let family = font_family_value(read_attr_bytes(r)?);
            let cached = bytes_or_text(read_attr_bytes(r)?);
            let mut font = Map::with_capacity(4);
            font.insert("family".to_owned(), family);
            font.insert("weight".to_owned(), Value::from(weight));
            font.insert("style".to_owned(), Value::from(style));
            font.insert("cached_face_id".to_owned(), cached);
            single_key_obj("$font", Value::Object(font))
        }
        34 => json!(r.u64()?),
        35 => {
            let mut dims = Vec::with_capacity(3);
            for _ in 0..3 {
                let scale = read_attr_f32(r)?;
                let offset = r.i32()?;
                dims.push(json!({"$udim":[scale,offset]}));
            }
            single_key_obj("$udim3", Value::Array(dims))
        }
        36 | 42 => {
            let time = read_attr_f32(r)?;
            let delay_time = read_attr_f32(r)?;
            let repeat_count = r.i32()?;
            let easing_style = r.u32()?;
            let max_style = if kind == 42 { 13 } else { 11 };
            if easing_style >= max_style {
                return Err(WireError::new("Invalid attribute TweenInfo style"));
            }
            let easing_direction = r.u32()?;
            if easing_direction >= 3 {
                return Err(WireError::new("Invalid attribute TweenInfo direction"));
            }
            let reverses = read_bool(r)?;
            let mut obj = Map::with_capacity(7);
            obj.insert("time".into(), json!(time));
            obj.insert("delay_time".into(), json!(delay_time));
            obj.insert("repeat_count".into(), json!(repeat_count));
            obj.insert("easing_style".into(), json!(easing_style));
            obj.insert("easing_direction".into(), json!(easing_direction));
            obj.insert("reverses".into(), json!(reverses));
            if kind == 42 {
                if easing_style == 12 {
                    obj.insert("params".into(), json!([read_attr_f32(r)?, read_attr_f32(r)?]));
                } else if easing_style == 11 {
                    let mode = r.u8()?;
                    let params = [
                        read_attr_f32(r)?,
                        read_attr_f32(r)?,
                        read_attr_f32(r)?,
                        read_attr_f32(r)?,
                    ];
                    obj.insert("curve_mode".into(), json!(mode));
                    obj.insert("params".into(), json!(params));
                }
            }
            single_key_obj("$tween_info", Value::Object(obj))
        }
        37 => key_to_value(read_key(r)?),
        38 => json!(r.i64()?),
        39 => bytes_or_text(read_attr_bytes(r)?),
        40 => {
            let len = usize::try_from(r.u32()?)
                .map_err(|_| WireError::new("Attribute buffer exceeds limit"))?;
            if len > 1024 * 1024 {
                return Err(WireError::new("Attribute buffer exceeds limit"));
            }
            single_key_obj("$buffer_hex", Value::String(hex(r.take(len)?)))
        }
        _ => return Err(WireError::new("Unsupported received attribute type")),
    };
    Ok(result)
}
fn key_to_value(key: Option<(u64, u32)>) -> Value {
    key.map_or(Value::Null, |(s, i)| {
        single_key_obj("$ref", Value::String(format_key_string(s, i)))
    })
}
fn bytes_value(bytes: impl AsRef<[u8]>) -> Value {
    single_key_obj("$bytes_hex", Value::String(hex(bytes.as_ref())))
}
pub(crate) fn bytes_or_text(bytes: impl AsRef<[u8]>) -> Value {
    match std::str::from_utf8(bytes.as_ref()) {
        Ok(text) => Value::String(text.to_owned()),
        Err(_) => bytes_value(bytes.as_ref()),
    }
}
fn decode_hex_16(text: &str) -> Result<[u8; 16], WireError> {
    if text.len() != 32 {
        return Err(WireError::new("Invalid shared string digest key"));
    }
    let mut bytes = [0u8; 16];
    for index in 0..16 {
        bytes[index] = u8::from_str_radix(&text[index * 2..index * 2 + 2], 16)
            .map_err(|_| WireError::new("Invalid shared string digest key"))?;
    }
    Ok(bytes)
}
pub(crate) fn hex(bytes: &[u8]) -> String {
    const TABLE: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        out.push(TABLE[usize::from(b >> 4)] as char);
        out.push(TABLE[usize::from(b & 15)] as char);
    }
    out
}
#[inline]
pub(crate) fn finite_f32(value: f32) -> Result<Value, WireError> {
    if value.is_finite() {
        Ok(Value::from(value))
    } else if value.is_nan() {
        Ok(single_key_obj("$number", Value::String("nan".to_owned())))
    } else if value == f32::INFINITY {
        Ok(single_key_obj("$number", Value::String("inf".to_owned())))
    } else {
        Ok(single_key_obj("$number", Value::String("-inf".to_owned())))
    }
}
#[inline]
fn finite_f64(value: f64) -> Result<Value, WireError> {
    if value.is_finite() {
        Ok(Value::from(value))
    } else if value.is_nan() {
        Ok(single_key_obj("$number", Value::String("nan".to_owned())))
    } else if value == f64::INFINITY {
        Ok(single_key_obj("$number", Value::String("inf".to_owned())))
    } else {
        Ok(single_key_obj("$number", Value::String("-inf".to_owned())))
    }
}
fn blake2b_128(value: &[u8]) -> [u8; 16] {
    digest_raw(value)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::schema::{ClassDesc, EnumDesc, PropertyDesc};

    fn schema(with_float: bool) -> Schema {
        Schema {
            version: 3,
            flags: 0,
            enums: Vec::<EnumDesc>::new(),
            classes: vec![ClassDesc {
                id: 0,
                name: "Part".into(),
                properties: if with_float { vec![0] } else { vec![] },
                events: vec![],
                isr_properties: vec![],
                unknown_u16: 0,
            }],
            properties: if with_float {
                vec![PropertyDesc {
                    id: 0,
                    class: 0,
                    name: "Transparency".into(),
                    type_id: 11,
                    enum_id: None,
                    lr_type: None,
                }]
            } else {
                vec![]
            },
            events: vec![],
            strings: vec![],
            names: vec![],
            lr_types: vec![],
            parent_property_id: 1,
            decoded_bytes: 0,
        }
    }

    fn parser(schema: &Schema) -> PacketParser<'_> {
        static EMPTY: std::sync::OnceLock<HashMap<[u8; 16], Arc<SharedPayload>>> =
            std::sync::OnceLock::new();
        PacketParser {
            schema,
            known_shared: EMPTY.get_or_init(HashMap::new),
            shared_additions: Vec::new(),
            newly_shared: HashMap::new(),
            actions: Vec::new(),
            events: Vec::new(),
            pings: Vec::new(),
            tags: Vec::new(),
            regions: Vec::new(),
            metadata: Vec::new(),
            property_changes: Vec::new(),
            pending_shared: HashSet::new(),
            next_sequence: 0,
            last_region: None,
            preserve_remote_success_variants: false,
            adaptive_pv: false,
            shared_bytes: 0,
            compact_direct_properties: false,
            compact_property_keys: Vec::new(),
            created_properties: Vec::new(),
            has_deferred_shared_markers: false,
        }
    }

    fn decode_hex(text: &str) -> Vec<u8> {
        let compact = text
            .chars()
            .filter(|c| !c.is_ascii_whitespace())
            .collect::<String>();
        compact
            .as_bytes()
            .chunks_exact(2)
            .map(|pair| {
                let byte = std::str::from_utf8(pair).unwrap();
                u8::from_str_radix(byte, 16).unwrap()
            })
            .collect()
    }

    fn instance_packet(float: Option<f32>) -> Vec<u8> {
        let mut bytes = vec![131, 2, 1]; // packet, create, scope 1
        bytes.extend_from_slice(&7u32.to_le_bytes());
        bytes.extend_from_slice(&0u16.to_le_bytes());
        if let Some(value) = float {
            bytes.push(0); // property order index
            bytes.extend_from_slice(&value.to_le_bytes());
        }
        bytes.push(255); // end first property list
        bytes.push(255); // end second property list
        bytes.push(0); // null parent scope
        bytes.push(0); // packet terminator
        bytes
    }

    #[test]
    fn packed_create_properties_preserve_wire_journal_projection_and_rollback() {
        use crate::{world::WorldStore,session::SessionCore};
        let mut schema=schema(false);
        for id in 0..33 {
            schema.classes[0].properties.push(id);
            schema.properties.push(PropertyDesc { id, class:0, name:if id==32 {"Source".into()} else {format!("Field{id}")},
                type_id:if id==32 {46} else {11}, enum_id:None, lr_type:None });
        }
        schema.parent_property_id=33;
        let shared=b"unchanged shared source bytes".repeat(100);
        let digest=digest_raw(&shared);
        let mut packet=vec![131,2,1];
        packet.extend_from_slice(&7u32.to_le_bytes());
        packet.extend_from_slice(&0u16.to_le_bytes());
        for id in 0..32u8 {
            packet.push(id);
            let value=if id==0 {-0.0f32} else if id==1 {f32::NAN} else {f32::from(id)/3.0};
            packet.extend_from_slice(&value.to_le_bytes());
        }
        packet.push(32);packet.extend_from_slice(&digest);packet.extend_from_slice(&[255,255]);
        packet.extend_from_slice(&digest);packet.push(0);
        append_varuint(shared.len() as u64,&mut packet);packet.extend_from_slice(&shared);
        packet.extend_from_slice(&[0,0]);
        let decoder=ReplicationDecoder::new(schema.clone());
        let eager=decoder.packet(&packet).unwrap();
        let compact=decoder.packet_compact(&packet).unwrap();
        assert_eq!(compact.created_properties.len(),1);
        assert_eq!(compact.shared_properties.len(),1);
        assert_eq!(compact.packet.world_delta["actions"][0]["node"]["properties"].as_object().unwrap().len(),1);
        assert_eq!(compact.clone().into_eager().unwrap().world_delta,eager.world_delta);
        let empty=json!({"version":1,"sequence":0,"nodes":[]});
        let mut expected=WorldStore::from_snapshot(&empty).unwrap();
        expected.apply_delta(&eager.world_delta).unwrap();
        let mut actual=WorldStore::from_snapshot(&empty).unwrap();
        actual.apply_compact_delta_with_creates(&compact.packet.world_delta,None,
            &compact.shared_properties,&compact.created_properties).unwrap();
        assert_eq!(actual.to_snapshot(),expected.to_snapshot());
        let before=actual.to_snapshot();
        let mut bad=compact.created_properties.clone();bad.push(bad[0].clone());
        assert!(actual.apply_compact_delta_with_creates(&compact.packet.world_delta,None,&compact.shared_properties,&bad).is_err());
        assert_eq!(actual.to_snapshot(),before);
        let mut session=SessionCore::with_schema(schema,32,1024*1024).unwrap();
        session.ingest(&[129,0,0,0,0,0,0,0,1,0]).unwrap();
        let view_before=session.world_view().unwrap();
        session.ingest(&packet).unwrap();
        let reader=session.retain(0).unwrap();
        let rows=session.read_after(reader,0,8).unwrap();
        let receipt=&rows[1].value;
        assert_eq!(receipt.world_delta.lifecycle_actions().unwrap()[0]["node"]["properties"].as_object().unwrap().len(),1);
        assert_eq!(*receipt.world_delta,eager.world_delta);
        assert_eq!(serde_json::to_value(&receipt.world_delta).unwrap(),eager.world_delta);
        assert_eq!(receipt.world_delta["actions"][0]["node"]["properties"]["Field0"].as_f64().unwrap().to_bits(),(-0.0f64).to_bits());
        let mut normalizer=crate::runtime_delta::RuntimeDeltaNormalizer::new(session.schema().unwrap()).unwrap();
        let post=session.world_view().unwrap();
        let normalized=normalizer.normalize_for_shared_view_worker(&view_before,&post,receipt,false).unwrap();
        assert_eq!(normalized.compact_create_ids,vec!["1:7"]);
        assert_eq!(post.get_property("1:7","Field31"),expected.view().get_property("1:7","Field31"));
        let mut editable=receipt.world_delta.clone();
        editable["actions"][0]["node"]["properties"]["Field31"]=json!(999);
        assert_eq!(receipt.world_delta["actions"][0]["node"]["properties"]["Field31"],eager.world_delta["actions"][0]["node"]["properties"]["Field31"]);
        session.release(reader).unwrap();
    }

    fn append_varuint(mut value: u64, out: &mut Vec<u8>) {
        while value >= 0x80 {
            out.push((value as u8) | 0x80);
            value >>= 7;
        }
        out.push(value as u8);
    }

    fn append_instance_key(id: u32, out: &mut Vec<u8>) {
        append_varuint(1, out);
        out.extend_from_slice(&id.to_le_bytes());
    }

    fn append_shared_entry(raw: &[u8], out: &mut Vec<u8>) -> [u8; 16] {
        let key = digest_raw(raw);
        out.extend_from_slice(&key);
        out.push(0);
        append_varuint(raw.len() as u64, out);
        out.extend_from_slice(raw);
        key
    }

    fn append_shared_create(id: u32, raw: &[u8], define: bool, out: &mut Vec<u8>) {
        out.push(2);
        append_instance_key(id, out);
        out.extend_from_slice(&0u16.to_le_bytes());
        out.push(0); // property order index
        let key = digest_raw(raw);
        out.extend_from_slice(&key);
        out.extend_from_slice(&[255, 255]);
        if define {
            append_shared_entry(raw, out);
        }
        out.push(0); // nil parent
    }

    fn append_shared_set(id: u32, raw: &[u8], define: bool, out: &mut Vec<u8>) {
        out.push(3);
        append_instance_key(id, out);
        out.extend_from_slice(&0u16.to_le_bytes());
        out.push(0); // reset version
        out.extend_from_slice(&digest_raw(raw));
        if define {
            append_shared_entry(raw, out);
        }
    }

    #[test]
    fn event_receipts_share_sequence_and_action_order_with_world_mutations() {
        let mut packet_schema = schema(true);
        packet_schema.classes[0].events.push(0);
        packet_schema.events.push(crate::schema::EventDesc {
            id: 0,
            class: 0,
            name: "Changed".into(),
            arguments: vec![],
        });
        let decoder = ReplicationDecoder::new(packet_schema);

        // create -> event -> property set -> event -> remove, all received in
        // one ordinary replication packet. Each action must keep its wire order.
        let mut bytes = vec![131, 2, 1];
        bytes.extend_from_slice(&7u32.to_le_bytes());
        bytes.extend_from_slice(&0u16.to_le_bytes());
        bytes.extend_from_slice(&[255, 255, 0]); // no properties, nil parent
        bytes.extend_from_slice(&[7, 1]);
        bytes.extend_from_slice(&7u32.to_le_bytes());
        bytes.extend_from_slice(&0u16.to_le_bytes()); // event 0
        bytes.extend_from_slice(&[3, 1]);
        bytes.extend_from_slice(&7u32.to_le_bytes());
        bytes.extend_from_slice(&0u16.to_le_bytes()); // Transparency property
        bytes.push(0); // no reset
        bytes.extend_from_slice(&0.25f32.to_le_bytes());
        bytes.extend_from_slice(&[7, 1]);
        bytes.extend_from_slice(&7u32.to_le_bytes());
        bytes.extend_from_slice(&0u16.to_le_bytes());
        bytes.extend_from_slice(&[1, 1]);
        bytes.extend_from_slice(&7u32.to_le_bytes());
        bytes.push(0);

        let transaction = decoder.packet(&bytes).unwrap();
        let actions = transaction.world_delta["actions"].as_array().unwrap();
        assert_eq!(
            actions
                .iter()
                .map(|action| action["kind"].as_str().unwrap())
                .collect::<Vec<_>>(),
            ["create", "event", "set", "event", "remove"]
        );
        assert_eq!(
            actions
                .iter()
                .map(|action| action["sequence"].as_u64().unwrap())
                .collect::<Vec<_>>(),
            [1, 2, 3, 4, 5]
        );
        assert_eq!(transaction.world_delta["sequence"], 5);
        assert_eq!(transaction.events.len(), 2);
        assert_eq!(transaction.property_changes.len(), 1);
    }

    fn framed_stream_packet(
        kind: u8,
        instance_count: u32,
        content: &[u8],
        suffix: &[u8],
    ) -> Vec<u8> {
        let mut compressed = Vec::new();
        zstd::stream::copy_encode(content, &mut compressed, 0).unwrap();
        let mut bytes = vec![131, kind];
        bytes.extend_from_slice(&instance_count.to_le_bytes());
        bytes.extend_from_slice(&(compressed.len() as u32).to_le_bytes());
        bytes.extend_from_slice(&(content.len() as u32).to_le_bytes());
        bytes.extend_from_slice(&compressed);
        bytes.extend_from_slice(suffix);
        bytes.push(0);
        bytes
    }

    #[test]
    fn ordinary_create_and_nonfinite_property_preserve_wire_value() {
        let mut decoder = ReplicationDecoder::new(schema(true));
        let tx = decoder
            .packet(&instance_packet(Some(f32::INFINITY)))
            .unwrap();
        let node = &tx.world_delta["actions"][0]["node"];
        assert_eq!(node["id"], "1:7");
        assert_eq!(node["properties"]["Transparency"], json!({"$number":"inf"}));
        assert_eq!(decoder.sequence(), 0); // parse is staged until commit
        decoder.commit(&tx).unwrap();
        assert_eq!(decoder.sequence(), 1);
    }

    #[test]
    fn malformed_packet_does_not_advance_decoder() {
        let decoder = ReplicationDecoder::new(schema(false));
        let mut truncated = instance_packet(None);
        truncated.pop();
        assert!(decoder.packet(&truncated).is_err());
        assert_eq!(decoder.sequence(), 0);
    }

    #[test]
    fn retained_shared_payload_bytes_are_exact_and_failed_commit_rolls_back() {
        let mut decoder = ReplicationDecoder::new(schema(false));
        let payload = SharedPayload::from_raw(b"shared bytes".to_vec());
        let key = payload.digest();
        let transaction = PacketTransaction {
            world_delta: json!({"version":1,"delta":true,"sequence":1,"actions":[]}),
            events: vec![],
            pings: vec![],
            tags: vec![],
            regions: vec![],
            metadata: vec![],
            shared_additions: vec![(key, Arc::clone(&payload))],
            property_changes: vec![],
            next_sequence: 1,
            base_sequence: 0,
            base_generation: 0,
            next_region: None,
        };
        decoder.commit(&transaction).unwrap();
        assert_eq!(decoder.shared_string_count(), 1);
        assert_eq!(decoder.shared_string_payload_bytes(), payload.len());
        assert_eq!(decoder.shared_string_stored_bytes(), payload.stored_bytes());

        let duplicate = PacketTransaction {
            world_delta: json!({"version":1,"delta":true,"sequence":2,"actions":[]}),
            events: vec![],
            pings: vec![],
            tags: vec![],
            regions: vec![],
            metadata: vec![],
            shared_additions: vec![(key, Arc::clone(&payload))],
            property_changes: vec![],
            next_sequence: 2,
            base_sequence: 1,
            base_generation: 1,
            next_region: None,
        };
        decoder.commit(&duplicate).unwrap();
        assert_eq!(decoder.shared_string_count(), 1);
        assert_eq!(decoder.shared_string_payload_bytes(), payload.len());
        assert_eq!(decoder.shared_string_stored_bytes(), payload.stored_bytes());

        let rejected_payload = SharedPayload::from_raw(b"not committed".to_vec());
        let rejected_key = rejected_payload.digest();
        let rejected = PacketTransaction {
            world_delta: json!({"version":1,"delta":true,"sequence":3,"actions":[]}),
            events: vec![],
            pings: vec![],
            tags: vec![],
            regions: vec![],
            metadata: vec![],
            shared_additions: vec![(rejected_key, rejected_payload)],
            property_changes: vec![],
            next_sequence: 3,
            base_sequence: 0,
            base_generation: 2,
            next_region: None,
        };
        assert!(decoder.commit(&rejected).is_err());
        assert_eq!(decoder.shared_string_count(), 1);
        assert_eq!(decoder.shared_string_payload_bytes(), payload.len());
        assert_eq!(decoder.shared_string_stored_bytes(), payload.stored_bytes());
    }

    #[test]
    fn compression_does_not_bypass_logical_shared_payload_limit() {
        let mut decoder = ReplicationDecoder::new(schema(false));
        let large = SharedPayload::from_raw(vec![0x33; MAX_SHARED_BYTES]);
        assert!(large.is_compressed());
        assert_eq!(large.len(), MAX_SHARED_BYTES);
        assert!(large.stored_bytes() < 1024 * 1024);
        let first = PacketTransaction {
            world_delta: json!({"version":1,"delta":true,"sequence":1,"actions":[]}),
            events: vec![],
            pings: vec![],
            tags: vec![],
            regions: vec![],
            metadata: vec![],
            shared_additions: vec![(large.digest(), Arc::clone(&large))],
            property_changes: vec![],
            next_sequence: 1,
            base_sequence: 0,
            base_generation: 0,
            next_region: None,
        };
        decoder.commit(&first).unwrap();
        assert_eq!(decoder.shared_string_payload_bytes(), MAX_SHARED_BYTES);
        assert_eq!(decoder.shared_string_stored_bytes(), large.stored_bytes());

        let extra = SharedPayload::from_raw(vec![0x44]);
        let rejected = PacketTransaction {
            world_delta: json!({"version":1,"delta":true,"sequence":2,"actions":[]}),
            events: vec![],
            pings: vec![],
            tags: vec![],
            regions: vec![],
            metadata: vec![],
            shared_additions: vec![(extra.digest(), extra)],
            property_changes: vec![],
            next_sequence: 2,
            base_sequence: 1,
            base_generation: 1,
            next_region: None,
        };
        assert!(decoder.commit(&rejected).is_err());
        assert_eq!(decoder.shared_string_count(), 1);
        assert_eq!(decoder.shared_string_payload_bytes(), MAX_SHARED_BYTES);
        assert_eq!(decoder.shared_string_stored_bytes(), large.stored_bytes());
        assert_eq!(decoder.sequence(), 1);
    }

    #[test]
    fn shared_payload_resolver_reads_committed_and_staged_arcs_without_mutation() {
        fn transaction(
            sequence: u64,
            generation: u64,
            additions: Vec<([u8; 16], Arc<SharedPayload>)>,
        ) -> PacketTransaction {
            PacketTransaction {
                world_delta: json!({"version":1,"delta":true,"sequence":sequence,"actions":[]}),
                events: vec![],
                pings: vec![],
                tags: vec![],
                regions: vec![],
                metadata: vec![],
                shared_additions: additions,
                property_changes: vec![],
                next_sequence: sequence,
                base_sequence: sequence - 1,
                base_generation: generation,
                next_region: None,
            }
        }

        let mut decoder = ReplicationDecoder::new(schema(false));
        let committed_raw = vec![0x5au8; 8192];
        let committed = SharedPayload::from_raw(committed_raw.clone());
        assert!(committed.is_compressed());
        let committed_key = committed.digest();
        decoder
            .commit(&transaction(
                1,
                0,
                vec![(committed_key, Arc::clone(&committed))],
            ))
            .unwrap();

        let staged_raw = b"staged in this packet".to_vec();
        let staged = SharedPayload::from_raw(staged_raw.clone());
        let staged_key = staged.digest();
        let tx = transaction(2, 1, vec![(staged_key, Arc::clone(&staged))]);
        let count_before = decoder.shared_string_count();
        let bytes_before = decoder.shared_string_payload_bytes();
        let stored_before = decoder.shared_string_stored_bytes();
        let sequence_before = decoder.sequence();

        let retained = {
            let resolve = decoder.shared_payload_resolver(&tx);
            let committed_match = resolve(&committed_raw).unwrap();
            let staged_match = resolve(&staged_raw).unwrap();
            assert!(Arc::ptr_eq(&committed, &committed_match));
            assert!(Arc::ptr_eq(&staged, &staged_match));
            let mut wrong = committed_raw.clone();
            wrong[0] ^= 1;
            assert!(resolve(&wrong).is_none());
            assert!(resolve(b"missing payload").is_none());
            (committed_match, staged_match)
        };

        assert_eq!(decoder.shared_string_count(), count_before);
        assert_eq!(decoder.shared_string_payload_bytes(), bytes_before);
        assert_eq!(decoder.shared_string_stored_bytes(), stored_before);
        assert_eq!(decoder.sequence(), sequence_before);
        assert_eq!(tx.shared_additions.len(), 1);
        assert_eq!(retained.0.raw().as_ref(), committed_raw);
        assert_eq!(retained.1.raw().as_ref(), staged_raw);
    }

    #[test]
    fn globals_are_staged_and_accept_empty_container_set() {
        let mut decoder = ReplicationDecoder::new(schema(false));
        let tx = decoder.globals(&[129, 0, 0, 0, 0, 0, 0, 0, 1, 0]).unwrap();
        assert_eq!(tx.scope, 1);
        assert_eq!(tx.world_delta["actions"].as_array().unwrap().len(), 0);
        decoder.commit_globals(&tx).unwrap();
        assert_eq!(decoder.sequence(), 0);
        assert_eq!(decoder.client_scope(), Some(1));
        assert_eq!(decoder.global_flags(), Some(&[false; 7][..]));
    }

    #[test]
    fn streamed_create_and_absolute_region_are_decoded() {
        let mut content = vec![1];
        content.extend_from_slice(&7u32.to_le_bytes());
        content.extend_from_slice(&0u16.to_le_bytes());
        content.push(255);
        content.push(0); // null parent
        let decoder = ReplicationDecoder::new(schema(false));
        let stream = framed_stream_packet(13, 1, &content, &[0, 0, 4, 5, 6]);
        let tx = decoder.packet(&stream).unwrap();
        assert_eq!(tx.world_delta["actions"][0]["id"], "1:7");
        assert_eq!(tx.regions, vec![json!({"flags":0,"coordinate":[4,5,6]})]);
    }

    #[test]
    fn compact_direct_shared_create_set_matches_public_eager_receipt() {
        use crate::world::WorldStore;
        use serde_json::json;

        let mut property_schema = schema(true);
        property_schema.properties[0].type_id = 46;
        let decoder = ReplicationDecoder::new(property_schema);
        let text = "initial text payload ".repeat(40).into_bytes();
        let binary = (0..256).map(|value| value as u8).collect::<Vec<_>>();
        let updated = "updated text payload ".repeat(32).into_bytes();
        let mut wire = vec![131];
        append_shared_create(7, &text, true, &mut wire);
        append_shared_create(8, &binary, true, &mut wire);
        append_shared_create(9, &text, false, &mut wire);
        append_shared_set(7, &updated, true, &mut wire);
        append_shared_set(7, &updated, false, &mut wire);
        wire.push(0);

        let public = decoder.packet(&wire).unwrap();
        let compact = decoder.packet_compact(&wire).unwrap();
        assert_eq!(
            compact.packet.world_delta["actions"][0]["node"]["properties"]["Transparency"],
            Value::Null
        );
        assert_eq!(
            compact.packet.world_delta["actions"][2]["fields"]["Transparency"],
            Value::Null
        );
        assert_eq!(compact.shared_properties.len(), 5);
        let eager = compact.clone().into_eager().unwrap();
        assert_eq!(eager.world_delta, public.world_delta);
        assert_eq!(
            public.world_delta["actions"][0]["node"]["properties"]["Transparency"],
            bytes_value(&text)
        );
        assert_eq!(
            public.world_delta["actions"][2]["node"]["properties"]["Transparency"],
            json!(String::from_utf8(text.clone()).unwrap())
        );
        assert_eq!(eager.events, public.events);
        assert_eq!(eager.pings, public.pings);
        assert_eq!(eager.tags, public.tags);
        assert_eq!(eager.regions, public.regions);
        assert_eq!(eager.metadata, public.metadata);
        assert_eq!(eager.property_changes, public.property_changes);

        let empty = json!({"version":1,"sequence":0,"nodes":[]});
        let mut compact_world = WorldStore::from_snapshot(&empty).unwrap();
        let mut eager_world = WorldStore::from_snapshot(&empty).unwrap();
        {
            let resolver = decoder.shared_payload_resolver(&compact.packet);
            compact_world
                .apply_compact_delta_with_creates(
                    &compact.packet.world_delta, Some(&resolver),
                    &compact.shared_properties, &compact.created_properties,
                )
                .unwrap();
        }
        {
            let resolver = decoder.shared_payload_resolver(&public);
            eager_world
                .apply_delta_with_shared(&public.world_delta, Some(&resolver))
                .unwrap();
        }
        assert_eq!(compact_world.to_snapshot(), eager_world.to_snapshot());
        assert_eq!(
            compact_world
                .view()
                .read_only_node("1:7")
                .unwrap()
                .property("Transparency"),
            Some(json!(String::from_utf8(updated).unwrap()))
        );
    }

    #[test]
    fn compact_shared_encoding_preserves_known_vs_pending_utf8_refs() {
        use serde_json::json;

        let mut property_schema = schema(true);
        property_schema.properties[0].type_id = 46;
        let mut decoder = ReplicationDecoder::new(property_schema);
        let text = "known cache text ".repeat(32).into_bytes();
        let mut first = vec![131];
        append_shared_create(31, &text, true, &mut first);
        first.push(0);
        let accepted = decoder.packet(&first).unwrap();
        decoder.validate_commit(&accepted).unwrap();
        decoder.commit(&accepted).unwrap();

        let mut next = vec![131];
        append_shared_create(32, &text, false, &mut next);
        next.push(0);
        let eager = decoder.packet(&next).unwrap();
        let compact = decoder.packet_compact(&next).unwrap();
        assert_eq!(
            compact.clone().into_eager().unwrap().world_delta,
            eager.world_delta
        );
        assert_eq!(
            eager.world_delta["actions"][0]["node"]["properties"]["Transparency"],
            json!(String::from_utf8(text).unwrap())
        );
    }

    #[test]
    fn compact_create_duplicate_property_keeps_last_list_assignment() {
        let mut property_schema = schema(true);
        property_schema.properties[0].type_id = 46;
        let decoder = ReplicationDecoder::new(property_schema);
        let first = "first shared assignment ".repeat(20).into_bytes();
        let last = "last shared assignment ".repeat(20).into_bytes();
        let mut wire = vec![131, 2];
        append_instance_key(41, &mut wire);
        wire.extend_from_slice(&0u16.to_le_bytes());
        wire.push(0);
        wire.extend_from_slice(&digest_raw(&first));
        wire.push(255); // end first property list
        wire.push(0);
        wire.extend_from_slice(&digest_raw(&last));
        wire.push(255); // end second property list
        append_shared_entry(&first, &mut wire);
        append_shared_entry(&last, &mut wire);
        wire.push(0); // nil parent
        wire.push(0); // packet terminator

        let public = decoder.packet(&wire).unwrap();
        let compact = decoder.packet_compact(&wire).unwrap();
        assert_eq!(compact.shared_properties.len(), 1);
        assert_eq!(
            compact.clone().into_eager().unwrap().world_delta,
            public.world_delta
        );
        assert_eq!(
            public.world_delta["actions"][0]["node"]["properties"]["Transparency"],
            bytes_value(&last)
        );
    }

    #[test]
    fn compact_direct_shared_stream_create_matches_public_eager_receipt() {
        use crate::world::WorldStore;
        use serde_json::json;

        let mut property_schema = schema(true);
        property_schema.properties[0].type_id = 47;
        // The streamed item kind selects one property list; content starts
        // directly with the instance key, without a list-count byte.
        let mut content = Vec::new();
        append_instance_key(19, &mut content);
        content.extend_from_slice(&0u16.to_le_bytes());
        content.push(0); // property order index
        let binary = (0..256).map(|value| (value * 37) as u8).collect::<Vec<_>>();
        content.extend_from_slice(&digest_raw(&binary));
        content.push(255);
        content.push(0); // nil parent
        append_shared_entry(&binary, &mut content);
        let wire = framed_stream_packet(11, 1, &content, &[]);
        let decoder = ReplicationDecoder::new(property_schema);
        let public = decoder.packet(&wire).unwrap();
        let compact = decoder.packet_compact(&wire).unwrap();
        assert_eq!(
            compact.clone().into_eager().unwrap().world_delta,
            public.world_delta
        );
        assert_eq!(compact.shared_properties.len(), 1);

        let empty = json!({"version":1,"sequence":0,"nodes":[]});
        let mut world = WorldStore::from_snapshot(&empty).unwrap();
        let resolver = decoder.shared_payload_resolver(&compact.packet);
        world
            .apply_compact_delta_with_creates(
                &compact.packet.world_delta, Some(&resolver),
                &compact.shared_properties, &compact.created_properties,
            )
            .unwrap();
        assert_eq!(
            world
                .view()
                .read_only_node("1:19")
                .unwrap()
                .property("Transparency"),
            Some(
                json!({"$bytes_hex":binary.iter().map(|byte| format!("{byte:02x}")).collect::<String>()})
            )
        );
    }

    #[test]
    fn compact_path_keeps_remote_event_shared_values_eager() {
        use crate::schema::EventArgument;

        let mut event_schema = schema(false);
        event_schema.classes[0].events.push(0);
        event_schema.events.push(crate::schema::EventDesc {
            id: 0,
            class: 0,
            name: "OnClientEvent".into(),
            arguments: vec![EventArgument {
                type_id: 46,
                enum_id: 0,
            }],
        });
        let decoder = ReplicationDecoder::new(event_schema);
        let bytes = "event payload ".repeat(32).into_bytes();
        let mut wire = vec![131, 7];
        append_instance_key(7, &mut wire);
        wire.extend_from_slice(&0u16.to_le_bytes());
        wire.extend_from_slice(&digest_raw(&bytes));
        append_shared_entry(&bytes, &mut wire);
        wire.push(0);

        let eager = decoder.packet(&wire).unwrap();
        let compact = decoder.packet_compact(&wire).unwrap();
        assert!(compact.shared_properties.is_empty());
        let compact_eager = compact.into_eager().unwrap();
        assert_eq!(compact_eager.world_delta, eager.world_delta);
        assert_eq!(compact_eager.events, eager.events);
        assert_eq!(compact_eager.events[0]["arguments"][0], bytes_value(&bytes));
    }

    #[test]
    fn compact_path_keeps_nested_shared_property_values_eager() {
        use serde_json::json;

        let mut nested_schema = schema(true);
        nested_schema.properties[0].type_id = 29; // array of variants
        let decoder = ReplicationDecoder::new(nested_schema);
        let raw = "nested shared property ".repeat(32).into_bytes();
        let digest = digest_raw(&raw);
        let mut wire = vec![131, 2];
        append_instance_key(22, &mut wire);
        wire.extend_from_slice(&0u16.to_le_bytes());
        wire.push(0); // property order index
        append_varuint(1, &mut wire); // one variant
        wire.push(46); // shared string variant
        wire.extend_from_slice(&digest);
        wire.extend_from_slice(&[255, 255]);
        append_shared_entry(&raw, &mut wire);
        wire.push(0); // nil parent
        wire.push(0); // packet terminator

        let eager = decoder.packet(&wire).unwrap();
        let compact = decoder.packet_compact(&wire).unwrap();
        assert!(compact.shared_properties.is_empty());
        let compact_eager = compact.into_eager().unwrap();
        assert_eq!(compact_eager.world_delta, eager.world_delta);
        assert_eq!(
            compact_eager.world_delta["actions"][0]["node"]["properties"]["Transparency"],
            json!([bytes_value(&raw)])
        );
    }

    #[test]
    fn relative_stream_region_without_absolute_anchor_is_rejected() {
        let decoder = ReplicationDecoder::new(schema(false));
        let stream = framed_stream_packet(13, 0, &[], &[1]);
        assert!(decoder.packet(&stream).is_err());
        assert_eq!(decoder.sequence(), 0);
    }

    #[test]
    fn python_reference_value_vectors_match_normalized_json() {
        let fixture: Value = serde_json::from_str(include_str!(
            "../tests/fixtures/replication/python_reference_vectors.json"
        ))
        .unwrap();
        let schema = schema(false);
        for vector in fixture["vectors"].as_array().unwrap() {
            let bytes = decode_hex(vector["wire_hex"].as_str().unwrap());
            let mut reader = Reader::new(&bytes);
            let mut parser = parser(&schema);
            let kind = vector["type"].as_u64().unwrap() as u8;
            let actual = parser
                .value(
                    &mut reader,
                    kind,
                    vector["compressed"].as_bool().unwrap(),
                    0,
                    false,
                )
                .unwrap();
            assert_eq!(reader.remaining(), 0, "Python reference vector type {kind}");
            assert_eq!(
                actual, vector["expected"],
                "Python reference vector type {kind}"
            );
        }
    }

    #[test]
    fn item_21_attribute_strings_use_fixed_u32_lengths() {
        let decoder = ReplicationDecoder::new(schema(false));
        let mut packet = vec![131,21,1];
        packet.extend_from_slice(&7u32.to_le_bytes());
        packet.extend_from_slice(&[1,b'x',8,2,3,0,0,0,b'h',b'e',b'y',0]);
        let tx = decoder.packet(&packet).unwrap();
        assert_eq!(tx.world_delta["actions"][0]["attribute_update"],json!({"name":"x","known":true,"value":"hey"}));
        assert!(decode_received_attribute(&[2,3,b'h',b'e',b'y']).is_err());
        assert!(decode_received_attribute(&[2,0,0,1,0,0]).is_err());
    }

    #[test]
    fn packet_17_21_26_27_have_bounded_structured_decodes() {
        let decoder = ReplicationDecoder::new(schema(false));
        let mut stats = vec![131, 17];
        stats.extend_from_slice(&2u32.to_le_bytes());
        stats.extend([1, 1]);
        for value in [1.0f32, 2.0, 3.0, 4.0, 5.0] {
            stats.extend_from_slice(&value.to_le_bytes());
        }
        stats.push(0);
        let tx = decoder.packet(&stats).unwrap();
        assert_eq!(tx.metadata[0]["version"], 2);
        assert_eq!(tx.metadata[0]["final_values"][4], 5.0);

        let mut attribute = vec![131, 21, 1];
        attribute.extend_from_slice(&7u32.to_le_bytes());
        attribute.extend([1, b'x', 5, 4]);
        attribute.extend_from_slice(&42i32.to_le_bytes());
        attribute.push(0);
        let tx = decoder.packet(&attribute).unwrap();
        assert_eq!(tx.world_delta["actions"][0]["kind"], "attribute");
        assert_eq!(
            tx.world_delta["actions"][0]["attribute_update"]["value"],
            42
        );

        let mut focus = vec![131, 26];
        focus.extend_from_slice(&9u32.to_le_bytes());
        focus.extend([0, 1, 2, 3]);
        focus.extend_from_slice(&4i32.to_le_bytes());
        focus.extend_from_slice(&(-1.0f32).to_le_bytes());
        focus.extend([1, 0]);
        focus.extend_from_slice(&500u32.to_le_bytes());
        focus.push(0);
        let tx = decoder.packet(&focus).unwrap();
        assert_eq!(tx.metadata[0]["kind"], "replication_focus");
        assert_eq!(tx.metadata[0]["radius"], 4);
        assert_eq!(tx.metadata[0]["optional_float"], Value::Null);

        let mut remove = vec![131, 27];
        remove.extend_from_slice(&1u32.to_le_bytes());
        remove.push(1);
        remove.extend_from_slice(&7u32.to_le_bytes());
        remove.push(0);
        let tx = decoder.packet(&remove).unwrap();
        assert_eq!(tx.world_delta["actions"][0]["kind"], "remove");
        assert_eq!(tx.world_delta["actions"][0]["id"], "1:7");
    }

    #[test]
    fn cached_replication_subtype_two_validates_empty_batch_frame() {
        let mut compressed = Vec::new();
        zstd::stream::copy_encode(&[][..], &mut compressed, 0).unwrap();
        let mut packet = vec![131, 22, 2];
        packet.extend_from_slice(&(compressed.len() as u32).to_le_bytes());
        packet.extend_from_slice(&0u32.to_le_bytes());
        packet.extend(compressed);
        packet.extend_from_slice(&0u32.to_le_bytes()); // no instances
        packet.push(0); // no offsets
        packet.push(0); // terminator
        let decoder = ReplicationDecoder::new(schema(false));
        let tx = decoder.packet(&packet).unwrap();
        assert_eq!(tx.world_action_count(), 0);
    }

    #[test]
    fn cached_replication_consumes_consecutive_skip_ranges() {
        let mut content = vec![0xaa, 0xbb, 0xcc, 0xdd, 0xee];
        content.push(1);
        content.extend(7u32.to_le_bytes());
        content.extend(0u16.to_le_bytes());
        content.extend([255, 0]);
        let end = content.len() as u8;
        content.extend([0xab, 0xcd, 0xef]);
        let compressed = zstd::bulk::compress(&content, 1).unwrap();
        let mut packet = vec![131, 22, 2];
        packet.extend((compressed.len() as u32).to_le_bytes());
        packet.extend((content.len() as u32).to_le_bytes());
        packet.extend(compressed);
        packet.extend(1u32.to_le_bytes());
        packet.extend([4, 0, 3, 3, 2, end, 1, end + 1, 2, 0]);
        let decoder = ReplicationDecoder::new(schema(false));
        let tx = decoder.packet(&packet).unwrap();
        assert_eq!(tx.world_action_count(), 1);
        assert_eq!(tx.world_delta["actions"][0]["id"], "1:7");
        assert_eq!(tx.world_delta["actions"][0]["node"]["parent"], Value::Null);
    }

    #[test]
    fn ida_verified_id_data_opcodes_decode_and_reject_bogus_opcodes_and_region_flags() {
        let mut decoder = ReplicationDecoder::new(schema(false));

        // Opcode 4: MarkerItem
        let marker_wire =
            crate::replication_out::marker_reply(&[132, 0x78, 0x56, 0x34, 0x12]).unwrap();
        let marker_tx = decoder.packet(&marker_wire).unwrap();
        assert_eq!(
            marker_tx.metadata,
            vec![json!({"kind":"marker","id":0x1234_5678u32})]
        );
        assert!(decoder.packet(&[131, 4, 1, 2, 0]).is_err());

        // Opcode 8: RequestCharacterItem (C->S: u32 spawn_flags + u32_str avatar_token + Guid); 49 does NOT exist!
        let req_char_wire = crate::replication_out::request_character((1, 7)).unwrap();
        let req_char_tx = decoder.packet(&req_char_wire).unwrap();
        assert_eq!(
            req_char_tx.metadata,
            vec![json!({
                "kind": "request_character",
                "key": {"$ref": "1:7"},
                "spawn_flags": 0,
                "avatar_token": "",
            })]
        );
        let req_opts_wire =
            crate::replication_out::request_character_with_options((1, 9), 3, "tok").unwrap();
        let req_opts_tx = decoder.packet(&req_opts_wire).unwrap();
        assert_eq!(
            req_opts_tx.metadata,
            vec![json!({
                "kind": "request_character",
                "key": {"$ref": "1:9"},
                "spawn_flags": 3,
                "avatar_token": "tok",
            })]
        );
        assert!(decoder.packet(&[131, 49, 1, 7, 0, 0, 0, 0]).is_err());
        for bad_op in [23u8, 33, 34, 38, 42, 44, 45, 46, 47, 48, 49, 60] {
            assert!(
                decoder.packet(&[131, bad_op, 0]).is_err(),
                "expected invalid ID_DATA opcode {bad_op} to fail"
            );
        }

        // Opcode 5 & 6: PingItem / PingBackItem with extended flags (0x02 C->S stats, 0x10 float, 0x08 tracer)
        let mut ping_pkt = vec![131, 5, 0x02 | 0x04 | 0x08 | 0x10];
        ping_pkt.extend_from_slice(&123_456u64.to_le_bytes());
        ping_pkt.extend_from_slice(&99u32.to_le_bytes());
        for f in [60.0f32, 0.016, 1.0] {
            ping_pkt.extend_from_slice(&f.to_le_bytes());
        }
        ping_pkt.extend_from_slice(&10u32.to_le_bytes());
        ping_pkt.extend_from_slice(&20u32.to_le_bytes());
        ping_pkt.push(1); // unreliable = true
        ping_pkt.extend_from_slice(&777u32.to_le_bytes()); // extra_word (0x04)
        ping_pkt.extend_from_slice(&2.5f32.to_le_bytes()); // extra_float (0x10)
        ping_pkt.push(1); // tracer == 1
        ping_pkt.extend_from_slice(&8u32.to_le_bytes()); // 8-byte tracer block (4B len + 4B payload)
        ping_pkt.extend_from_slice(&[0xaa, 0xbb, 0xcc, 0xdd]);
        ping_pkt.push(0);
        let ping_tx = decoder.packet(&ping_pkt).unwrap();
        assert_eq!(ping_tx.pings.len(), 1);
        assert_eq!(ping_tx.pings[0]["extra_word"], 777);
        assert_eq!(ping_tx.pings[0]["extra_float"], 2.5);

        // Opcode 9 (PmcConfig / Rocky), 10 (CFrameAck), 12 (DeletePureObject), 15 (InstanceRemoval),
        // 18 (Other Items 4), 28 (StreamCapacityUpdate), 43 (RegionTerrainLodRemoval)
        let mut misc_cs = vec![131, 9, 4, 9, 0];
        for w in [1u32, 2, 3, 4, 5] {
            misc_cs.extend_from_slice(&w.to_le_bytes());
        }
        // 18 (count=1 -> skip 8 bytes + 3xu64; count=0xff -> u8=0 -> skip 4 bytes)
        misc_cs.extend_from_slice(&[18, 1]);
        misc_cs.extend_from_slice(&[0u8; 8]);
        for q in [10u64, 20, 30] {
            misc_cs.extend_from_slice(&q.to_le_bytes());
        }
        misc_cs.extend_from_slice(&[18, 0xff, 0, 1, 2, 3, 4, 0]);
        let misc_tx = decoder.packet(&misc_cs).unwrap();
        assert_eq!(misc_tx.metadata[0], json!({"kind":"pmc_config","subtype":4}));
        assert_eq!(misc_tx.metadata[1], json!({"kind":"rocky","subtype":0,"words":[1,2,3,4,5]}));
        assert_eq!(misc_tx.metadata[2]["words"], json!([10, 20, 30]));
        assert_eq!(misc_tx.metadata[3]["words"], Value::Null);

        // Opcode 14: RegionRemovalItem (inline + compressed with RbxStorage hash)
        let mut reg_rm = vec![131, 14, 0, (-4i8) as u8, 5, (-128i8) as u8];
        reg_rm.extend_from_slice(&42u32.to_le_bytes()); // gc_token
        reg_rm.extend_from_slice(&1u32.to_le_bytes()); // guid_count = 1
        reg_rm.push(0); // inline, no hash
        append_instance_key(77, &mut reg_rm);

        let mut comp_entries = Vec::new();
        append_instance_key(88, &mut comp_entries);
        comp_entries.push(4);
        comp_entries.extend_from_slice(b"hash");
        let comp_zstd = zstd::bulk::compress(&comp_entries, 1).unwrap();
        reg_rm.extend_from_slice(&[14, 1]);
        for coord in [-1000i32, 2000, -3000] {
            reg_rm.extend_from_slice(&coord.to_le_bytes());
        }
        reg_rm.extend_from_slice(&99u32.to_le_bytes());
        reg_rm.extend_from_slice(&1u32.to_le_bytes());
        reg_rm.push(3); // compressed | has_hash
        reg_rm.extend_from_slice(&(comp_zstd.len() as u32).to_le_bytes());
        reg_rm.extend_from_slice(&(comp_entries.len() as u32).to_le_bytes());
        reg_rm.extend_from_slice(&comp_zstd);
        reg_rm.push(0);
        let rm_tx = decoder.packet(&reg_rm).unwrap();
        assert_eq!(rm_tx.metadata[0]["coordinate"], json!([-4, 5, -128]));
        assert_eq!(rm_tx.metadata[0]["keys"], json!([{"$ref":"1:77"}]));
        assert_eq!(rm_tx.metadata[1]["coordinate"], json!([-1000, 2000, -3000]));
        assert_eq!(rm_tx.metadata[1]["keys"], json!([{"$ref":"1:88"}]));

        // Opcode 17 (StatsItem v6: MUST read 4 memory category tables!)
        let mut stats_v6 = vec![131, 17];
        stats_v6.extend_from_slice(&6u32.to_le_bytes());
        stats_v6.extend_from_slice(&512.5f64.to_le_bytes());
        for cat in ["dev", "internal", "placeScript", "coreScript"] {
            stats_v6.extend_from_slice(&1i32.to_le_bytes());
            stats_v6.extend_from_slice(&(cat.len() as u32).to_le_bytes());
            stats_v6.extend_from_slice(cat.as_bytes());
            stats_v6.extend_from_slice(&12.5f64.to_le_bytes());
        }
        stats_v6.push(0); // datastore disabled
        stats_v6.extend_from_slice(&[1, 1]); // empty jobs & scripts
        for f in [1.0f32, 2.0, 3.0, 4.0, 5.0] {
            stats_v6.extend_from_slice(&f.to_le_bytes());
        }
        stats_v6.push(0);
        let stats_tx = decoder.packet(&stats_v6).unwrap();
        assert_eq!(
            stats_tx.metadata[0]["memory"]["categories"]
                .as_array()
                .unwrap()
                .len(),
            4
        );

        // Opcode 22 subtype 5 (NetAssets), 24 (prefetch_info i32), 31 (qos kind 0..3), 37 (stream_pin)
        let zstd_empty = zstd::bulk::compress(b"netasset", 1).unwrap();
        let mut stream_misc = vec![131, 22, 5];
        stream_misc.extend_from_slice(&(zstd_empty.len() as u32).to_le_bytes());
        stream_misc.extend_from_slice(&8u32.to_le_bytes());
        stream_misc.extend_from_slice(&zstd_empty);
        // 24: prefetch_info (wide=1 -> 3xi32 + 2xi32)
        stream_misc.extend_from_slice(&[24, 1]);
        for n in [-10i32, 20, -30, 100, 200] {
            stream_misc.extend_from_slice(&n.to_le_bytes());
        }
        // 31: qos (kind=4 has NO string, kind=1 HAS u32_str)
        stream_misc.extend_from_slice(&[31, 4, 9, 31, 1, 2]);
        stream_misc.extend_from_slice(&2u32.to_le_bytes());
        stream_misc.extend_from_slice(b"ok");
        // 37: stream_pin (count=0, region loop [8|0, 0, 1, 2, 3, 1], Guid 1:7, i32 pin_id=42, bool pinned=true)
        stream_misc.push(37);
        stream_misc.extend_from_slice(&0u32.to_le_bytes());
        stream_misc.extend_from_slice(&[8, 0, 1, 2, 3, 1]); // (1,2,3) then +Y -> (1,3,3)
        append_instance_key(7, &mut stream_misc);
        stream_misc.extend_from_slice(&42i32.to_le_bytes());
        stream_misc.push(1);
        stream_misc.push(0);
        let sm_tx = decoder.packet(&stream_misc).unwrap();
        assert_eq!(sm_tx.metadata[0]["kind"], "cached_net_assets");
        assert_eq!(
            sm_tx.metadata[1],
            json!({"kind":"prefetch_info","center":[-10,20,-30],"values":[100,200]})
        );
        assert_eq!(sm_tx.metadata[2]["text"], Value::Null);
        assert_eq!(sm_tx.metadata[3]["text"], bytes_value(b"ok"));
        assert_eq!(sm_tx.metadata[4]["points"], json!([[1, 2, 3], [1, 3, 3]]));
        assert_eq!(sm_tx.metadata[4]["value"], 42);
        assert_eq!(sm_tx.metadata[4]["pinned"], true);

        // Opcode 13: codes 0..=4 + 0x08 work; codes 5..=7 MUST be rejected!
        let pos_regions = [131, 13, 0, 0, 0, 0, 8, 0, 10, 20, 30, 1 | 8, 2 | 8, 3 | 8, 4, 0];
        let reg_tx = decoder.packet(&pos_regions).unwrap();
        assert_eq!(
            reg_tx.regions,
            vec![
                json!({"flags":8,"coordinate":[10,20,30]}),
                json!({"flags":9,"coordinate":[10,21,30]}),
                json!({"flags":10,"coordinate":[10,21,31]}),
                json!({"flags":11,"coordinate":[11,21,31]}),
                json!({"flags":4}),
            ]
        );
        decoder.commit(&reg_tx).unwrap();
        for bad_code in [5u8, 6, 7] {
            let bad_wire = [131, 13, 0, 0, 0, 0, 8, 0, 1, 2, 3, bad_code, 0];
            assert!(
                decoder.packet(&bad_wire).is_err(),
                "expected region flag {bad_code} to be rejected"
            );
        }
    }

    #[test]
    fn tolerate_unknown_sets_skips_unknown_tail_only_after_valid_item() {
        struct EnvGuard(Option<std::ffi::OsString>);
        impl Drop for EnvGuard {
            fn drop(&mut self) {
                match &self.0 {
                    Some(val) => std::env::set_var("ROVE_TOLERATE_UNKNOWN_SETS", val),
                    None => std::env::remove_var("ROVE_TOLERATE_UNKNOWN_SETS"),
                }
            }
        }
        let _guard = EnvGuard(std::env::var_os("ROVE_TOLERATE_UNKNOWN_SETS"));

        let decoder = ReplicationDecoder::new(schema(false));
        let tail_packet = [131, 4, 42, 0, 0, 0, 250, 0xde, 0xad, 0xbe, 0xef];

        std::env::remove_var("ROVE_TOLERATE_UNKNOWN_SETS");
        assert!(decoder.packet(&tail_packet).is_err());

        std::env::set_var("ROVE_TOLERATE_UNKNOWN_SETS", "0");
        assert!(decoder.packet(&tail_packet).is_err());

        std::env::set_var("ROVE_TOLERATE_UNKNOWN_SETS", "1");
        assert!(decoder.packet(&[131, 250, 0xde, 0xad]).is_err());
        let tx = decoder.packet(&tail_packet).unwrap();
        assert_eq!(
            tx.metadata,
            vec![
                json!({"kind":"marker","id":42}),
                json!({"kind":"skipped_tail_opcode","opcode":250,"offset":6}),
            ]
        );
    }

    #[test]
    fn ida_verified_property_wire_types_decode_exact_field_widths_and_reject_unused_ids() {
        let mut s = schema(false);
        s.strings = vec!["".into(), "rbxasset://fonts/families/".into()];

        let check = |kind: u8, compressed: bool, bytes: &[u8], expected: Value| {
            let mut r = Reader::new(bytes);
            let mut p = parser(&s);
            let actual = p.value(&mut r, kind, compressed, 0, false).unwrap();
            assert_eq!(r.remaining(), 0, "trailing bytes for property type {kind}");
            assert_eq!(actual, expected, "mismatch for property type {kind}");
        };

        // Unused property IDs in RobloxPlayer.i64 must error!
        for bad_kind in [1u8, 4, 5, 23, 45, 64, 72] {
            assert!(
                parser(&s)
                    .value(&mut Reader::new(&[0; 16]), bad_kind, false, 0, false)
                    .is_err(),
                "expected unused property type {bad_kind} to fail"
            );
        }

        // Type 6 (ProtectedString cached = 16-byte hash + ContextTrail) & Type 8 (ContentId) in NewObjectItem list 0 & list 1!
        let mut create_schema = schema(false);
        create_schema.strings = vec!["".into(), "rbxassetid://".into()];
        create_schema.classes[0].properties = vec![0, 1];
        create_schema.properties = vec![
            PropertyDesc {
                id: 0,
                class: 0,
                name: "CachedProtected".into(),
                type_id: 6,
                enum_id: None,
                lr_type: None,
            },
            PropertyDesc {
                id: 1,
                class: 0,
                name: "MeshId".into(),
                type_id: 8,
                enum_id: None,
                lr_type: None,
            },
        ];
        create_schema.parent_property_id = 2;
        let protected_raw = b"protected source bytes";
        let mut create_pkt = vec![131, 2];
        append_instance_key(50, &mut create_pkt);
        create_pkt.extend_from_slice(&0u16.to_le_bytes());
        // Group 2 (list 0): prop 0 (type 6 -> 16B hash)
        create_pkt.push(0);
        create_pkt.extend_from_slice(&digest_raw(protected_raw));
        create_pkt.push(255);
        // Group 1 (list 1): prop 1 (type 8 -> compressed ContentId!)
        create_pkt.push(1);
        create_pkt.push((1 << 1) | 1); // prefix 1 ("rbxassetid://") + signed64 decimal 12345 (zigzag 24690)
        append_varuint(24690, &mut create_pkt);
        create_pkt.push(255);
        append_shared_entry(protected_raw, &mut create_pkt);
        create_pkt.push(0); // nil parent
        create_pkt.push(0); // end packet
        let create_dec = ReplicationDecoder::new(create_schema);
        let eager_tx = create_dec.packet(&create_pkt).unwrap();
        let compact_tx = create_dec.packet_compact(&create_pkt).unwrap();
        assert_eq!(
            eager_tx.world_delta["actions"][0]["node"]["properties"]["CachedProtected"],
            bytes_value(protected_raw)
        );
        assert_eq!(
            eager_tx.world_delta["actions"][0]["node"]["properties"]["MeshId"],
            json!("rbxassetid://12345")
        );
        assert_eq!(
            compact_tx.into_eager().unwrap().world_delta,
            eager_tx.world_delta
        );

        // Type 15 (Ray), 16 (Faces i32 LE), 17 (Axes i32 LE), 24 (Vector2int16), 25 (Vector3int16)
        let mut ray_wire = Vec::new();
        for f in [1.0f32, 2.0, 3.0, 0.0, -1.0, 0.5] {
            ray_wire.extend_from_slice(&f.to_le_bytes());
        }
        check(
            15,
            false,
            &ray_wire,
            json!({"$ray":[{"$vector3":[1.0,2.0,3.0]},{"$vector3":[0.0,-1.0,0.5]}]}),
        );
        check(16, true, &(0xffff_ff2au32 as i32).to_le_bytes(), json!({"$faces": 0x2a}));
        check(17, true, &(0xffff_ff05u32 as i32).to_le_bytes(), json!({"$axes": 0x05}));

        let mut v2i_wire = Vec::new();
        for n in [-32_000i16, 12_345] {
            v2i_wire.extend_from_slice(&n.to_le_bytes());
        }
        check(24, false, &v2i_wire, json!({"$vector2int16":[-32_000,12_345]}));

        let mut v3i_wire = Vec::new();
        for n in [-100i16, 0, 32_767] {
            v3i_wire.extend_from_slice(&n.to_le_bytes());
        }
        check(25, false, &v3i_wire, json!({"$vector3int16":[-100,0,32_767]}));

        // Type 26 (CFrame Matrix) & Type 50 (OptionalCFrame Matrix)
        let mut cf26 = Vec::new();
        for f in [1.0f32, 2.0, 3.0] {
            cf26.extend_from_slice(&f.to_le_bytes());
        }
        cf26.push(2); // identity
        check(
            26,
            true,
            &cf26,
            json!({"$cframe":{"position":[1.0,2.0,3.0],"rotation":[1.0,0.0,0.0,0.0,1.0,0.0,0.0,0.0,1.0]}}),
        );
        check(50, true, &[0], Value::Null);
        let mut opt50 = vec![0x80 | 2];
        for f in [4.0f32, 5.0, 6.0] {
            opt50.extend_from_slice(&f.to_le_bytes());
        }
        check(
            50,
            true,
            &opt50,
            json!({"$cframe":{"position":[4.0,5.0,6.0],"rotation":[1.0,0.0,0.0,0.0,1.0,0.0,0.0,0.0,1.0]}}),
        );

        // Type 35, 36, 38, 39, 42 (Region3), 43 (Region3int16)
        let mut reg3_wire = Vec::new();
        for f in [-1.0f32, -2.0, -3.0, 4.0, 5.0, 6.0] {
            reg3_wire.extend_from_slice(&f.to_le_bytes());
        }
        check(
            42,
            false,
            &reg3_wire,
            json!({"$region3":[{"$vector3":[-1.0,-2.0,-3.0]},{"$vector3":[4.0,5.0,6.0]}]}),
        );

        let mut reg3i_wire = Vec::new();
        for n in [-10i16, -20, -30, 40, 50, 60] {
            reg3i_wire.extend_from_slice(&n.to_le_bytes());
        }
        check(
            43,
            false,
            &reg3i_wire,
            json!({"$region3int16":[{"$vector3int16":[-10,-20,-30]},{"$vector3int16":[40,50,60]}]}),
        );

        let mut col_kp_wire = Vec::new();
        for f in [0.5f32, 0.25, 0.5, 1.0, 0.0] {
            col_kp_wire.extend_from_slice(&f.to_le_bytes());
        }
        check(
            39,
            true,
            &col_kp_wire,
            json!({"$color_keypoint":[0.5,{"$color3":[0.25,0.5,1.0]}]}),
        );

        // Type 52 (UniqueId: random u64 + time u32 + index u32 = 16B)
        let mut uid_wire = Vec::new();
        uid_wire.extend_from_slice(&0xfeed_face_cafe_babeu64.to_le_bytes());
        uid_wire.extend_from_slice(&0x6543_2100u32.to_le_bytes());
        uid_wire.extend_from_slice(&7u32.to_le_bytes());
        check(
            52,
            true,
            &uid_wire,
            json!({"$unique_id":{"index":7,"time":0x6543_2100u32,"random":0xfeed_face_cafe_babeu64}}),
        );

        // Type 53 (PathWaypoint) & Type 54 (Font: u16 + u8 + u32_str (\ -> /) + u32_str)
        let mut wp_wire = Vec::new();
        for f in [10.0f32, 20.0, 30.0] {
            wp_wire.extend_from_slice(&f.to_le_bytes());
        }
        wp_wire.push(1);
        wp_wire.extend_from_slice(&4u32.to_le_bytes());
        wp_wire.extend_from_slice(b"jump");
        check(
            53,
            true,
            &wp_wire,
            json!({"$path_waypoint":{"position":[10.0,20.0,30.0],"action":1,"label":"jump"}}),
        );

        let family_raw = b"rbxasset://fonts\\families\\BuilderSans.json";
        let cached_raw = b"rbxasset://fonts/BuilderSans-BoldItalic.otf";
        let mut font_wire = Vec::new();
        font_wire.extend_from_slice(&700u16.to_le_bytes());
        font_wire.push(1);
        font_wire.extend_from_slice(&(family_raw.len() as u32).to_le_bytes());
        font_wire.extend_from_slice(family_raw);
        font_wire.extend_from_slice(&(cached_raw.len() as u32).to_le_bytes());
        font_wire.extend_from_slice(cached_raw);
        check(
            54,
            true,
            &font_wire,
            json!({
                "$font": {
                    "family": "rbxasset://fonts/families/BuilderSans.json",
                    "weight": 700,
                    "style": 1,
                    "cached_face_id": "rbxasset://fonts/BuilderSans-BoldItalic.otf",
                }
            }),
        );

        // Type 57 (AdaptivePV mode on ReplicationDecoder), 58 (FACS), 59|60 (NetAsset), 61 (Content Opaque), 62, 63, 70, 71
        let mut p_adaptive = parser(&s);
        p_adaptive.adaptive_pv = true;
        let mut r_apv = Reader::new(&[0x61]);
        let apv_val = p_adaptive.value(&mut r_apv, 57, true, 0, false).unwrap();
        assert_eq!(apv_val["wire_format"], "adaptive_pv");

        let mut facs_wire = vec![3];
        for w in [1u16, 2, 3] {
            facs_wire.extend_from_slice(&w.to_le_bytes());
        }
        facs_wire.extend_from_slice(&[2, 0xab, 0xcd]);
        check(
            58,
            true,
            &facs_wire,
            json!({"$facs":{"flags":3,"words":[1,2,3],"data":"abcd"}}),
        );

        // 59 & 60 with schema.lr_types populated vs empty
        let mut lr_wire = Vec::new();
        lr_wire.extend_from_slice(&11u64.to_le_bytes());
        append_varuint(22, &mut lr_wire);
        lr_wire.extend_from_slice(&33u64.to_le_bytes());
        check(59, true, &lr_wire, json!({"lr_reference":{"identity":11,"index":22,"type_word":33}}));
        check(60, true, &lr_wire, json!({"lr_reference":{"identity":11,"index":22,"type_word":33}}));

        let mut s_lr = s.clone();
        s_lr.lr_types = vec![vec![99, 1, 0]];
        let mut null_lr = Vec::new();
        append_varuint(0xffff, &mut null_lr);
        let mut r_lr0 = Reader::new(&null_lr);
        assert_eq!(
            parser(&s_lr).value(&mut r_lr0, 59, true, 0, false).unwrap(),
            Value::Null
        );
        let mut idx_lr = vec![0]; // schema_idx = 0
        idx_lr.extend_from_slice(&77u64.to_le_bytes());
        append_varuint(5, &mut idx_lr);
        let mut r_lr1 = Reader::new(&idx_lr);
        assert_eq!(
            parser(&s_lr).value(&mut r_lr1, 60, true, 0, false).unwrap(),
            json!({"lr_reference":{"identity":77,"index":5,"type_word":99,"schema_index":0}})
        );

        // 61: Content (0=Null, 1=Uri, 2=Object, 3=Opaque varuint32_string!)
        check(61, false, &[0], Value::Null);
        let mut content_uri = vec![1];
        append_varuint(18, &mut content_uri);
        content_uri.extend_from_slice(b"rbxassetid://12345");
        check(61, false, &content_uri, json!("rbxassetid://12345"));
        let mut content_obj = vec![2, 1];
        content_obj.extend_from_slice(&42u32.to_le_bytes());
        check(61, false, &content_obj, json!({"$ref":"1:42"}));
        let mut content_opaque = vec![3];
        append_varuint(6, &mut content_opaque);
        content_opaque.extend_from_slice(b"opaque");
        check(61, true, &content_opaque, json!("opaque"));
        assert!(parser(&s)
            .value(&mut Reader::new(&[4]), 61, false, 0, false)
            .is_err());

        // 62 (PredictionTimestamp) & 63 (SlimPayload) & 70/71 (TweenInfo)
        check(62, true, &42u64.to_le_bytes(), json!(42));
        check(63, true, &[0], json!({"$slim_payload":[]}));
        let mut slim = vec![1, 10, 20, 30];
        slim.extend_from_slice(&0x1234_5678u32.to_le_bytes());
        slim.push(7);
        check(
            63,
            true,
            &slim,
            json!({"$slim_payload":[{"pos":[10,20,30],"quat":0x1234_5678u32,"flag":7}]}),
        );

        let mut tween70 = Vec::new();
        tween70.extend_from_slice(&1.5f32.to_le_bytes());
        tween70.extend_from_slice(&0.0f32.to_le_bytes());
        tween70.extend_from_slice(&0i32.to_le_bytes());
        tween70.extend_from_slice(&[2, 1, 0]);
        check(
            70,
            true,
            &tween70,
            json!({"$tween_info":{"time":1.5,"delay_time":0.0,"repeat_count":0,"easing_style":2,"easing_direction":1,"reverses":false}}),
        );
    }

    #[test]
    fn ida_verified_attribute_wire_types_1_through_42_decode_cleanly() {
        let mut replicate_blob = Vec::new();
        let mut entries: Vec<(&str, Vec<u8>, Value)> = Vec::new();

        // Tag 7: ValueArray [Nil(1), Int32(4), Int64(38)]
        let mut arr_bytes = vec![7];
        arr_bytes.extend_from_slice(&3u32.to_le_bytes());
        arr_bytes.push(1); // Nil
        arr_bytes.push(4);
        arr_bytes.extend_from_slice(&(-7i32).to_le_bytes());
        arr_bytes.push(38);
        arr_bytes.extend_from_slice(&(-9_007_199_254_740_993i64).to_le_bytes());
        entries.push(("arr", arr_bytes, json!([null, -7, -9_007_199_254_740_993i64])));

        // Tag 8: ValueMap {"k": true}
        let mut map_bytes = vec![8];
        map_bytes.extend_from_slice(&1u32.to_le_bytes());
        map_bytes.extend_from_slice(&1u32.to_le_bytes());
        map_bytes.push(b'k');
        map_bytes.extend_from_slice(&[3, 1]);
        entries.push(("map", map_bytes, json!({"k": true})));

        // Tag 38: Int64
        let mut i64_bytes = vec![38];
        i64_bytes.extend_from_slice(&(-9_007_199_254_740_993i64).to_le_bytes());
        entries.push(("i64", i64_bytes, json!(-9_007_199_254_740_993i64)));

        // Tag 11..20
        let mut ray_bytes = vec![11];
        for f in [1.0f32, 2.0, 3.0, 0.0, 1.0, 0.0] {
            ray_bytes.extend_from_slice(&f.to_le_bytes());
        }
        entries.push((
            "ray",
            ray_bytes,
            json!({"$ray":[{"$vector3":[1.0,2.0,3.0]},{"$vector3":[0.0,1.0,0.0]}]}),
        ));

        let mut faces_bytes = vec![12];
        faces_bytes.extend_from_slice(&0xffff_ff2au32.to_le_bytes());
        entries.push(("faces", faces_bytes, json!({"$faces": 0x2a})));

        let mut axes_bytes = vec![13];
        axes_bytes.extend_from_slice(&0xffff_ff0du32.to_le_bytes());
        entries.push(("axes", axes_bytes, json!({"$axes": 0x05})));

        let mut v2i_bytes = vec![18];
        v2i_bytes.extend_from_slice(&(-512i16).to_le_bytes());
        v2i_bytes.extend_from_slice(&1024i16.to_le_bytes());
        entries.push(("v2i", v2i_bytes, json!({"$vector2int16":[-512, 1024]})));

        let mut v3i_bytes = vec![19];
        for n in [-1i16, 2, -3] {
            v3i_bytes.extend_from_slice(&n.to_le_bytes());
        }
        entries.push(("v3i", v3i_bytes, json!({"$vector3int16":[-1, 2, -3]})));

        let mut cf_id_bytes = vec![20];
        for f in [4.0f32, 5.0, 6.0] {
            cf_id_bytes.extend_from_slice(&f.to_le_bytes());
        }
        cf_id_bytes.push(2);
        entries.push((
            "cf_id",
            cf_id_bytes,
            json!({"$cframe":{"position":[4.0,5.0,6.0],"rotation":[1.0,0.0,0.0,0.0,1.0,0.0,0.0,0.0,1.0]}}),
        ));

        // Tag 21: EnumItem (unconditionally u32_str + u32)
        let mut enum_named = vec![21];
        enum_named.extend_from_slice(&8u32.to_le_bytes());
        enum_named.extend_from_slice(b"Material");
        enum_named.extend_from_slice(&288u32.to_le_bytes());
        entries.push((
            "enum_named",
            enum_named,
            json!({"$enum":{"type":"Material","value":288}}),
        ));

        // Tag 22 (Null), 24 (NumberKp), 26 (ColorKp), 29 (Phys), 30 (Color3u8), 31 (Region3), 32 (Region3i16), 33 (Font)
        entries.push(("noop22", vec![22], Value::Null));

        let mut nkp = vec![24];
        for f in [0.125f32, 0.5, 2.0] {
            nkp.extend_from_slice(&f.to_le_bytes());
        }
        entries.push(("nkp", nkp, json!({"$number_keypoint":[0.5, 2.0, 0.125]})));

        let mut ckp = vec![26];
        for f in [0.0f32, 0.5, 1.0, 0.5, 0.25] {
            ckp.extend_from_slice(&f.to_le_bytes());
        }
        entries.push((
            "ckp",
            ckp,
            json!({"$color_keypoint":[0.5,{"$color3":[1.0,0.5,0.25]}]}),
        ));

        entries.push(("phys0", vec![29, 0], Value::Null));
        entries.push(("c3u8", vec![30, 0, 255, 0], json!({"$color3":[0.0, 1.0, 0.0]})));

        let mut reg3 = vec![31];
        for f in [-1.0f32, -2.0, -3.0, 1.0, 2.0, 3.0] {
            reg3.extend_from_slice(&f.to_le_bytes());
        }
        entries.push((
            "reg3",
            reg3,
            json!({"$region3":[{"$vector3":[-1.0,-2.0,-3.0]},{"$vector3":[1.0,2.0,3.0]}]}),
        ));

        let mut reg3i = vec![32];
        for n in [-1i16, -2, -3, 1, 2, 3] {
            reg3i.extend_from_slice(&n.to_le_bytes());
        }
        entries.push((
            "reg3i",
            reg3i,
            json!({"$region3int16":[{"$vector3int16":[-1,-2,-3]},{"$vector3int16":[1,2,3]}]}),
        ));

        let mut font_bytes = vec![33];
        font_bytes.extend_from_slice(&600u16.to_le_bytes());
        font_bytes.push(0);
        let fam = b"rbxasset://fonts/families/GothamSSm.json";
        font_bytes.extend_from_slice(&(fam.len() as u32).to_le_bytes());
        font_bytes.extend_from_slice(fam);
        font_bytes.extend_from_slice(&0u32.to_le_bytes());
        entries.push((
            "font",
            font_bytes,
            json!({
                "$font": {
                    "family": "rbxasset://fonts/families/GothamSSm.json",
                    "weight": 600,
                    "style": 0,
                    "cached_face_id": "",
                }
            }),
        ));

        // Tag 34 (SecCap), 35 (UDim3), 36 (TweenInfo v1), 37 (InstanceRef), 39 (Content URI), 40 (Buffer), 42 (TweenInfo v2)
        let mut seccap = vec![34];
        seccap.extend_from_slice(&77u64.to_le_bytes());
        entries.push(("seccap", seccap, json!(77)));

        let mut udim3 = vec![35];
        for (s, o) in [(0.5f32, 10i32), (1.0, -5), (0.0, 20)] {
            udim3.extend_from_slice(&s.to_le_bytes());
            udim3.extend_from_slice(&o.to_le_bytes());
        }
        entries.push((
            "udim3",
            udim3,
            json!({"$udim3":[{"$udim":[0.5,10]},{"$udim":[1.0,-5]},{"$udim":[0.0,20]}]}),
        ));

        let mut tw36 = vec![36];
        tw36.extend_from_slice(&1.0f32.to_le_bytes());
        tw36.extend_from_slice(&0.0f32.to_le_bytes());
        tw36.extend_from_slice(&0i32.to_le_bytes());
        tw36.extend_from_slice(&2u32.to_le_bytes());
        tw36.extend_from_slice(&1u32.to_le_bytes());
        tw36.push(0);
        entries.push((
            "tw36",
            tw36,
            json!({"$tween_info":{"time":1.0,"delay_time":0.0,"repeat_count":0,"easing_style":2,"easing_direction":1,"reverses":false}}),
        ));

        let mut iref = vec![37, 1];
        iref.extend_from_slice(&42u32.to_le_bytes());
        entries.push(("iref", iref, json!({"$ref":"1:42"})));

        let mut curi = vec![39];
        curi.extend_from_slice(&14u32.to_le_bytes());
        curi.extend_from_slice(b"rbxassetid://9");
        entries.push(("curi", curi, json!("rbxassetid://9")));

        let mut buf40 = vec![40];
        buf40.extend_from_slice(&2u32.to_le_bytes());
        buf40.extend_from_slice(&[0xca, 0xfe]);
        entries.push(("buf40", buf40, json!({"$buffer_hex":"cafe"})));

        let mut tw42 = vec![42];
        tw42.extend_from_slice(&2.0f32.to_le_bytes());
        tw42.extend_from_slice(&0.5f32.to_le_bytes());
        tw42.extend_from_slice(&1i32.to_le_bytes());
        tw42.extend_from_slice(&12u32.to_le_bytes());
        tw42.extend_from_slice(&0u32.to_le_bytes());
        tw42.push(1);
        tw42.extend_from_slice(&0.8f32.to_le_bytes());
        tw42.extend_from_slice(&0.2f32.to_le_bytes());
        entries.push(("tw42", tw42, json!({
            "$tween_info": {
                "time": 2.0,
                "delay_time": 0.5,
                "repeat_count": 1,
                "easing_style": 12,
                "easing_direction": 0,
                "reverses": true,
                "params": [0.800000011920929, 0.20000000298023224],
            }
        })));

        replicate_blob.extend_from_slice(&(entries.len() as u32).to_le_bytes());
        let mut expected_map = serde_json::Map::new();
        for (name, raw, expected) in &entries {
            assert_eq!(&decode_received_attribute(raw).unwrap(), expected);
            replicate_blob.extend_from_slice(&(name.len() as u32).to_le_bytes());
            replicate_blob.extend_from_slice(name.as_bytes());
            replicate_blob.extend_from_slice(raw);
            expected_map.insert((*name).to_owned(), expected.clone());
        }
        let snap = crate::received_attributes::snapshot(&bytes_value(&replicate_blob));
        assert_eq!(snap["attributes_known"], json!(true));
        assert_eq!(snap["attributes"], Value::Object(expected_map));

        // Reject invalid CFrame selectors, truncated EnumItem/Font, bad sequence counts, tag 41, and [255].
        let mut bad_cf_parallel = vec![20];
        for f in [0.0f32, 0.0, 0.0] {
            bad_cf_parallel.extend_from_slice(&f.to_le_bytes());
        }
        bad_cf_parallel.push(1);
        assert!(decode_received_attribute(&bad_cf_parallel).is_err());

        let mut bad_cf_oob = bad_cf_parallel[..13].to_vec();
        bad_cf_oob.push(37);
        assert!(decode_received_attribute(&bad_cf_oob).is_err());

        assert!(decode_received_attribute(&[21, 1, 2, 3]).is_err());
        assert!(decode_received_attribute(&[21, 1, 0, 0, 0]).is_err());
        assert!(decode_received_attribute(&[33, 0, 1, 0, 5, 0, 0, 0, b'a']).is_err());
        assert!(decode_received_attribute(&[23, 1, 0, 0, 0]).is_err());
        assert!(decode_received_attribute(&[41]).is_err());
        assert!(decode_received_attribute(&[255]).is_err());
    }

    #[test]
    fn eager_multi_property_part_packing_and_stack_key_helpers_preserve_exact_parity() {
        let mut part_schema = schema(false);
        part_schema.strings = vec!["".into(), "rbxassetid://".into()];
        part_schema.names = vec!["Part".into()];
        part_schema.classes[0].properties = vec![0, 1, 2, 3];
        part_schema.properties = vec![
            PropertyDesc {
                id: 0,
                class: 0,
                name: "Name".into(),
                type_id: 49,
                enum_id: None,
                lr_type: None,
            },
            PropertyDesc {
                id: 1,
                class: 0,
                name: "Anchored".into(),
                type_id: 9,
                enum_id: None,
                lr_type: None,
            },
            PropertyDesc {
                id: 2,
                class: 0,
                name: "Transparency".into(),
                type_id: 11,
                enum_id: None,
                lr_type: None,
            },
            PropertyDesc {
                id: 3,
                class: 0,
                name: "MeshId".into(),
                type_id: 8,
                enum_id: None,
                lr_type: None,
            },
        ];
        part_schema.parent_property_id = 4;

        let mut wire = vec![131];
        for idx in 1..=32u32 {
            wire.push(2);
            append_instance_key(idx, &mut wire);
            wire.extend_from_slice(&0u16.to_le_bytes());
            wire.extend_from_slice(&[0, 128, 1, (idx % 2) as u8, 2]);
            wire.extend_from_slice(&(idx as f32 / 64.0).to_le_bytes());
            wire.extend_from_slice(&[3, (1 << 1) | 1]);
            append_varuint(u64::from(idx) * 2, &mut wire); // positive zigzag decimal
            wire.extend_from_slice(&[255, 255, 0]);
        }
        wire.push(0);

        let dec = ReplicationDecoder::new(part_schema);
        let eager = dec.packet(&wire).unwrap();
        let compact = dec.packet_compact(&wire).unwrap();
        assert_eq!(compact.created_properties.len(), 32);
        for action in compact.packet.world_delta["actions"].as_array().unwrap() {
            let props = action["node"]["properties"].as_object().unwrap();
            assert_eq!(props.len(), 1);
            assert_eq!(props.get("Name"), Some(&json!("Part")));
        }
        assert_eq!(compact.into_eager().unwrap().world_delta, eager.world_delta);

        // Verify stack key & signed decimal formatters at extreme bounds.
        let mut key_buf = [0u8; 32];
        assert_eq!(
            format_key_stack(u64::MAX, u32::MAX, &mut key_buf),
            format!("{}:{}", u64::MAX, u32::MAX)
        );
        let mut i64_buf = [0u8; 24];
        assert_eq!(format_i64_stack(i64::MIN, &mut i64_buf), i64::MIN.to_string());
        assert_eq!(format_i64_stack(0, &mut i64_buf), "0");
    }
}
