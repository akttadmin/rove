//! keep one shared world instead of copying the whole thing for every actor.
//! `WorldStore` holds the latest received state. a `WorldView` shares that base
//! and keeps local edits in a small overlay, so forking a view stays cheap.
//! ids, names, keys, metadata and node records are shared internally.
//! json is just for the public boundary.

use crate::packed_properties::{
    intern_property_key, packed_value_layout_bytes, CompactCreatedProperties,
    CompactSharedProperty, PackedProperties, SharedPayloadResolver, SharedPropertyValue,
};
use crate::shared_payload::SharedPayload;
use serde_json::{Map, Number, Value};
use std::{
    cell::RefCell,
    collections::{hash_map::DefaultHasher, BTreeMap, HashMap, HashSet, VecDeque},
    hash::{Hash, Hasher},
    io,
    mem::size_of,
    sync::{Arc, Mutex, Weak},
};

// Smaller shards stay in the allocator's small pages and copy less data
// when a received update changes just one immutable world-index bucket.
const SHARD_COUNT: usize = 1024;
const REQUIRED_VERSION: u64 = 1;
const MAX_PENDING_EVENTS: usize = 4096;
// real captures can have around 40k nodes. keep a limit, but do not cut
// valid worlds off at the old tiny-fixture cap.
const MAX_NODES: usize = 400_000;

// The immutable record already owns its ID. Keep one index entry with its
// receipt-order position instead of two hash maps carrying duplicate ID keys.
#[derive(Clone, Default)]
struct NodeMap {
    entries: hashbrown::HashTable<(Arc<NodeRecord>, usize)>,
    hashes: std::collections::hash_map::RandomState,
}

impl NodeMap {
    fn hash(&self, id: &str) -> u64 {
        std::hash::BuildHasher::hash_one(&self.hashes, id)
    }
    fn get(&self, id: &str) -> Option<&Arc<NodeRecord>> {
        self.entries.find(self.hash(id), |(node, _)| node.id.as_ref() == id).map(|(node, _)| node)
    }
    fn position(&self, id: &str) -> Option<usize> {
        self.entries.find(self.hash(id), |(node, _)| node.id.as_ref() == id).map(|(_, position)| *position)
    }
    fn insert(&mut self, record: Arc<NodeRecord>, position: usize) {
        let hash = self.hash(&record.id);
        if let Some(entry) = self.entries.find_mut(hash, |(node, _)| node.id == record.id) {
            *entry = (record, position);
        } else {
            let hashes = &self.hashes;
            self.entries.insert_unique(hash, (record, position), |(node, _)| {
                std::hash::BuildHasher::hash_one(hashes, node.id.as_ref())
            });
        }
    }
    fn remove(&mut self, id: &str) -> Option<(Arc<NodeRecord>, usize)> {
        let hash = self.hash(id);
        let removed = self
            .entries
            .find_entry(hash, |(node, _)| node.id.as_ref() == id)
            .ok()
            .map(|entry| entry.remove().0);
        if removed.is_some() {
            self.maybe_shrink();
        }
        removed
    }
    fn maybe_shrink(&mut self) {
        let len = self.entries.len();
        let cap = self.entries.capacity();
        if len == 0 {
            if cap > 0 {
                self.entries = hashbrown::HashTable::new();
            }
        } else if cap >= 16 && cap > len.saturating_mul(4) {
            let hashes = &self.hashes;
            self.entries.shrink_to(len.saturating_mul(2).max(4), |(node, _)| {
                std::hash::BuildHasher::hash_one(hashes, node.id.as_ref())
            });
        }
    }
    fn values(&self) -> impl Iterator<Item = &Arc<NodeRecord>> {
        self.entries.iter().map(|(node, _)| node)
    }
    fn keys(&self) -> impl Iterator<Item = &Arc<str>> {
        self.values().map(|node| &node.id)
    }
    fn capacity(&self) -> usize { self.entries.capacity() }
}

const MAX_INTERNED_METADATA_BYTES: usize = 512;
const MAX_METADATA_INTERN_BUCKETS: usize = 4096;
const MAX_METADATA_INTERN_COLLISIONS: usize = 8;
const METADATA_PRUNE_INTERVAL: usize = 256;
const INTERN_PRUNE_INTERVAL: usize = 8;
const INTERN_PRUNE_BUCKETS_PER_TICK: usize = 16;
const INTERN_PRUNE_ENTRIES_PER_BUCKET: usize = 4;
const INTERN_PRUNE_BYTES_THRESHOLD: usize = 32 * 1024;
const INTERN_SHRINK_MIN_CAPACITY: usize = 64;
const INTERN_SHRINK_MAX_LEN: usize = 16;

#[derive(Default)]
struct MetadataInterner {
    buckets: HashMap<u64, Vec<Weak<MetadataBacking>>>,
    skipped_new_keys: usize,
}

thread_local! {
    // Weak bounded buckets do not pin metadata after its nodes/views are gone.
    // The key is only a hash; equality is checked against canonical JSON bytes.
    static PACKED_METADATA_INTERN: RefCell<MetadataInterner> =
        RefCell::new(MetadataInterner::default());
}

struct BoundedJsonBytes {
    buf: [u8; MAX_INTERNED_METADATA_BYTES],
    len: usize,
    exceeded: bool,
}

impl io::Write for BoundedJsonBytes {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        let next_len = self.len.saturating_add(bytes.len());
        if next_len > MAX_INTERNED_METADATA_BYTES {
            self.exceeded = true;
            return Err(io::Error::new(
                io::ErrorKind::Other,
                "metadata interning bound",
            ));
        }
        self.buf[self.len..next_len].copy_from_slice(bytes);
        self.len = next_len;
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

fn with_bounded_metadata_bytes<R>(
    map: &Map<String, Value>,
    f: impl FnOnce(Option<&[u8]>) -> R,
) -> R {
    if map.is_empty() {
        return f(Some(b"{}"));
    }
    let mut writer = BoundedJsonBytes {
        buf: [0u8; MAX_INTERNED_METADATA_BYTES],
        len: 0,
        exceeded: false,
    };
    match serde_json::to_writer(&mut writer, map) {
        Ok(()) => f(Some(&writer.buf[..writer.len])),
        Err(_) if writer.exceeded => f(None),
        Err(_) => f(None),
    }
}

fn intern_empty_metadata() -> Arc<MetadataBacking> {
    let mut hasher = DefaultHasher::new();
    b"{}".as_slice().hash(&mut hasher);
    let hash = hasher.finish();
    if let Some(shared) = PACKED_METADATA_INTERN.with(|cell| cell.borrow_mut().find(hash, b"{}")) {
        return shared;
    }
    let packed = Arc::new(MetadataBacking::Packed(PackedProperties::empty()));
    PACKED_METADATA_INTERN.with(|cell| cell.borrow_mut().insert(hash, &packed));
    packed
}

fn intern_packed_metadata(map: &Map<String, Value>) -> Result<Arc<MetadataBacking>, String> {
    if map.is_empty() {
        return Ok(intern_empty_metadata());
    }
    PackedProperties::validate_map(map)?;
    with_bounded_metadata_bytes(map, |canonical| {
        let Some(canonical) = canonical else {
            return Ok(Arc::new(MetadataBacking::Packed(
                PackedProperties::new_validated(map)?,
            )));
        };
        let mut hasher = DefaultHasher::new();
        canonical.hash(&mut hasher);
        let hash = hasher.finish();
        if let Some(shared) =
            PACKED_METADATA_INTERN.with(|cell| cell.borrow_mut().find(hash, canonical))
        {
            return Ok(shared);
        }
        let packed = Arc::new(MetadataBacking::Packed(PackedProperties::new_validated(map)?));
        PACKED_METADATA_INTERN.with(|cell| cell.borrow_mut().insert(hash, &packed));
        Ok(packed)
    })
}

impl MetadataInterner {
    fn find(&mut self, hash: u64, canonical: &[u8]) -> Option<Arc<MetadataBacking>> {
        let entries = self.buckets.get_mut(&hash)?;
        entries.retain(|entry| entry.strong_count() > 0);
        entries
            .iter()
            .filter_map(Weak::upgrade)
            .find(|existing| existing.matches_canonical_json(canonical))
    }

    fn insert(&mut self, hash: u64, packed: &Arc<MetadataBacking>) {
        let has_bucket = self.buckets.contains_key(&hash);
        if !has_bucket && self.buckets.len() >= MAX_METADATA_INTERN_BUCKETS {
            self.skipped_new_keys += 1;
            if self.skipped_new_keys >= METADATA_PRUNE_INTERVAL {
                self.prune_dead();
            }
            if self.buckets.len() >= MAX_METADATA_INTERN_BUCKETS {
                return;
            }
        }
        let entries = self.buckets.entry(hash).or_default();
        entries.retain(|entry| entry.strong_count() > 0);
        if entries.len() < MAX_METADATA_INTERN_COLLISIONS {
            entries.push(Arc::downgrade(packed));
        }
    }

    fn prune_dead(&mut self) {
        self.buckets.retain(|_, entries| {
            entries.retain(|entry| entry.strong_count() > 0);
            !entries.is_empty()
        });
        if self.buckets.capacity() >= 64
            && self.buckets.capacity() > self.buckets.len().saturating_mul(4)
        {
            let target = self.buckets.len().saturating_mul(2);
            self.buckets.shrink_to(target);
        }
        self.skipped_new_keys = 0;
    }

    #[cfg(test)]
    fn intern(
        &mut self,
        hash: u64,
        canonical: &[u8],
        packed: PackedProperties,
    ) -> Arc<MetadataBacking> {
        if let Some(existing) = self.find(hash, canonical) {
            return existing;
        }
        let result = Arc::new(MetadataBacking::Packed(packed));
        self.insert(hash, &result);
        result
    }
}

/// Compact metadata for ordinary replicated nodes. PackedProperties applies a
/// depth bound that is useful for mutable engine properties but did not apply
/// to the old opaque metadata map. Preserve that edge of the old snapshot API
/// by retaining only over-depth metadata maps in a shared fallback.
#[derive(Clone, Debug)]
enum MetadataBacking {
    Packed(PackedProperties),
    Deep(Map<String, Value>),
}

#[derive(Clone, Debug)]
struct PackedMetadata(Arc<MetadataBacking>);

impl PackedMetadata {
    fn empty() -> Self {
        Self(intern_empty_metadata())
    }
    fn new(map: &Map<String, Value>) -> Result<Self, String> {
        match intern_packed_metadata(map) {
            Ok(value) => Ok(Self(value)),
            Err(error) if error == "property nesting exceeds storage limit" =>
                Ok(Self(Arc::new(MetadataBacking::Deep(map.clone())))),
            Err(error) => Err(error),
        }
    }
    fn unpack(&self) -> Map<String, Value> { self.0.unpack() }
    fn get(&self, key: &str) -> Option<Value> { self.0.get(key) }
    fn get_path(&self, path: &[&str]) -> Option<Value> { self.0.get_path(path) }
    fn get_path_u64(&self, section: &str, key: &str) -> Option<u64> { self.0.get_path_u64(section, key) }
    fn stored_bytes(&self) -> usize { self.0.stored_bytes() }
    fn packed_backing(&self) -> Option<&Arc<MetadataBacking>> {
        matches!(self.0.as_ref(), MetadataBacking::Packed(_)).then_some(&self.0)
    }
}

impl MetadataBacking {
    fn matches_canonical_json(&self, canonical: &[u8]) -> bool {
        match self {
            Self::Packed(value) => value.matches_canonical_json(canonical),
            Self::Deep(value) => serde_json::to_vec(value)
                .expect("deep metadata map serializes")
                .as_slice()
                == canonical,
        }
    }

    fn unpack(&self) -> Map<String, Value> {
        match self {
            Self::Packed(value) => value.unpack(),
            Self::Deep(value) => value.clone(),
        }
    }

    fn get(&self, key: &str) -> Option<Value> {
        match self {
            Self::Packed(value) => value.get(key),
            Self::Deep(value) => value.get(key).cloned(),
        }
    }

    fn get_path(&self, path: &[&str]) -> Option<Value> {
        let (section, rest) = path.split_first()?;
        match self {
            Self::Packed(value) => value.get_path(path),
            Self::Deep(value) => {
                let mut selected = value.get(*section)?;
                for key in rest {
                    selected = selected.as_object()?.get(*key)?;
                }
                Some(selected.clone())
            }
        }
    }

    fn get_path_u64(&self, section: &str, key: &str) -> Option<u64> {
        match self {
            Self::Packed(value) => value.get_path_u64(section, key),
            Self::Deep(value) => value.get(section)?.as_object()?.get(key)?.as_u64(),
        }
    }

    fn stored_bytes(&self) -> usize {
        // Keep this as the additive per-node estimate used by the legacy
        // profile field. Arc-backed Packed metadata changes the physical enum
        // tag/reference layout; Deep payload bytes remain fully included.
        match self {
            Self::Packed(value) => value.stored_bytes(),
            Self::Deep(value) => {
                size_of::<Self>()
                    + value
                        .iter()
                        .map(|(key, value)| {
                            key.len() + size_of::<(String, Value)>() + estimate_value(value)
                        })
                        .sum::<usize>()
            }
        }
    }


}

/// The three JSON states needed by snapshot fields: omitted, explicit null,
/// and a value. In particular, absent and null engine properties stay distinct.
#[derive(Clone, Debug)]
enum Slot<T> {
    Missing,
    Null,
    Value(T),
}

/// A one-word shared class name. Class names repeat across nearly every
/// node, so the record keeps a thin pointer to an interned `Arc<str>`; that
/// inner Arc is what `name` shares when an instance keeps its default Name.
#[derive(Clone, Debug)]
struct ClassName(Arc<Arc<str>>);

impl std::ops::Deref for ClassName {
    type Target = Arc<str>;
    fn deref(&self) -> &Arc<str> {
        &self.0
    }
}

impl PartialEq for ClassName {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0) || self.0.as_ref() == other.0.as_ref()
    }
}

#[derive(Clone, Debug)]
struct NodeRecord {
    id: Arc<str>,
    class_name: ClassName,
    name: Option<Arc<str>>,
    parent: Option<Arc<str>>,
    properties: PackedProperties,
    // Encodes the received metadata object into the same compact COW backing
    // used for properties. Large per-node origin and attribute maps otherwise
    // allocate a separate JSON tree for every replicated instance.
    metadata: PackedMetadata,
    // Presence flags in the top byte; the low 56 bits are the internal created
    // sequence (provenance for runtime projection, intentionally not
    // serialized). One word keeps the record at 112 bytes, so its Arc fits
    // the allocator's 128-byte class instead of 160.
    seq_flags: u64,
}

/// Largest created sequence a record can hold beside its flags byte.
const MAX_CREATED_SEQUENCE: u64 = (1 << 56) - 1;

const NAME_PRESENT: u8 = 1;
const PARENT_PRESENT: u8 = 2;
const PROPERTIES_PRESENT: u8 = 4;
const PROPERTIES_NULL: u8 = 8;
const CREATED_SEQUENCE_PRESENT: u8 = 16;

impl<T> Slot<T> {
    fn into_value(self) -> Option<T> { if let Self::Value(value) = self { Some(value) } else { None } }
}

impl NodeRecord {
    #[inline]
    fn flags(&self) -> u8 {
        (self.seq_flags >> 56) as u8
    }
    #[inline]
    fn set_flags(&mut self, flags: u8) {
        self.seq_flags = (self.seq_flags & MAX_CREATED_SEQUENCE) | (u64::from(flags) << 56);
    }
    #[inline]
    fn created_sequence_value(&self) -> u64 {
        self.seq_flags & MAX_CREATED_SEQUENCE
    }
    fn set_created_sequence(&mut self, sequence: u64) -> Result<(), String> {
        if sequence > MAX_CREATED_SEQUENCE {
            return Err("world create sequence exceeds 2^56".into());
        }
        self.seq_flags = (self.seq_flags & !MAX_CREATED_SEQUENCE) | sequence;
        self.set_flags(self.flags() | CREATED_SEQUENCE_PRESENT);
        Ok(())
    }
    fn name_slot(&self) -> Slot<&Arc<str>> {
        match self.name.as_ref() {
            Some(value) => Slot::Value(value),
            None if self.flags() & NAME_PRESENT != 0 => Slot::Null,
            None => Slot::Missing,
        }
    }
    fn parent_slot(&self) -> Slot<&Arc<str>> {
        match self.parent.as_ref() {
            Some(value) => Slot::Value(value),
            None if self.flags() & PARENT_PRESENT != 0 => Slot::Null,
            None => Slot::Missing,
        }
    }
    fn set_name(&mut self, name: Slot<Arc<str>>) {
        if matches!(name, Slot::Missing) { self.set_flags(self.flags() & !NAME_PRESENT); }
        else { self.set_flags(self.flags() | NAME_PRESENT); }
        self.name = name.into_value();
    }

    fn parse_in_world(
        value: &Value,
        pool: &mut InternPool,
        shared: Option<&SharedPayloadResolver<'_>>,
        existing_world: Option<&WorldData>,
    ) -> Result<Self, String> {
        let object = value.as_object().ok_or("world node must be an object")?;
        let id = required_str(object.get("id"), "node id")?;
        let class_name_str = required_str(object.get("class_name"), "node class_name")?;
        let name_raw = match object.get("name") {
            None => Slot::Missing,
            Some(v) => validate_name_slot(v)?,
        };
        let parent_raw = match object.get("parent") {
            None => Slot::Missing,
            Some(v) => validate_parent_slot(v)?,
        };

        let properties_present = object.contains_key("properties");
        let properties_value = object.get("properties");
        let properties_null = matches!(properties_value, Some(Value::Null));
        let properties = match properties_value {
            Some(Value::Object(values)) if crate::lightweight::enabled() => {
                PackedProperties::new_filtered_with_shared(values, shared, |key| {
                    !crate::lightweight::omitted(key)
                })?
            }
            Some(Value::Object(values)) => PackedProperties::new_with_shared(values, shared)?,
            None | Some(Value::Null) => PackedProperties::empty(),
            Some(_) => return Err(format!("node {id:?} properties must be an object or null")),
        };

        let has_extra_metadata = object.keys().any(|key| {
            !matches!(
                key.as_str(),
                "id" | "class_name" | "name" | "parent" | "properties"
            )
        });
        let packed_metadata = if !has_extra_metadata {
            PackedMetadata::empty()
        } else {
            let mut metadata = Map::new();
            for (key, value) in object {
                if matches!(
                    key.as_str(),
                    "id" | "class_name" | "name" | "parent" | "properties"
                ) {
                    continue;
                }
                let value = if crate::lightweight::enabled()
                    && matches!(key.as_str(), "origins" | "property_revisions")
                {
                    value
                        .as_object()
                        .map(|values| Value::Object(crate::lightweight::filter_map(values)))
                        .unwrap_or_else(|| value.clone())
                } else {
                    value.clone()
                };
                metadata.insert(key.clone(), value);
            }
            PackedMetadata::new(&metadata)?
        };

        let class_name = pool.class(class_name_str);
        // ~80%+ of replicated instances keep their default Name == ClassName;
        // clone the just-interned Arc<str> without a second hash or pool lock.
        let name = match name_raw {
            Slot::Missing => Slot::Missing,
            Slot::Null => Slot::Null,
            Slot::Value(s) if s == class_name.as_ref() => Slot::Value(Arc::clone(&class_name)),
            Slot::Value(s) => Slot::Value(pool.get(s)),
        };
        let parent = match parent_raw {
            Slot::Missing => Slot::Missing,
            Slot::Null => Slot::Null,
            Slot::Value(s) => {
                if let Some(parent_node) = existing_world.and_then(|world| world.get(s)) {
                    Slot::Value(Arc::clone(&parent_node.id))
                } else {
                    Slot::Value(pool.get(s))
                }
            }
        };

        Ok(Self {
            // Node IDs are unique. Sharing the record/order Arc is enough;
            // a weak interner bucket per leaf costs more than it can save.
            // Parent strings reuse live parent IDs or fall back to the interner.
            id: Arc::from(id),
            class_name,
            seq_flags: u64::from(
                u8::from(!matches!(name, Slot::Missing)) * NAME_PRESENT
                    | u8::from(!matches!(parent, Slot::Missing)) * PARENT_PRESENT
                    | u8::from(properties_present) * PROPERTIES_PRESENT
                    | u8::from(properties_null) * PROPERTIES_NULL,
            ) << 56,
            name: name.into_value(),
            parent: parent.into_value(),
            properties,
            metadata: packed_metadata,
        })
    }

    fn property(&self, key: &str) -> Option<Value> {
        self.properties.get(key)
    }

    fn metadata_field(&self, section: &str, key: &str) -> Option<Value> {
        self.metadata.get_path(&[section, key])
    }

    fn parent_id(&self) -> Option<&str> {
        self.parent.as_deref()
    }

    fn set_property(&mut self, key: &str, value: Value) -> Result<(), String> {
        self.set_property_with_shared(key, value, None)
    }

    fn set_property_with_shared(
        &mut self,
        key: &str,
        value: Value,
        shared: Option<&SharedPayloadResolver<'_>>,
    ) -> Result<(), String> {
        self.properties.set_with_shared(key, value, shared)?;
        self.set_flags((self.flags() | PROPERTIES_PRESENT) & !PROPERTIES_NULL);
        Ok(())
    }

    fn set_property_ref_with_shared(
        &mut self,
        key: &str,
        value: &Value,
        shared: Option<&SharedPayloadResolver<'_>>,
    ) -> Result<(), String> {
        self.properties.set_ref_with_shared(key, value, shared)?;
        self.set_flags((self.flags() | PROPERTIES_PRESENT) & !PROPERTIES_NULL);
        Ok(())
    }

    fn set_shared_property(
        &mut self,
        key: &str,
        payload: Arc<SharedPayload>,
        force_bytes: bool,
    ) -> Result<(), String> {
        self.properties
            .set_shared_payload(key, payload, force_bytes)?;
        self.set_flags((self.flags() | PROPERTIES_PRESENT) & !PROPERTIES_NULL);
        Ok(())
    }

    fn set_shared_properties(&mut self, values: Vec<SharedPropertyValue>) -> Result<(), String> {
        if values.is_empty() {
            return Ok(());
        }
        self.properties.set_shared_payloads(values)?;
        self.set_flags((self.flags() | PROPERTIES_PRESENT) & !PROPERTIES_NULL);
        Ok(())
    }

    fn set_parent(&mut self, parent: Slot<Arc<str>>) {
        if matches!(parent, Slot::Missing) { self.set_flags(self.flags() & !PARENT_PRESENT); }
        else { self.set_flags(self.flags() | PARENT_PRESENT); }
        self.parent = parent.into_value();
    }

    fn to_json(&self) -> Value {
        let mut object = Map::new();
        object.insert("id".into(), Value::String(self.id.to_string()));
        object.insert(
            "class_name".into(),
            Value::String(self.class_name.to_string()),
        );
        match self.name_slot() {
            Slot::Missing => {}
            Slot::Null => {
                object.insert("name".into(), Value::Null);
            }
            Slot::Value(name) => {
                object.insert("name".into(), Value::String(name.to_string()));
            }
        }
        match self.parent_slot() {
            Slot::Missing => {}
            Slot::Null => {
                object.insert("parent".into(), Value::Null);
            }
            Slot::Value(parent) => {
                object.insert("parent".into(), Value::String(parent.to_string()));
            }
        }
        if self.flags() & PROPERTIES_PRESENT != 0 {
            if self.flags() & PROPERTIES_NULL != 0 {
                object.insert("properties".into(), Value::Null);
            } else {
                let values = self.properties.unpack();
                object.insert("properties".into(), Value::Object(values));
            }
        }
        for (key, value) in self.metadata.unpack() {
            object.insert(key, value);
        }
        Value::Object(object)
    }

    fn estimated_bytes(&self, seen_strings: &mut HashSet<*const ()>) -> usize {
        // `size_of::<Self>()` already counts the inline `PackedProperties` and
        // `PackedMetadata` fields; add only out-of-line property buffers and
        // count each shared `Arc<MetadataBacking>` allocation once.
        let properties_heap = self
            .properties
            .stored_bytes()
            .saturating_sub(size_of::<PackedProperties>());
        let metadata_heap = if seen_strings.insert(Arc::as_ptr(&self.metadata.0) as *const ()) {
            self.metadata.stored_bytes() + 2 * size_of::<usize>()
        } else {
            0
        };
        size_of::<Self>()
            + interned_string_bytes(&self.id, seen_strings)
            + interned_string_bytes(&self.class_name, seen_strings)
            + slot_string_bytes(&self.name, seen_strings)
            + slot_string_bytes(&self.parent, seen_strings)
            + properties_heap
            + metadata_heap
            + 2 * size_of::<usize>()
    }
}

fn interned_string_bytes(value: &Arc<str>, seen: &mut HashSet<*const ()>) -> usize {
    if seen.insert(Arc::as_ptr(value) as *const ()) {
        value.len()
    } else {
        0
    }
}

fn slot_string_bytes(value: &Option<Arc<str>>, seen: &mut HashSet<*const ()>) -> usize {
    match value {
        Some(value) => interned_string_bytes(value, seen),
        _ => 0,
    }
}

/// A weak interner avoids duplicate strings. Expired weak allocations are
/// reclaimed by bounded maintenance during later lookups. Hash collisions are
/// resolved by comparing live strings.
#[derive(Clone, Default)]
struct InternPool {
    // Clones share weak allocation bookkeeping only. WorldData remains a
    // separate COW value, so transactional updates cannot mutate cloned worlds.
    state: Arc<Mutex<InternPoolState>>,
}

#[derive(Default)]
struct InternPoolState {
    buckets: HashMap<u64, InternBucket>,
    // Thin class handles keyed by their interned string's address. A live
    // handle keeps that string alive, so a live entry's key cannot be reused.
    classes: HashMap<usize, std::sync::Weak<Arc<str>>>,
    class_prune_at: usize,
    // Round-robin hash queue contains each current bucket once. This avoids a
    // full HashMap sweep during ordinary lookups.
    prune_order: VecDeque<u64>,
    lookups_since_prune: usize,
    bytes_since_prune: usize,
}

struct InternedString {
    weak: Weak<str>,
    // Logical payload length lets the scheduler react to a few large transient
    // strings without dereferencing an expired weak pointer.
    payload_bytes: usize,
}

// A hash normally has one string. Keep that weak entry inline; allocate a
// collision queue only when there are actually two different strings.
#[derive(Default)]
struct InternBucket {
    first: Option<InternedString>,
    rest: Option<Box<VecDeque<InternedString>>>,
}
impl InternBucket {
    fn len(&self) -> usize { usize::from(self.first.is_some()) + self.rest.as_ref().map_or(0, |v| v.len()) }
    fn is_empty(&self) -> bool { self.first.is_none() }
    fn capacity(&self) -> usize { usize::from(self.first.is_some()) + self.rest.as_ref().map_or(0, |v| v.capacity()) }
    fn iter(&self) -> impl Iterator<Item = &InternedString> { self.first.iter().chain(self.rest.iter().flat_map(|v| v.iter())) }
    fn push_back(&mut self, entry: InternedString) {
        if self.first.is_none() { self.first = Some(entry); }
        else { self.rest.get_or_insert_with(|| Box::new(VecDeque::new())).push_back(entry); }
    }
    fn pop_front(&mut self) -> Option<InternedString> {
        let result = self.first.take();
        if let Some(rest) = self.rest.as_mut() { self.first = rest.pop_front(); }
        self.drop_empty_tail();
        result
    }
    fn retain(&mut self, mut keep: impl FnMut(&InternedString) -> bool) {
        if self.first.as_ref().is_some_and(|entry| !keep(entry)) { self.first = None; }
        if let Some(rest) = self.rest.as_mut() {
            rest.retain(&mut keep);
            if self.first.is_none() { self.first = rest.pop_front(); }
        }
        self.drop_empty_tail();
    }
    fn drop_empty_tail(&mut self) {
        if self.rest.as_ref().is_some_and(|rest| rest.is_empty()) { self.rest = None; }
    }
    fn shrink_to_fit(&mut self) {
        if let Some(rest) = self.rest.as_mut() { rest.shrink_to_fit(); }
        self.drop_empty_tail();
    }
    fn heap_bytes(&self) -> usize {
        self.rest.as_ref().map_or(0, |rest| size_of::<VecDeque<InternedString>>() + rest.capacity() * size_of::<InternedString>())
    }
}

impl InternPool {
    fn class(&mut self, value: &str) -> ClassName {
        let name = self.get(value);
        let key = Arc::as_ptr(&name) as *const u8 as usize;
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(existing) = state.classes.get(&key).and_then(std::sync::Weak::upgrade) {
            return ClassName(existing);
        }
        if state.classes.len() >= state.class_prune_at.max(64) {
            state.classes.retain(|_, handle| handle.strong_count() > 0);
            state.class_prune_at = state.classes.len() * 2;
        }
        let handle = Arc::new(name);
        state.classes.insert(key, Arc::downgrade(&handle));
        ClassName(handle)
    }

    fn get(&mut self, value: &str) -> Arc<str> {
        let mut hasher = DefaultHasher::new();
        value.hash(&mut hasher);
        self.get_hashed(value, hasher.finish())
    }

    fn get_hashed(&mut self, value: &str, hash: u64) -> Arc<str> {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let found = state.buckets.get_mut(&hash).and_then(|bucket| {
            let mut found = None;
            bucket.retain(|entry| {
                if let Some(existing) = entry.weak.upgrade() {
                    if existing.as_ref() == value {
                        found = Some(existing);
                    }
                    true
                } else {
                    false
                }
            });
            found
        });
        if let Some(found) = found {
            state.maintenance_tick(0);
            return found;
        }

        let is_new_bucket = !state.buckets.contains_key(&hash);
        let value: Arc<str> = Arc::from(value);
        state
            .buckets
            .entry(hash)
            .or_default()
            .push_back(InternedString {
                weak: Arc::downgrade(&value),
                payload_bytes: value.len(),
            });
        if is_new_bucket {
            state.prune_order.push_back(hash);
        }
        state.maintenance_tick(value.len());
        value
    }
}

impl InternPoolState {
    fn maintenance_tick(&mut self, inserted_bytes: usize) {
        self.lookups_since_prune += 1;
        if inserted_bytes > 0 {
            self.bytes_since_prune = self.bytes_since_prune.saturating_add(inserted_bytes);
        }
        if self.lookups_since_prune < INTERN_PRUNE_INTERVAL
            && self.bytes_since_prune < INTERN_PRUNE_BYTES_THRESHOLD
        {
            return;
        }
        self.lookups_since_prune = 0;
        self.bytes_since_prune = 0;

        self.prune_some();
    }

    fn prune_some(&mut self) {
        for _ in 0..INTERN_PRUNE_BUCKETS_PER_TICK {
            let Some(hash) = self.prune_order.pop_front() else {
                break;
            };
            let Some(bucket) = self.buckets.get_mut(&hash) else {
                continue;
            };

            // Rotate through a bounded number of entries so an adversarial or
            // accidental collision bucket cannot turn one lookup into a scan.
            for _ in 0..INTERN_PRUNE_ENTRIES_PER_BUCKET.min(bucket.len()) {
                let entry = bucket.pop_front().expect("bounded by bucket length");
                if entry.weak.strong_count() > 0 {
                    bucket.push_back(entry);
                }
            }
            if bucket.capacity() >= INTERN_SHRINK_MIN_CAPACITY
                && bucket.len() <= INTERN_SHRINK_MAX_LEN
            {
                bucket.shrink_to_fit();
            }
            let remove_bucket = bucket.is_empty();
            if remove_bucket {
                self.buckets.remove(&hash);
            } else {
                self.prune_order.push_back(hash);
            }
        }
        if self.prune_order.capacity() >= INTERN_SHRINK_MIN_CAPACITY {
            if self.prune_order.len() <= INTERN_SHRINK_MAX_LEN {
                self.prune_order.shrink_to_fit();
            } else if self.prune_order.capacity() > self.prune_order.len().saturating_mul(4) {
                let target = self.prune_order.len().saturating_mul(2);
                self.prune_order.shrink_to(target);
            }
        }
        // This runs only when the table is sparse; HashMap::shrink_to_fit may
        // still inspect old capacity, so entry-check limits are not a strict
        // worst-case bound on total maintenance time.
        if self.buckets.capacity() >= INTERN_SHRINK_MIN_CAPACITY {
            if self.buckets.len() <= INTERN_SHRINK_MAX_LEN {
                self.buckets.shrink_to_fit();
            } else if self.buckets.capacity() > self.buckets.len().saturating_mul(4) {
                let target = self.buckets.len().saturating_mul(2);
                self.buckets.shrink_to(target);
            }
        }
        if self.classes.capacity() >= INTERN_SHRINK_MIN_CAPACITY
            && self.buckets.len() <= INTERN_SHRINK_MAX_LEN
        {
            self.classes.retain(|_, handle| handle.strong_count() > 0);
            if self.classes.len() <= INTERN_SHRINK_MAX_LEN {
                self.classes.shrink_to_fit();
            } else if self.classes.capacity() > self.classes.len().saturating_mul(4) {
                let target = self.classes.len().saturating_mul(2);
                self.classes.shrink_to(target);
            }
            self.class_prune_at = self.classes.len() * 2;
        }
    }

    #[cfg(test)]
    fn weak_stats(&self) -> (usize, usize, usize, usize) {
        let total = self.buckets.values().map(InternBucket::len).sum();
        let expired_entries = self
            .buckets
            .values()
            .flat_map(|bucket| bucket.iter())
            .filter(|entry| entry.weak.strong_count() == 0);
        let mut expired = 0;
        let mut expired_bytes = 0usize;
        for entry in expired_entries {
            expired += 1;
            expired_bytes = expired_bytes.saturating_add(entry.payload_bytes);
        }
        (self.buckets.len(), total, expired, expired_bytes)
    }
}

// Copy-on-write in small chunks: receipt of one node must not copy a full
// world's ordering vector while VM/Actor views retain an earlier revision.
#[derive(Clone, Default)]
struct ReceiptOrder {
    chunks: Vec<Arc<Vec<Option<Arc<str>>>>>,
    len: usize,
}
impl ReceiptOrder {
    const CHUNK: usize = 256;
    fn len(&self) -> usize { self.len }
    fn iter(&self) -> impl Iterator<Item = &Option<Arc<str>>> {
        self.chunks.iter().flat_map(|chunk| chunk.iter())
    }
    fn push(&mut self, id: Option<Arc<str>>) {
        if self.len % Self::CHUNK == 0 {
            self.chunks.push(Arc::new(Vec::with_capacity(Self::CHUNK)));
        }
        let chunk = Arc::make_mut(self.chunks.last_mut().expect("receipt chunk exists"));
        // Vec::clone preserves length rather than spare capacity. Reserve once
        // so subsequent appends do not repeatedly grow a just-copied chunk.
        if chunk.capacity() < Self::CHUNK { chunk.reserve_exact(Self::CHUNK - chunk.len()); }
        chunk.push(id);
        self.len += 1;
    }
    fn get_mut(&mut self, position: usize) -> Option<&mut Option<Arc<str>>> {
        if position >= self.len { return None; }
        Arc::make_mut(&mut self.chunks[position / Self::CHUNK]).get_mut(position % Self::CHUNK)
    }
    fn trim_trailing_empty(&mut self) {
        while let Some(last) = self.chunks.last() {
            if last.iter().all(Option::is_none) {
                self.chunks.pop();
            } else {
                break;
            }
        }
        if self.chunks.is_empty() {
            self.len = 0;
            self.chunks.shrink_to_fit();
        } else {
            let full_before_last = (self.chunks.len() - 1) * Self::CHUNK;
            let last_len = self.chunks.last().unwrap().len();
            self.len = full_before_last + last_len;
            if self.chunks.capacity() >= 16
                && self.chunks.capacity() > self.chunks.len().saturating_mul(4)
            {
                let target = self.chunks.len().saturating_mul(2);
                self.chunks.shrink_to(target);
            }
        }
    }
    fn storage_bytes(&self) -> usize {
        self.chunks.capacity() * size_of::<Arc<Vec<Option<Arc<str>>>>>()
            + self.chunks.iter().map(|chunk| size_of::<Vec<Option<Arc<str>>>>() + 2 * size_of::<usize>() + chunk.capacity() * size_of::<Option<Arc<str>>>()).sum::<usize>()
    }
}

#[derive(Clone)]
struct WorldData {
    sequence: u64,
    metadata: Arc<BTreeMap<Arc<str>, Arc<Value>>>,
    shards: Vec<Arc<NodeMap>>,
    order: Arc<ReceiptOrder>,
    events: Arc<Vec<Arc<Value>>>,
    node_count: usize,
}

impl WorldData {
    fn new() -> Self {
        Self {
            sequence: 0,
            metadata: Arc::new(BTreeMap::new()),
            shards: (0..SHARD_COUNT).map(|_| Arc::new(NodeMap::default())).collect(),
            order: Arc::new(ReceiptOrder::default()),
            events: Arc::new(Vec::new()),
            node_count: 0,
        }
    }

    fn shard_index(id: &str) -> usize {
        let mut hasher = DefaultHasher::new();
        id.hash(&mut hasher);
        (hasher.finish() as usize) & (SHARD_COUNT - 1)
    }

    fn get(&self, id: &str) -> Option<&Arc<NodeRecord>> {
        self.shards[Self::shard_index(id)].get(id)
    }

    fn insert(&mut self, node: NodeRecord) {
        let index = Self::shard_index(&node.id);
        let existing = self.shards[index].position(&node.id);
        let position = if let Some(position) = existing {
            position
        } else {
            self.node_count += 1;
            let position = self.order.len();
            Arc::make_mut(&mut self.order).push(Some(node.id.clone()));
            position
        };
        Arc::make_mut(&mut self.shards[index]).insert(Arc::new(node), position);
    }

    fn replace_record(&mut self, record: NodeRecord) {
        let index = Self::shard_index(&record.id);
        let position = self.shards[index].position(&record.id).expect("replaced world record exists");
        Arc::make_mut(&mut self.shards[index]).insert(Arc::new(record), position);
    }

    fn remove(&mut self, id: &str) -> bool {
        let index = Self::shard_index(id);
        let removed = Arc::make_mut(&mut self.shards[index]).remove(id);
        let Some((record, position)) = removed else { return false };
        self.node_count = self.node_count.saturating_sub(1);
        if self.node_count == 0 {
            self.order = Arc::new(ReceiptOrder::default());
        } else if let Some(slot) = Arc::make_mut(&mut self.order).get_mut(position) {
            *slot = None;
        }
        drop(record);
        true
    }

    fn compact_if_sparse(&mut self) {
        if self.node_count == 0 {
            if self.order.len() > 0 || self.order.chunks.capacity() > 0 {
                self.order = Arc::new(ReceiptOrder::default());
            }
            return;
        }
        Arc::make_mut(&mut self.order).trim_trailing_empty();
        if self.order.len() >= 1024 && self.order.len() > self.node_count.saturating_mul(4) {
            let mut compacted = ReceiptOrder::default();
            for id in self.order.iter().flatten() {
                let new_pos = compacted.len();
                compacted.push(Some(Arc::clone(id)));
                let shard_idx = Self::shard_index(id);
                let shard = Arc::make_mut(&mut self.shards[shard_idx]);
                let hash = shard.hash(id);
                if let Some((_, pos)) = shard
                    .entries
                    .find_mut(hash, |(node, _)| node.id.as_ref() == id.as_ref())
                {
                    *pos = new_pos;
                }
            }
            compacted.chunks.shrink_to_fit();
            self.order = Arc::new(compacted);
        }
    }

    fn estimated_bytes(&self) -> usize {
        let mut seen_strings: HashSet<*const ()> = HashSet::new();
        let nodes = self
            .shards
            .iter()
            .map(|shard| {
                shard.capacity() * size_of::<(Arc<NodeRecord>, usize)>()
                    + shard
                        .values()
                        .map(|node| {
                            node.estimated_bytes(&mut seen_strings) + size_of::<Arc<NodeRecord>>()
                        })
                        .sum::<usize>()
            })
            .sum::<usize>();
        let metadata = self
            .metadata
            .iter()
            .map(|(key, value)| {
                interned_string_bytes(key, &mut seen_strings)
                    + size_of::<(Arc<str>, Arc<Value>)>()
                    + estimate_value(value)
            })
            .sum::<usize>();
        size_of::<Self>()
            + self.shards.len() * size_of::<Arc<NodeMap>>()
            + self.order.storage_bytes()
            + self.events.capacity() * size_of::<Arc<Value>>()
            + nodes
            + metadata
    }
}

/// Live, receipt-ordered world state with stable node identity.
#[derive(Clone)]
pub struct WorldStore {
    data: Arc<WorldData>,
    pool: InternPool,
    /// Sets whose instance had not been created yet (streaming order).
    pending_sets: Vec<Value>,
}

impl WorldStore {
    /// Read a normalized client-world snapshot, including all top-level metadata.
    pub fn from_snapshot(snapshot: &Value) -> Result<Self, String> {
        let object = snapshot
            .as_object()
            .ok_or("world snapshot must be an object")?;
        if object.get("version").and_then(Value::as_u64) != Some(REQUIRED_VERSION) {
            return Err("unsupported or missing world snapshot version".into());
        }
        let sequence = match object.get("sequence") {
            None => 0,
            Some(value) => value
                .as_u64()
                .ok_or("world snapshot sequence must be an unsigned integer")?,
        };
        let nodes = object
            .get("nodes")
            .and_then(Value::as_array)
            .ok_or("world snapshot nodes must be an array")?;
        if nodes.len() > MAX_NODES {
            return Err("world snapshot exceeds 400000 nodes".into());
        }

        let mut pool = InternPool::default();
        let mut data = WorldData::new();
        data.sequence = sequence;
        let mut metadata = BTreeMap::new();
        for (key, value) in object {
            if key == "nodes" || key == "sequence" {
                continue;
            }
            metadata.insert(pool.get(key), Arc::new(value.clone()));
        }
        data.metadata = Arc::new(metadata);
        for value in nodes {
            let node = NodeRecord::parse_in_world(value, &mut pool, None, Some(&data))?;
            if data.get(&node.id).is_some() {
                return Err(format!("duplicate world node id {:?}", node.id));
            }
            data.insert(node);
        }
        Ok(Self {
            data: Arc::new(data),
            pool,
            pending_sets: Vec::new(),
        })
    }

    /// Apply one normalized receipt batch atomically. Supported actions are
    /// `create`, `set`, and `remove`; unsupported newer action kinds are an
    /// explicit error instead of silently advancing the world cursor.
    pub fn apply_delta(&mut self, delta: &Value) -> Result<(), String> {
        self.apply_delta_with_shared(delta, None)
    }

    /// A session may supply immutable decoder payloads while staging this
    /// receipt. Matching properties retain only their payload Arc; the
    /// resolver itself and its decoder borrow never escape this call.
    pub(crate) fn apply_delta_with_shared(
        &mut self,
        delta: &Value,
        shared: Option<&SharedPayloadResolver<'_>>,
    ) -> Result<(), String> {
        self.apply_delta_internal(delta, shared, &[], &[])
    }

    #[cfg(test)]
    pub(crate) fn apply_compact_delta(
        &mut self,
        delta: &Value,
        shared: Option<&SharedPayloadResolver<'_>>,
        compact_properties: &[CompactSharedProperty],
    ) -> Result<(), String> {
        self.apply_delta_internal(delta, shared, compact_properties, &[])
    }

    pub(crate) fn apply_compact_delta_with_creates(
        &mut self, delta: &Value, shared: Option<&SharedPayloadResolver<'_>>,
        properties: &[CompactSharedProperty], creates: &[CompactCreatedProperties],
    ) -> Result<(), String> {
        self.apply_delta_internal(delta, shared, properties, creates)
    }

    fn apply_delta_internal(
        &mut self,
        delta: &Value,
        shared: Option<&SharedPayloadResolver<'_>>,
        compact_properties: &[CompactSharedProperty],
        created_properties: &[CompactCreatedProperties],
    ) -> Result<(), String> {
        let envelope = delta.as_object().ok_or("world delta must be an object")?;
        if envelope.get("version").and_then(Value::as_u64) != Some(REQUIRED_VERSION)
            || envelope.get("delta").and_then(Value::as_bool) != Some(true)
        {
            return Err("unsupported world delta envelope".into());
        }
        let target_sequence = envelope
            .get("sequence")
            .and_then(Value::as_u64)
            .ok_or("world delta sequence must be an unsigned integer")?;
        let actions = envelope
            .get("actions")
            .and_then(Value::as_array)
            .ok_or("world delta actions must be an array")?;
        if target_sequence < self.data.sequence {
            return Err("world delta sequence moved backwards".into());
        }

        // Stage in a shallow COW copy. No mutation reaches `self` until every
        // action validates, so malformed packets cannot leave partial state.
        let mut next = self.data.as_ref().clone();
        let mut compact_by_action = HashMap::with_capacity(compact_properties.len());
        for binding in compact_properties {
            if compact_by_action
                .insert(
                    (binding.action_index, binding.property.as_str()),
                    (Arc::clone(&binding.payload), binding.force_bytes),
                )
                .is_some()
            {
                return Err("duplicate compact shared-property binding".into());
            }
        }
        let mut creates = HashMap::with_capacity(created_properties.len());
        for binding in created_properties {
            if creates.insert(binding.action_index, binding).is_some() {
                return Err("duplicate compact create binding".into());
            }
        }
        // Replay sets whose node has since streamed in.
        if !self.pending_sets.is_empty() {
            let pending = std::mem::take(&mut self.pending_sets);
            let mut still = Vec::new();
            for action in pending {
                let Some(id) = action.get("id").and_then(Value::as_str) else { continue };
                let Some(fields) = action.get("fields").and_then(Value::as_object) else { continue };
                let Some(record) = next.get(id).cloned() else {
                    still.push(action);
                    continue;
                };
                let mut changed = (*record).clone();
                for (key, value) in fields {
                    match key.as_str() {
                        "Parent" => {
                            let next_parent = resolve_parent_slot(
                                value,
                                changed.parent.as_ref(),
                                Some(&next),
                                &mut self.pool,
                            )?;
                            changed.set_parent(next_parent);
                        }
                        "Name" => {
                            let next_name = resolve_name_slot(
                                value,
                                &changed.class_name,
                                changed.name.as_ref(),
                                &mut self.pool,
                            )?;
                            changed.set_name(next_name);
                        }
                        _ => changed.set_property_ref_with_shared(key, value, shared)?,
                    }
                }
                next.replace_record(changed);
            }
            self.pending_sets = still;
        }
        let mut last_action_sequence = self.data.sequence;
        let mut lazy_children: Option<HashMap<Arc<str>, Vec<Arc<str>>>> = None;
        let mut removed_any = false;
        for (action_index, action) in actions.iter().enumerate() {
            let object = action
                .as_object()
                .ok_or("world delta action must be an object")?;
            let sequence = object
                .get("sequence")
                .and_then(Value::as_u64)
                .ok_or("world delta action sequence must be an unsigned integer")?;
            if sequence <= self.data.sequence {
                compact_by_action.retain(|(index, _), _| *index != action_index);
                creates.remove(&action_index);
                continue;
            }
            if sequence <= last_action_sequence || sequence > target_sequence {
                return Err(
                    "world delta action sequence is unordered or beyond its envelope".into(),
                );
            }
            last_action_sequence = sequence;
            let kind = object
                .get("kind")
                .and_then(Value::as_str)
                .ok_or("world delta action kind must be a string")?;
            match kind {
                "create" => {
                    let node_value = object.get("node").ok_or("create action node is missing")?;
                    let mut node = NodeRecord::parse_in_world(
                        node_value,
                        &mut self.pool,
                        shared,
                        Some(&next),
                    )?;
                    if let Some(binding) = creates.remove(&action_index) {
                        let headers = node_value.get("properties").and_then(Value::as_object)
                            .ok_or("compact create properties header must be an object")?;
                        for (key,value) in headers {
                            if binding.properties.get(key).as_ref() != Some(value) {
                                return Err("compact create property header differs from backing".into());
                            }
                        }
                        node.properties = if crate::lightweight::enabled() {
                            binding
                                .properties
                                .filter_retained(|key| !crate::lightweight::omitted(key))?
                        } else {
                            binding.properties.as_ref().clone()
                        };
                        node.set_flags((node.flags() | PROPERTIES_PRESENT) & !PROPERTIES_NULL);
                    }
                    if let Some(properties) =
                        node_value.get("properties").and_then(Value::as_object)
                    {
                        let mut shared_values = Vec::new();
                        for property in properties.keys() {
                            if let Some((payload, force_bytes)) =
                                compact_by_action.remove(&(action_index, property.as_str()))
                            {
                                if crate::lightweight::omitted(property) { continue; }
                                shared_values.push(SharedPropertyValue {
                                    key: intern_property_key(property),
                                    payload,
                                    force_bytes,
                                });
                            }
                        }
                        node.set_shared_properties(shared_values)?;
                    }
                    node.set_created_sequence(sequence)?;
                    if let Some(value) = object.get("id") {
                        let id = required_str(Some(value), "create id")?;
                        if node.id.as_ref() != id {
                            return Err("create action id differs from node id".into());
                        }
                    }
                    let existing_present = if let Some(existing) = next.get(&node.id) {
                        if existing.class_name != node.class_name {
                            return Err(format!("replicated instance {:?} changed class", node.id));
                        }
                        true
                    } else {
                        false
                    };
                    let attributes = crate::received_attributes::creation(
                        node.property("AttributesReplicate").as_ref(),
                        !existing_present
                            && node_value.get("attributes_known").is_none()
                            && node_value["received_creation_complete"] == Value::Bool(true),
                    );
                    let tags = crate::received_tags::creation(
                        node.property("Tags").as_ref(),
                        !existing_present
                            && node_value.get("collection_tags_known").is_none()
                            && node_value.get("collection_tags").is_none()
                            && node_value["received_creation_complete"] == Value::Bool(true),
                    );
                    if !attributes.is_empty() || !tags.is_empty() {
                        let mut metadata = node.metadata.unpack();
                        metadata.extend(attributes);
                        metadata.extend(tags);
                        node.metadata = PackedMetadata::new(&metadata)?;
                    }
                    next.insert(node);
                    lazy_children = None;
                    if next.node_count > MAX_NODES {
                        return Err("world delta exceeds 400000 nodes".into());
                    }
                }
                "set" => {
                    let id = required_str(object.get("id"), "set id")?;
                    let fields = object
                        .get("fields")
                        .and_then(Value::as_object)
                        .ok_or("set action fields must be an object")?;
                    let Some(record) = next.get(id).cloned() else {
                        compact_by_action.retain(|(index, _), _| *index != action_index);
                        if self.pending_sets.len() >= 20_000 {
                            self.pending_sets.remove(0);
                        }
                        self.pending_sets.push(delta["actions"][action_index].clone());
                        continue;
                    };
                    let mut changed = record.as_ref().clone();
                    for (key, value) in fields {
                        if crate::lightweight::omitted(key) {
                            compact_by_action.remove(&(action_index,key.as_str()));
                            continue;
                        }
                        match key.as_str() {
                            "Parent" => {
                                let next_parent = resolve_parent_slot(
                                    value,
                                    changed.parent.as_ref(),
                                    Some(&next),
                                    &mut self.pool,
                                )?;
                                changed.set_parent(next_parent);
                                lazy_children = None;
                            }
                            "Name" => {
                                let next_name = resolve_name_slot(
                                    value,
                                    &changed.class_name,
                                    changed.name.as_ref(),
                                    &mut self.pool,
                                )?;
                                changed.set_name(next_name);
                            }
                            _ => {
                                if let Some((payload, force_bytes)) =
                                    compact_by_action.remove(&(action_index, key.as_str()))
                                {
                                    changed.set_shared_property(key, payload, force_bytes)?;
                                } else {
                                    changed.set_property_ref_with_shared(key, value, shared)?;
                                }
                            }
                        }
                    }
                    // Motion and mass projections need input revisions to
                    // expire old observations. Stamp only these dependencies;
                    // unrelated properties need no new per-field metadata.
                    let revision_keys: Vec<_> = fields.keys().filter(|key| matches!(key.as_str(),
                        "CFrame" | "ReplicationPV" | "Position" | "Orientation" | "Rotation"
                        | "AssemblyLinearVelocity" | "Velocity" | "AssemblyAngularVelocity" | "RotVelocity"
                        | "Mass" | "Size" | "size" | "Shape" | "Material" | "MaterialVariant"
                        | "CustomPhysicalProperties" | "CurrentPhysicalProperties"
                        | "CenterOfMass" | "AssemblyMass" | "AssemblyCenterOfMass"
                        | "Anchored" | "Massless" | "RootPriority" | "Name" | "WalkSpeed" | "Gravity"
                        | "Parent" | "NetworkOwnerV3" | "PhysicsRepRootPart" | "PhysicsRepRootRef" | "AssemblyRootPart"
                    )).collect();
                    if object.contains_key("attribute_snapshot")
                        || fields.contains_key("AttributesReplicate")
                        || fields.contains_key("Tags")
                        || object.contains_key("tag_snapshot")
                        || !revision_keys.is_empty()
                    {
                        let mut metadata = changed.metadata.unpack();
                        if fields.contains_key("AttributesReplicate") {
                            metadata.extend(crate::received_attributes::snapshot(
                                &changed.property("AttributesReplicate").unwrap_or(Value::Null)));
                        }
                        if fields.contains_key("Tags") {
                            metadata.extend(crate::received_tags::snapshot(
                                &changed.property("Tags").unwrap_or(Value::Null)));
                        }
                        if let Some(value) = object.get("attribute_snapshot") {
                            let fields = value
                                .as_object()
                                .ok_or("attribute snapshot must be an object")?;
                            for (key, value) in fields {
                                metadata.insert(key.clone(), value.clone());
                            }
                        }
                        if let Some(value) = object.get("tag_snapshot") {
                            let fields =
                                value.as_object().ok_or("tag snapshot must be an object")?;
                            for (key, value) in fields {
                                metadata.insert(key.clone(), value.clone());
                            }
                        }
                        if !revision_keys.is_empty() {
                            let revisions = metadata.entry("property_revisions")
                                .or_insert_with(|| Value::Object(Map::new()));
                            if revisions.is_null() { *revisions = Value::Object(Map::new()); }
                            let revisions = revisions.as_object_mut()
                                .ok_or("property_revisions must be an object")?;
                            for key in revision_keys {
                                revisions.insert(key.clone(), Value::from(sequence));
                            }
                        }
                        changed.metadata = PackedMetadata::new(&metadata)?;
                    }
                    next.replace_record(changed);
                }
                "remove" => {
                    let id = required_str(object.get("id"), "remove id")?;
                    if next.get(id).is_some() {
                        let children = lazy_children.get_or_insert_with(|| build_children_map(&next));
                        remove_subtree_with_children(&mut next, children, id);
                        removed_any = true;
                    }
                }
                "attribute" => {
                    let id = required_str(object.get("id"), "attribute id")?;
                    let update = object
                        .get("attribute_update")
                        .and_then(Value::as_object)
                        .ok_or("attribute update must be an object")?;
                    let name = required_string(update.get("name"), "attribute name")?;
                    let known = update
                        .get("known")
                        .and_then(Value::as_bool)
                        .ok_or("attribute known flag must be a boolean")?;
                    if let Some(record) = next.get(id).cloned() {
                        let mut changed = record.as_ref().clone();
                        let mut metadata = changed.metadata.unpack();
                        let mut attributes = metadata
                            .get("attributes")
                            .and_then(Value::as_object)
                            .cloned()
                            .unwrap_or_default();
                        let was_known = metadata
                            .get("attributes_known")
                            .and_then(|v| v.as_bool())
                            .unwrap_or(false);
                        if known {
                            let value = update.get("value").ok_or("known attribute lacks value")?;
                            if value.is_null() && was_known {
                                attributes.remove(&name);
                            } else {
                                attributes.insert(name, value.clone());
                            }
                        } else {
                            attributes.remove(&name);
                        }
                        metadata.insert("attributes".into(), Value::Object(attributes));
                        metadata.insert("attributes_known".into(), Value::Bool(was_known && known));
                        changed.metadata = PackedMetadata::new(&metadata)?;
                        next.replace_record(changed);
                    }
                }
                "event" => {
                    if next.events.len() >= MAX_PENDING_EVENTS {
                        return Err("pending world event queue is full".into());
                    }
                    Arc::make_mut(&mut next.events).push(Arc::new(action.clone()));
                }
                _ => return Err(format!("unsupported world delta action kind {kind:?}")),
            }
        }
        if !compact_by_action.is_empty() {
            return Err("compact shared-property binding did not match an action field".into());
        }
        if !creates.is_empty() {
            return Err("compact create binding did not match an action".into());
        }
        if removed_any {
            next.compact_if_sparse();
        }
        if self.pending_sets.is_empty() && self.pending_sets.capacity() > 0 {
            self.pending_sets.shrink_to_fit();
        } else if self.pending_sets.capacity() >= 64
            && self.pending_sets.capacity() > self.pending_sets.len().saturating_mul(4)
        {
            let target = self.pending_sets.len().saturating_mul(2);
            self.pending_sets.shrink_to(target);
        }
        next.sequence = target_sequence;
        self.data = Arc::new(next);
        self.prune_interns();
        Ok(())
    }

    /// Serialize a normalized snapshot. This is an allocation-heavy boundary
    /// operation; Actor simulation should use `view()` instead.
    pub fn to_snapshot(&self) -> Value {
        data_to_snapshot(&self.data)
    }

    /// Create an Actor-local view in O(1), sharing the immutable base world.
    pub fn view(&self) -> WorldView {
        WorldView {
            base: self.data.clone(),
            overlay: HashMap::new(),
            removed: HashSet::new(),
            new_order: Vec::new(),
            sequence: self.data.sequence,
        }
    }

    pub fn sequence(&self) -> u64 {
        self.data.sequence
    }
    pub fn len(&self) -> usize {
        self.data.node_count
    }
    pub fn is_empty(&self) -> bool {
        self.data.node_count == 0
    }
    pub fn contains(&self, id: &str) -> bool {
        self.data.get(id).is_some()
    }
    pub fn get_property(&self, id: &str, key: &str) -> Option<Value> {
        self.data.get(id)?.property(key)
    }
    /// Events received in this or earlier batches, in receipt order. Call
    /// `acknowledge_events` only after the engine has queued them for dispatch.
    pub fn pending_events(&self) -> &[Arc<Value>] {
        &self.data.events
    }

    pub fn acknowledge_events(&mut self, through_sequence: u64) {
        if self.data.events.iter().any(|event| {
            event
                .get("sequence")
                .and_then(Value::as_u64)
                .is_some_and(|sequence| sequence <= through_sequence)
        }) {
            let data = Arc::make_mut(&mut self.data);
            let events = Arc::make_mut(&mut data.events);
            events.retain(|event| {
                event
                    .get("sequence")
                    .and_then(Value::as_u64)
                    .is_none_or(|sequence| sequence > through_sequence)
            });
            if events.is_empty() && events.capacity() > 0 {
                *events = Vec::new();
            } else if events.capacity() >= 64 && events.capacity() > events.len().saturating_mul(4)
            {
                let target = events.len().saturating_mul(2).max(16);
                events.shrink_to(target);
            }
        }
    }

    /// Estimated bytes owned by the canonical store. This is not RSS and
    /// excludes allocator bookkeeping/capacity; see `shared_memory_usage` for
    /// accounting across Actor views.
    pub fn retained_bytes(&self) -> usize {
        self.data.estimated_bytes() + self.pool.estimated_bytes()
    }

    /// Allocation estimates for profiling; field names only, never values.
    pub fn storage_profile(&self) -> Value {
        use blake2::{Blake2b512, Digest};
        let mut digest = Blake2b512::new();
        digest.update(self.data.sequence.to_le_bytes());
        for id in self.data.order.iter().flatten() {
            if let Some(node) = self.data.get(id) {
                let bytes = serde_json::to_vec(&node.to_json()).expect("JSON node serializes");
                digest.update((bytes.len() as u64).to_le_bytes());
                digest.update(&bytes);
            }
        }
        let mut properties: BTreeMap<String, usize> = BTreeMap::new();
        let mut metadata_bytes = 0usize;
        let mut shared_property_count = 0usize;
        let mut shared_property_bytes = 0usize;
        let mut shared_property_stored_bytes = 0usize;
        let mut shared_payloads = HashSet::new();
        let mut packed_metadata_reference_count = 0usize;
        let mut metadata_backings = HashSet::new();
        let mut metadata_backing_reference_count = 0usize;
        let mut metadata_unique_backing_bytes = 0usize;
        let mut deep_metadata_node_count = 0usize;
        for shard in &self.data.shards {
            for node in shard.values() {
                for (name, value) in node.properties.unpack() {
                    *properties.entry(name).or_default() += estimate_value(&value);
                }
                node.properties.for_each_shared_payload(|payload| {
                    shared_property_count += 1;
                    if shared_payloads.insert(Arc::as_ptr(payload)) {
                        shared_property_bytes += payload.len();
                        shared_property_stored_bytes += payload.stored_bytes();
                    }
                });
                metadata_bytes += node.metadata.stored_bytes();
                if let Some(backing) = node.metadata.packed_backing() {
                    packed_metadata_reference_count += 1;
                    if Arc::strong_count(backing) > 1 {
                        metadata_backing_reference_count += 1;
                    }
                    if metadata_backings.insert(Arc::as_ptr(backing) as usize) {
                        metadata_unique_backing_bytes += backing.stored_bytes();
                    }
                } else {
                    deep_metadata_node_count += 1;
                }
            }
        }
        serde_json::json!({"estimated_world_bytes":self.retained_bytes(),
            "world_state_blake2b512":format!("{:x}",digest.finalize()),
            "estimated_property_bytes_by_name":properties,"estimated_node_metadata_bytes":metadata_bytes,
            "shared_payload_backed_property_count":shared_property_count,
            "shared_property_unique_payload_bytes":shared_property_bytes,
            "shared_property_unique_stored_bytes":shared_property_stored_bytes,
            "packed_metadata_reference_count":packed_metadata_reference_count,
            "metadata_backing_reference_count":metadata_backing_reference_count,
            "metadata_unique_backing_count":metadata_backings.len(),
            "metadata_duplicate_backing_references":packed_metadata_reference_count.saturating_sub(metadata_backings.len()),
            "metadata_unique_backing_stored_bytes":metadata_unique_backing_bytes,
            "deep_metadata_node_count":deep_metadata_node_count,
            "layout_packed_properties_bytes":size_of::<PackedProperties>(),
            "layout_packed_value_bytes":packed_value_layout_bytes(),
            "layout_packed_metadata_bytes":size_of::<PackedMetadata>(),
            "layout_node_record_bytes":size_of::<NodeRecord>(),
            "layout_metadata_backing_arc_bytes":size_of::<Arc<MetadataBacking>>(),
            "metadata_intern_max_canonical_bytes":MAX_INTERNED_METADATA_BYTES})
    }

    /// Report approximate shared-base and per-view overlay bytes. The shared
    /// immutable base is counted once for this family of views.
    pub fn shared_memory_usage(&self, views: &[WorldView]) -> MemoryUsage {
        let mut revisions = HashSet::new();
        revisions.insert(Arc::as_ptr(&self.data));
        let mut base_bytes = self.data.estimated_bytes();
        for view in views {
            if revisions.insert(Arc::as_ptr(&view.base)) {
                // Distinct versions may share individual shards/records. Count
                // each whole estimate to avoid undercounting; this is a
                // conservative upper bound across retained revisions.
                base_bytes += view.base.estimated_bytes();
            }
        }
        let intern_bytes = self.pool.estimated_bytes();
        let overlay_bytes = views.iter().map(WorldView::overlay_bytes).sum();
        MemoryUsage {
            shared_base_bytes: base_bytes + intern_bytes,
            overlay_bytes,
            view_count: views.len(),
            total_estimated_bytes: base_bytes + intern_bytes + overlay_bytes,
        }
    }

    fn prune_interns(&mut self) {
        // The successful-commit hook also advances bounded cleanup when a
        // delta did not intern any strings. This preserves progress after
        // earlier rejected staging without sweeping the whole interner.
        let mut state = self
            .pool
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        // `prune_some` owns queue/map coordination and caps weak-entry
        // checks; never mutate buckets directly here.
        state.prune_some();
    }
}

/// each actor gets its own edits on top of a shared base.
/// cloning a view just copies Arc handles; an edit copies the node it touches.
#[derive(Clone)]
pub struct WorldView {
    base: Arc<WorldData>,
    overlay: HashMap<Arc<str>, Arc<NodeRecord>>,
    removed: HashSet<Arc<str>>,
    new_order: Vec<Arc<str>>,
    sequence: u64,
}

impl WorldView {
    fn node(&self, id: &str) -> Option<&NodeRecord> {
        if self.removed.contains(id) {
            return None;
        }
        self.overlay
            .get(id)
            .map(Arc::as_ref)
            .or_else(|| self.base.get(id).map(Arc::as_ref))
    }

    pub fn contains(&self, id: &str) -> bool {
        self.node(id).is_some()
    }

    /// Return an immutable handle to one node record. The handle owns an Arc
    /// to that record only, so a consumer can keep it across a world update
    /// without pinning the complete old world revision.
    pub fn read_only_node(&self, id: &str) -> Option<ReadOnlyNode> {
        if self.removed.contains(id) {
            return None;
        }
        self.overlay
            .get(id)
            .cloned()
            .or_else(|| self.base.get(id).cloned())
            .map(ReadOnlyNode)
    }

    /// Visit nodes in canonical snapshot order without allocating an ID or
    /// JSON array. Handles pin one node record each and do not retain this view.
    pub fn for_each_node(&self, mut visit: impl FnMut(ReadOnlyNode)) {
        for id in self.base.order.iter().flatten() {
            if !self.removed.contains(id.as_ref()) {
                if let Some(node) = self
                    .overlay
                    .get(id)
                    .cloned()
                    .or_else(|| self.base.get(id).cloned())
                {
                    visit(ReadOnlyNode(node));
                }
            }
        }
        for id in &self.new_order {
            if !self.removed.contains(id.as_ref()) && self.base.get(id).is_none() {
                if let Some(node) = self.overlay.get(id).cloned() {
                    visit(ReadOnlyNode(node));
                }
            }
        }
    }
    /// Return direct children in canonical world order, including view overlays.
    pub fn children_of(&self, parent: &str) -> Vec<ReadOnlyNode> {
        let mut children = Vec::new();
        self.for_each_node(|node| {
            if self.parent(node.id()) == Some(parent) {
                children.push(node);
            }
        });
        children
    }

    /// Class name from the received node record, if the instance is present.
    pub fn class_name(&self, id: &str) -> Option<&str> {
        self.node(id).map(|node| node.class_name.as_ref())
    }
    pub fn get_property(&self, id: &str, key: &str) -> Option<Value> {
        self.node(id)?.property(key)
    }
    pub fn name(&self, id: &str) -> Option<&str> {
        self.node(id)?.name.as_deref()
    }
    pub fn parent(&self, id: &str) -> Option<&str> {
        self.node(id)?.parent_id()
    }
    pub fn node_count(&self) -> usize {
        self.base.node_count
            + self
                .new_order
                .iter()
                .filter(|id| !self.removed.contains(id.as_ref()))
                .count()
            - self
                .removed
                .iter()
                .filter(|id| self.base.get(id.as_ref()).is_some())
                .count()
    }

    pub fn set_property(&mut self, id: &str, key: &str, value: Value) -> Result<(), String> {
        if key == "Parent" {
            return self.reparent_value(id, &value);
        }
        if key == "Name" {
            let mut record = self.node(id).ok_or("view node not found")?.clone();
            let name = match validate_name_slot(&value)? {
                Slot::Missing => Slot::Missing,
                Slot::Null => Slot::Null,
                Slot::Value(s) if s == record.class_name.as_ref() => {
                    Slot::Value(Arc::clone(&record.class_name))
                }
                Slot::Value(s) if record.name.as_deref() == Some(s) => {
                    Slot::Value(Arc::clone(record.name.as_ref().unwrap()))
                }
                Slot::Value(s) => Slot::Value(Arc::from(s)),
            };
            record.set_name(name);
            self.overlay.insert(record.id.clone(), Arc::new(record));
            return Ok(());
        }
        let mut record = self.node(id).ok_or("view node not found")?.clone();
        record.set_property(key, value)?;
        self.overlay.insert(record.id.clone(), Arc::new(record));
        Ok(())
    }

    fn reparent_value(&mut self, id: &str, value: &Value) -> Result<(), String> {
        let parsed = validate_parent_slot(value)?;
        let parent = match parsed {
            Slot::Missing => Slot::Missing,
            Slot::Null => Slot::Null,
            Slot::Value(s) => {
                if let Some(existing) = self.node(s) {
                    Slot::Value(Arc::clone(&existing.id))
                } else {
                    Slot::Value(Arc::from(s))
                }
            }
        };
        let mut record = self.node(id).ok_or("view node not found")?.clone();
        record.set_parent(parent);
        self.overlay.insert(record.id.clone(), Arc::new(record));
        Ok(())
    }

    pub fn reparent(&mut self, id: &str, parent: Option<&str>) -> Result<(), String> {
        let parent = match parent {
            None => Slot::Null,
            Some(s) => {
                if let Some(existing) = self.node(s) {
                    Slot::Value(Arc::clone(&existing.id))
                } else {
                    Slot::Value(Arc::from(s))
                }
            }
        };
        let mut record = self.node(id).ok_or("view node not found")?.clone();
        record.set_parent(parent);
        self.overlay.insert(record.id.clone(), Arc::new(record));
        Ok(())
    }

    pub fn remove(&mut self, id: &str) -> Result<(), String> {
        if self.node(id).is_none() {
            return Ok(());
        }
        let mut children: HashMap<Arc<str>, Vec<Arc<str>>> = HashMap::new();
        for candidate in self.ids() {
            if let Some(parent) = self
                .node(candidate.as_ref())
                .and_then(|node| node.parent.as_ref())
            {
                children
                    .entry(Arc::clone(parent))
                    .or_default()
                    .push(candidate);
            }
        }
        let mut pending = vec![Arc::<str>::from(id)];
        let mut seen = HashSet::new();
        let mut index = 0;
        while index < pending.len() {
            let current = pending[index].clone();
            if seen.insert(current.clone()) {
                if let Some(descendants) = children.get(&current) {
                    pending.extend(descendants.iter().cloned());
                }
            }
            index += 1;
        }
        for id in seen {
            self.overlay.remove(id.as_ref());
            self.removed.insert(id);
        }
        if self.overlay.is_empty() && self.overlay.capacity() >= 16 {
            self.overlay.shrink_to_fit();
        } else if self.overlay.capacity() >= 64
            && self.overlay.capacity() > self.overlay.len().saturating_mul(4)
        {
            let target = self.overlay.len().saturating_mul(2);
            self.overlay.shrink_to(target);
        }
        Ok(())
    }

    pub fn sequence(&self) -> u64 {
        self.sequence
    }
    pub fn overlay_len(&self) -> usize {
        self.overlay.len() + self.removed.len()
    }
    pub fn overlay_bytes(&self) -> usize {
        let mut seen_strings: HashSet<*const ()> = HashSet::new();
        for shard in &self.base.shards {
            for node in shard.values() {
                collect_strings(node, &mut seen_strings);
            }
        }
        self.overlay
            .values()
            .map(|node| node.estimated_bytes(&mut seen_strings))
            .sum::<usize>()
            + self
                .removed
                .iter()
                .map(|id| id.len() + size_of::<Arc<str>>())
                .sum::<usize>()
            + self.new_order.len() * size_of::<Arc<str>>()
    }

    /// The `to_snapshot` document without its `nodes` array: top-level
    /// metadata plus this view's sequence.
    pub fn snapshot_header(&self) -> Map<String, Value> {
        let mut object = Map::new();
        for (key, value) in self.base.metadata.iter() {
            object.insert(key.to_string(), value.as_ref().clone());
        }
        object.insert("sequence".into(), Value::Number(Number::from(self.sequence)));
        object
    }

    /// Materialize `to_snapshot`'s nodes one at a time, in the same order.
    /// A caller that reduces each node (for example by dropping property
    /// sections another view already shares) never holds the whole world as
    /// JSON, which for large places is several KiB per instance.
    pub fn for_each_snapshot_node(
        &self,
        mut visit: impl FnMut(Value) -> Result<(), String>,
    ) -> Result<usize, String> {
        let mut count = 0;
        for id in self.base.order.iter().flatten() {
            if self.removed.contains(id.as_ref()) {
                continue;
            }
            let node = match self.overlay.get(id.as_ref()) {
                Some(overlay) => overlay.as_ref(),
                None => match self.base.get(id) {
                    Some(node) => node.as_ref(),
                    None => continue,
                },
            };
            visit(node.to_json())?;
            count += 1;
        }
        for id in &self.new_order {
            if !self.removed.contains(id.as_ref()) && self.base.get(id).is_none() {
                if let Some(node) = self.overlay.get(id) {
                    visit(node.to_json())?;
                    count += 1;
                }
            }
        }
        Ok(count)
    }

    pub fn to_snapshot(&self) -> Value {
        let mut result = data_to_snapshot(&self.base);
        let Some(object) = result.as_object_mut() else {
            return result;
        };
        if let Some(nodes) = object.get_mut("nodes").and_then(Value::as_array_mut) {
            nodes.retain(|node| {
                node.get("id")
                    .and_then(Value::as_str)
                    .is_some_and(|id| !self.removed.contains(id))
            });
            for node in nodes.iter_mut() {
                if let Some(id) = node.get("id").and_then(Value::as_str) {
                    if let Some(overlay) = self.overlay.get(id) {
                        *node = overlay.to_json();
                    }
                }
            }
            for id in &self.new_order {
                if !self.removed.contains(id.as_ref()) && self.base.get(id).is_none() {
                    if let Some(node) = self.overlay.get(id) {
                        nodes.push(node.to_json());
                    }
                }
            }
        }
        if let Some(sequence) = object.get_mut("sequence") {
            *sequence = Value::Number(Number::from(self.sequence));
        }
        result
    }

    fn ids(&self) -> Vec<Arc<str>> {
        let mut result = Vec::with_capacity(self.base.node_count + self.overlay.len());
        for shard in &self.base.shards {
            result.extend(shard.keys().cloned());
        }
        result.extend(self.new_order.iter().cloned());
        result
    }
}

/// Distinguishes a missing field from an explicit JSON null in a received
/// immutable node record.
#[derive(Clone, Debug, PartialEq)]
pub enum ReadOnlyField<T> {
    Missing,
    Null,
    Value(T),
}

/// a read-only handle to one packed node. cloning it keeps that record,
/// its strings and its property buffers alive, without pinning the whole world.
#[derive(Clone, Debug)]
pub struct ReadOnlyNode(Arc<NodeRecord>);

impl ReadOnlyNode {
    /// Share the immutable identity without allocating another string.
    pub fn shared_id(&self) -> Arc<str> { self.0.id.clone() }

    pub fn id(&self) -> &str {
        &self.0.id
    }

    pub fn class_name(&self) -> &str {
        &self.0.class_name
    }

    /// Receipt sequence of the create action, or None for initial snapshot nodes.
    pub fn created_sequence(&self) -> Option<u64> {
        (self.0.flags() & CREATED_SEQUENCE_PRESENT != 0).then_some(self.0.created_sequence_value())
    }

    pub fn name(&self) -> ReadOnlyField<&str> {
        match self.0.name_slot() {
            Slot::Missing => ReadOnlyField::Missing,
            Slot::Null => ReadOnlyField::Null,
            Slot::Value(value) => ReadOnlyField::Value(value),
        }
    }

    pub fn parent(&self) -> ReadOnlyField<&str> {
        match self.0.parent_slot() {
            Slot::Missing => ReadOnlyField::Missing,
            Slot::Null => ReadOnlyField::Null,
            Slot::Value(value) => ReadOnlyField::Value(value),
        }
    }

    pub fn properties(&self) -> ReadOnlyField<Map<String, Value>> {
        if self.0.flags() & PROPERTIES_PRESENT == 0 {
            ReadOnlyField::Missing
        } else if self.0.flags() & PROPERTIES_NULL != 0 {
            ReadOnlyField::Null
        } else {
            ReadOnlyField::Value(self.0.properties.unpack())
        }
    }

    pub fn properties_len(&self) -> ReadOnlyField<usize> {
        if self.0.flags() & PROPERTIES_PRESENT == 0 {
            ReadOnlyField::Missing
        } else if self.0.flags() & PROPERTIES_NULL != 0 {
            ReadOnlyField::Null
        } else {
            ReadOnlyField::Value(self.0.properties.len())
        }
    }

    /// A present property containing JSON null returns `Some(Value::Null)`;
    /// an absent property returns `None`.
    pub fn property(&self, key: &str) -> Option<Value> {
        self.0.property(key)
    }

    /// Check whether `key` is present in the node's property map (including
    /// explicit JSON null) without allocating `serde_json::Value`.
    pub fn has_property(&self, key: &str) -> bool {
        self.0.properties.contains_key(key)
    }

    /// Decode a boolean property directly from packed binary storage with zero
    /// `serde_json::Value` or `Map` allocations on packed nodes.
    pub fn property_bool(&self, key: &str) -> Option<bool> {
        self.0.properties.get_bool(key)
    }

    /// Decode a signed 64-bit integer property directly from packed binary
    /// storage with exact `serde_json::Value::as_i64` parity.
    pub fn property_i64(&self, key: &str) -> Option<i64> {
        self.0.properties.get_i64(key)
    }

    /// Decode a numeric property as `f64` directly from packed binary storage
    /// with exact `serde_json::Value::as_f64` bit-level parity.
    pub fn property_f64(&self, key: &str) -> Option<f64> {
        self.0.properties.get_f64(key)
    }

    /// Borrow a string property directly from inline/typed or uncompressed
    /// in-memory storage with zero allocations.
    pub fn property_str(&self, key: &str) -> Option<&str> {
        self.0.properties.get_str(key)
    }

    /// Read any string property (borrowing when inline/uncompressed, or
    /// decoding `rbxassetid://` / compressed strings) without `Value` allocation.
    pub fn property_cow_str(&self, key: &str) -> Option<std::borrow::Cow<'_, str>> {
        self.0.properties.get_cow_str(key)
    }

    /// Decode a `$vector2` property directly from packed binary storage.
    pub fn property_vec2(&self, key: &str) -> Option<[f64; 2]> {
        self.0.properties.get_vec2(key)
    }

    /// Decode a `$vector3` property directly from packed binary storage.
    pub fn property_vec3(&self, key: &str) -> Option<[f64; 3]> {
        self.0.properties.get_vec3(key)
    }

    /// Decode a `$color3` property directly from packed binary storage.
    pub fn property_color3(&self, key: &str) -> Option<[f64; 3]> {
        self.0.properties.get_color3(key)
    }

    /// Decode a `$cframe` (or raw `position`/`rotation_id` frame) property
    /// directly from packed binary storage into `(position, optional_3x3_matrix)`.
    pub fn property_cframe(&self, key: &str) -> Option<([f64; 3], Option<[f64; 9]>)> {
        self.0.properties.get_cframe(key)
    }

    /// Read an unsigned 64-bit integer from an object-valued metadata section
    /// (such as `property_revisions`) without allocating `serde_json::Value`.
    pub fn metadata_u64(&self, section: &str, key: &str) -> Option<u64> {
        self.0.metadata.get_path_u64(section, key)
    }

    /// Return a node metadata object such as `origins`, `attributes`, or
    /// `property_revisions`, preserving a missing field versus JSON null.
    pub fn metadata_section(&self, section: &str) -> ReadOnlyField<Value> {
        match self.0.metadata.get(section) {
            None => ReadOnlyField::Missing,
            Some(Value::Null) => ReadOnlyField::Null,
            Some(value) => ReadOnlyField::Value(value),
        }
    }

    /// Read one entry from an object-valued metadata section. Explicit null
    /// entries stay `Some(Value::Null)` while missing entries stay `None`.
    pub fn metadata_field(&self, section: &str, key: &str) -> Option<Value> {
        self.0.metadata_field(section, key)
    }

    /// Read a top-level opaque metadata value without materializing other fields.
    pub fn record_field(&self, key: &str) -> Option<Value> {
        self.0.metadata.get(key)
    }
}

/// Approximate storage accounting for a canonical store and its views.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct MemoryUsage {
    pub shared_base_bytes: usize,
    pub overlay_bytes: usize,
    pub view_count: usize,
    pub total_estimated_bytes: usize,
}

fn validate_name_slot(value: &Value) -> Result<Slot<&str>, String> {
    match value {
        Value::Null => Ok(Slot::Null),
        Value::String(name) => Ok(Slot::Value(name.as_str())),
        _ => Err("Name must be a string or null".into()),
    }
}

fn validate_parent_slot(value: &Value) -> Result<Slot<&str>, String> {
    match value {
        Value::Null => Ok(Slot::Null),
        Value::String(id) => Ok(Slot::Value(id.as_str())),
        Value::Object(object) if object.len() == 1 => object
            .get("$ref")
            .and_then(Value::as_str)
            .map(Slot::Value)
            .ok_or("Parent reference must contain a string $ref".into()),
        _ => Err("Parent must be a string, a $ref object, or null".into()),
    }
}

fn resolve_name_slot(
    value: &Value,
    class_name: &Arc<str>,
    current_name: Option<&Arc<str>>,
    pool: &mut InternPool,
) -> Result<Slot<Arc<str>>, String> {
    match validate_name_slot(value)? {
        Slot::Missing => Ok(Slot::Missing),
        Slot::Null => Ok(Slot::Null),
        Slot::Value(name) if name == class_name.as_ref() => Ok(Slot::Value(Arc::clone(class_name))),
        Slot::Value(name) if current_name.map(Arc::as_ref) == Some(name) => {
            Ok(Slot::Value(Arc::clone(current_name.unwrap())))
        }
        Slot::Value(name) => Ok(Slot::Value(pool.get(name))),
    }
}

fn resolve_parent_slot(
    value: &Value,
    current_parent: Option<&Arc<str>>,
    world: Option<&WorldData>,
    pool: &mut InternPool,
) -> Result<Slot<Arc<str>>, String> {
    match validate_parent_slot(value)? {
        Slot::Missing => Ok(Slot::Missing),
        Slot::Null => Ok(Slot::Null),
        Slot::Value(id) if current_parent.map(Arc::as_ref) == Some(id) => {
            Ok(Slot::Value(Arc::clone(current_parent.unwrap())))
        }
        Slot::Value(id) => {
            if let Some(parent_node) = world.and_then(|data| data.get(id)) {
                Ok(Slot::Value(Arc::clone(&parent_node.id)))
            } else {
                Ok(Slot::Value(pool.get(id)))
            }
        }
    }
}

fn required_str<'a>(value: Option<&'a Value>, label: &str) -> Result<&'a str, String> {
    value
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| format!("{label} must be a nonempty string"))
}

fn required_string(value: Option<&Value>, label: &str) -> Result<String, String> {
    required_str(value, label).map(ToOwned::to_owned)
}

fn build_children_map(data: &WorldData) -> HashMap<Arc<str>, Vec<Arc<str>>> {
    let mut children: HashMap<Arc<str>, Vec<Arc<str>>> = HashMap::new();
    for shard in &data.shards {
        for node in shard.values() {
            if let Some(parent) = &node.parent {
                children
                    .entry(Arc::clone(parent))
                    .or_default()
                    .push(Arc::clone(&node.id));
            }
        }
    }
    children
}

fn remove_subtree_with_children(
    data: &mut WorldData,
    children: &HashMap<Arc<str>, Vec<Arc<str>>>,
    root: &str,
) {
    let Some(root_record) = data.get(root) else {
        return;
    };
    let mut pending = vec![Arc::clone(&root_record.id)];
    let mut seen = HashSet::new();
    let mut cursor = 0;
    while cursor < pending.len() {
        let parent = Arc::clone(&pending[cursor]);
        cursor += 1;
        if !seen.insert(Arc::clone(&parent)) {
            continue;
        }
        if let Some(descendants) = children.get(parent.as_ref()) {
            pending.extend(
                descendants
                    .iter()
                    .filter(|id| !seen.contains(*id))
                    .cloned(),
            );
        }
    }
    for id in seen {
        data.remove(&id);
    }
}

fn data_to_snapshot(data: &WorldData) -> Value {
    let mut object = Map::new();
    for (key, value) in data.metadata.iter() {
        object.insert(key.to_string(), value.as_ref().clone());
    }
    let mut nodes = Vec::with_capacity(data.node_count);
    for id in data.order.iter().flatten() {
        if let Some(node) = data.get(id) {
            nodes.push(node.to_json());
        }
    }
    object.insert("nodes".into(), Value::Array(nodes));
    object.insert(
        "sequence".into(),
        Value::Number(Number::from(data.sequence)),
    );
    Value::Object(object)
}

fn estimate_value(value: &Value) -> usize {
    match value {
        Value::Null => size_of::<Value>(),
        Value::Bool(_) => size_of::<Value>(),
        Value::Number(_) => size_of::<Value>() + 8,
        Value::String(value) => size_of::<Value>() + value.len(),
        Value::Array(values) => {
            size_of::<Value>() + values.iter().map(estimate_value).sum::<usize>()
        }
        Value::Object(values) => {
            size_of::<Value>()
                + values
                    .iter()
                    .map(|(key, value)| {
                        key.len() + size_of::<(String, Value)>() + estimate_value(value)
                    })
                    .sum::<usize>()
        }
    }
}

fn collect_strings(node: &NodeRecord, seen: &mut HashSet<*const ()>) {
    seen.insert(Arc::as_ptr(&node.id) as *const ());
    seen.insert(Arc::as_ptr(&node.class_name) as *const ());
    if let Some(value) = &node.name {
        seen.insert(Arc::as_ptr(value) as *const ());
    }
    if let Some(value) = &node.parent {
        seen.insert(Arc::as_ptr(value) as *const ());
    }
    seen.insert(Arc::as_ptr(&node.metadata.0) as *const ());
}

impl InternPool {
    fn estimated_bytes(&self) -> usize {
        // Weak entries retain their Arc allocation until pruned, so include
        // expired string payload bytes. Live string bytes are counted by nodes.
        let state = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        state.buckets.values().map(|bucket| {
            bucket.heap_bytes() + bucket.iter().filter(|entry| entry.weak.strong_count() == 0)
                .map(|entry| entry.payload_bytes).sum::<usize>()
        }).sum::<usize>()
            + state.buckets.capacity() * size_of::<(u64, InternBucket)>()
            + state.prune_order.capacity() * size_of::<u64>()
    }
}

#[cfg(test)]
mod tests {
    #[test]
    #[cfg(target_pointer_width = "64")]
    fn node_record_fits_the_128_byte_allocation_class() {
        // Arc header (16) + record must stay within 128 bytes.
        assert!(size_of::<super::NodeRecord>() <= 112, "{}", size_of::<super::NodeRecord>());
        assert_eq!(size_of::<super::ClassName>(), size_of::<usize>());
    }

    #[test]
    fn packed_sequence_and_flags_are_independent_and_bounded() {
        let mut pool = super::InternPool::default();
        let mut node = super::NodeRecord::parse_in_world(
            &serde_json::json!({"id":"n","class_name":"Part","name":"Part","properties":null}),
            &mut pool, None, None).unwrap();
        let flags = node.flags();
        assert_ne!(flags & super::NAME_PRESENT, 0);
        assert_ne!(flags & super::PROPERTIES_NULL, 0);
        assert_eq!(flags & super::CREATED_SEQUENCE_PRESENT, 0);
        node.set_created_sequence(super::MAX_CREATED_SEQUENCE).unwrap();
        assert_eq!(node.created_sequence_value(), super::MAX_CREATED_SEQUENCE);
        assert_eq!(node.flags(), flags | super::CREATED_SEQUENCE_PRESENT);
        node.set_flags(node.flags() & !super::NAME_PRESENT);
        assert_eq!(node.created_sequence_value(), super::MAX_CREATED_SEQUENCE);
        assert!(node.set_created_sequence(super::MAX_CREATED_SEQUENCE + 1).is_err());
        assert_eq!(node.created_sequence_value(), super::MAX_CREATED_SEQUENCE);

        // Same class string shares one thin handle; default names share its Arc.
        let other = super::NodeRecord::parse_in_world(
            &serde_json::json!({"id":"m","class_name":"Part","name":"Part"}), &mut pool, None, None).unwrap();
        assert!(Arc::ptr_eq(&node.class_name.0, &other.class_name.0));
        assert!(Arc::ptr_eq(other.name.as_ref().unwrap(), &other.class_name));
    }
    use super::*;

    fn fixture() -> Value {
        serde_json::from_str(include_str!("../../tests/fixtures/world_snapshot.json")).unwrap()
    }

    #[test]
    fn receipt_order_keeps_old_views_stable_across_chunks_and_recreation() {
        let nodes: Vec<Value> = (0..1025).map(|i| serde_json::json!({"id":format!("item-{i}"),"class_name":"Folder","name":format!("Item {i}"),"parent":null,"properties":{}})).collect();
        let mut store = WorldStore::from_snapshot(&serde_json::json!({"version":1,"sequence":0,"nodes":nodes})).unwrap();
        let old = store.view();
        let original = old.to_snapshot();
        store.apply_delta(&serde_json::json!({"version":1,"delta":true,"sequence":4,"actions":[
            {"kind":"remove","sequence":1,"id":"item-255"},
            {"kind":"remove","sequence":2,"id":"item-256"},
            {"kind":"create","sequence":3,"node":{"id":"item-255","class_name":"Folder","name":"recreated","parent":null,"properties":{}}},
            {"kind":"set","sequence":4,"id":"item-1024","fields":{"Name":"last"}}
        ]})).unwrap();
        let current = store.to_snapshot();
        let ids: Vec<&str> = current["nodes"].as_array().unwrap().iter().map(|n|n["id"].as_str().unwrap()).collect();
        let mut expected: Vec<String> = (0..1025).filter(|i|*i!=255 && *i!=256).map(|i|format!("item-{i}")).collect();
        expected.push("item-255".into());
        assert_eq!(ids, expected.iter().map(String::as_str).collect::<Vec<_>>());
        assert_eq!(old.to_snapshot(), original);
        assert_eq!(store.view().name("item-1024"), Some("last"));
        assert_eq!(store.view().name("item-255"), Some("recreated"));
        // A staged edit followed by an invalid action must not leak into either revision.
        let before = store.to_snapshot();
        assert!(store.apply_delta(&serde_json::json!({"version":1,"delta":true,"sequence":6,"actions":[
            {"kind":"remove","sequence":5,"id":"item-512"},
            {"kind":"unsupported","sequence":6}
        ]})).is_err());
        assert_eq!(store.to_snapshot(), before);
        assert_eq!(old.to_snapshot(), original);
    }

    #[test]
    fn lightweight_mode_filters_only_received_asset_fields_in_snapshots_and_deltas() {
        use serde_json::json;
        let light = crate::lightweight::enabled();
        let asset = SharedPayload::from_raw("asset-data-".repeat(100).into_bytes());
        let mut store = WorldStore::from_snapshot(&json!({"version":1,"sequence":0,"nodes":[{
            "id":"part","class_name":"MeshPart","name":"Coin","parent":null,
            "properties":{"MeshId":"mesh-before","Anchored":true,"Source":"return 1"},
            "origins":{"MeshId":"received","Anchored":"received"},
            "property_revisions":{"MeshId":0,"Anchored":0},
            "attributes":{"MeshId":"user-attribute"}
        }]})).unwrap();
        let before = store.view();
        let part = before.read_only_node("part").unwrap();
        assert_eq!(part.property("MeshId"), (!light).then(||json!("mesh-before")));
        assert_eq!(part.property("Anchored"), Some(json!(true)));
        assert_eq!(part.metadata_field("attributes","MeshId"), Some(json!("user-attribute")));
        assert_eq!(part.metadata_field("origins","MeshId"), (!light).then(||json!("received")));
        let delta = json!({"version":1,"delta":true,"sequence":2,"actions":[
            {"kind":"create","sequence":1,"node":{"id":"sound","class_name":"Sound",
                "name":"Ambient","parent":"part","properties":{"SoundId":null,"Volume":0.5}}},
            {"kind":"set","sequence":2,"id":"part","fields":{"MeshId":null,"Anchored":false}}
        ]});
        let bindings = [
            CompactSharedProperty { action_index:0,property:"SoundId".into(),payload:asset.clone(),force_bytes:false },
            CompactSharedProperty { action_index:1,property:"MeshId".into(),payload:asset.clone(),force_bytes:false },
        ];
        store.apply_compact_delta(&delta,None,&bindings).unwrap();
        let after = store.view();
        let part = after.read_only_node("part").unwrap();
        let sound = after.read_only_node("sound").unwrap();
        let expected = (!light).then(||json!("asset-data-".repeat(100)));
        assert_eq!(part.property("MeshId"),expected);
        assert_eq!(sound.property("SoundId"),expected);
        assert_eq!(part.property("Anchored"),Some(json!(false)));
        assert_eq!(part.property("Source"),Some(json!("return 1")));
        assert_eq!(sound.property("Volume"),Some(json!(0.5)));
        assert_eq!(sound.parent(),ReadOnlyField::Value("part"));
        assert_eq!(before.read_only_node("part").unwrap().property("Anchored"),Some(json!(true)));
    }

    #[test]
    fn string_interner_periodically_reclaims_unique_transient_values() {
        let mut pool = InternPool::default();
        for index in 0..2048 {
            drop(pool.get(&format!("transient-{index}")));
        }
        let state = pool.state.lock().unwrap();
        let (buckets, entries, expired, expired_bytes) = state.weak_stats();
        assert!(
            expired <= 1,
            "periodic cleanup left {expired} expired entries"
        );
        assert!(entries <= 1, "periodic cleanup left {entries} weak entries");
        assert!(buckets <= 1, "periodic cleanup left {buckets} weak buckets");
        assert!(
            expired_bytes <= 32,
            "final transient entry retained {expired_bytes} bytes"
        );
    }

    #[test]
    fn repeated_rejected_creates_do_not_accumulate_expired_interned_strings() {
        use serde_json::json;

        let snapshot = json!({"version":1,"sequence":0,"nodes":[]});
        let mut store = WorldStore::from_snapshot(&snapshot).unwrap();
        for index in 0..256 {
            let delta = json!({"version":1,"delta":true,"sequence":2,"actions":[
                {"kind":"create","sequence":1,"node":{
                    "id":format!("rejected-id-{index}"),
                    "class_name":"TransientClass",
                    "name":format!("transient-name-{index}"),
                    "properties":{}
                }},
                {"kind":"unsupported","sequence":2}
            ]});
            assert!(store.apply_delta(&delta).is_err());
        }
        assert_eq!(store.to_snapshot(), snapshot);
        let (buckets, entries, expired, expired_bytes) =
            store.pool.state.lock().unwrap().weak_stats();
        assert!(
            expired <= 16,
            "rejected creates left {expired} expired strings"
        );
        assert!(
            entries <= 16,
            "rejected creates left {entries} weak entries"
        );
        assert!(
            buckets <= 16,
            "rejected creates left {buckets} weak buckets"
        );
        assert!(
            expired_bytes <= 16 * 32,
            "rejected creates retained {expired_bytes} logical string bytes"
        );
    }

    #[test]
    fn successful_commit_advances_cleanup_without_interning_strings() {
        use serde_json::json;

        let mut store = WorldStore::from_snapshot(&json!({
            "version": 1,
            "sequence": 0,
            "nodes": []
        }))
        .unwrap();
        let live_before = store.pool.state.lock().unwrap().weak_stats();
        drop(store.pool.get("expired-before-successful-event"));
        assert_eq!(store.pool.state.lock().unwrap().weak_stats().2, 1);

        // This event action does not call the string interner. The successful
        // commit hook must nevertheless advance a bounded cleanup pass.
        store
            .apply_delta(&json!({"version":1,"delta":true,"sequence":1,"actions":[
                {"kind":"event","sequence":1,"name":"Tick","arguments":[]}
            ]}))
            .unwrap();
        assert_eq!(store.sequence(), 1);
        assert_eq!(store.pool.state.lock().unwrap().weak_stats(), live_before);
    }

    #[test]
    fn string_interner_byte_pressure_reclaims_large_transient_backing() {
        let mut pool = InternPool::default();
        let large = "z".repeat(256 * 1024);
        drop(pool.get(&large));
        let before = pool.state.lock().unwrap().weak_stats();
        assert!(before.3 >= large.len());

        // Lookup-count maintenance continues after the bytes-triggered sweep
        // saw the newly returned Arc still alive.
        for index in 0..INTERN_PRUNE_INTERVAL {
            drop(pool.get(&format!("maintenance-{index}")));
        }
        let after = pool.state.lock().unwrap().weak_stats();
        assert!(
            after.3 < large.len(),
            "large expired string was not reclaimed"
        );
    }

    #[test]
    fn string_interner_bounds_unique_churn_while_many_live_buckets_remain() {
        let mut pool = InternPool::default();
        let live = (0..128)
            .map(|index| pool.get(&format!("persistent-live-{index}")))
            .collect::<Vec<_>>();
        for cycle in 0..12 {
            for index in 0..512 {
                drop(pool.get(&format!("cycle-{cycle}-transient-{index}")));
            }
            let (_, _, expired, _) = pool.state.lock().unwrap().weak_stats();
            assert!(
                expired <= 128,
                "live-bucket churn left {expired} expired weak entries after cycle {cycle}"
            );
        }
        for (index, original) in live.iter().enumerate() {
            assert!(Arc::ptr_eq(
                original,
                &pool.get(&format!("persistent-live-{index}"))
            ));
        }
    }

    #[test]
    fn string_interner_prunes_hot_collision_bucket_during_equality_lookup() {
        let mut pool = InternPool::default();
        let live_unrelated = (0..96)
            .map(|index| pool.get(&format!("unrelated-live-{index}")))
            .collect::<Vec<_>>();
        let hash = 0x8765_4321;
        for index in 0..1024 {
            drop(pool.get_hashed(&format!("same-hash-transient-{index}"), hash));
            let state = pool.state.lock().unwrap();
            let entries = state.buckets.get(&hash).unwrap().len();
            assert!(
                entries <= 1,
                "hot collision lookup retained {entries} entries"
            );
        }
        let survivor = pool.get_hashed("same-hash-live", hash);
        assert!(Arc::ptr_eq(
            &survivor,
            &pool.get_hashed("same-hash-live", hash)
        ));
        for (index, original) in live_unrelated.iter().enumerate() {
            assert!(Arc::ptr_eq(
                original,
                &pool.get(&format!("unrelated-live-{index}"))
            ));
        }
    }

    #[test]
    fn string_interner_keeps_live_identity_and_cleans_collision_buckets() {
        let mut pool = InternPool::default();
        let mut clone = pool.clone();
        let live = pool.get("live-content");
        let repeated = clone.get("live-content");
        assert!(Arc::ptr_eq(&live, &repeated));
        for index in 0..256 {
            drop(pool.get(&format!("transient-live-check-{index}")));
        }
        assert!(Arc::ptr_eq(&live, &clone.get("live-content")));

        let mut collision_pool = InternPool::default();
        let collision_hash = 0x1234_5678;
        let mut collision_owners = (0..128)
            .map(|index| collision_pool.get_hashed(&format!("collision-{index}"), collision_hash))
            .collect::<Vec<_>>();
        let surviving = Arc::clone(&collision_owners[0]);
        collision_owners.clear();
        {
            let state = collision_pool.state.lock().unwrap();
            assert_eq!(state.buckets.get(&collision_hash).unwrap().len(), 128);
        }

        for _ in 0..40 {
            collision_pool.state.lock().unwrap().prune_some();
        }
        {
            let state = collision_pool.state.lock().unwrap();
            let bucket = state.buckets.get(&collision_hash).unwrap();
            assert_eq!(bucket.len(), 1);
            assert!(bucket.capacity() <= INTERN_SHRINK_MAX_LEN);
        }
        assert!(Arc::ptr_eq(
            &surviving,
            &collision_pool.get_hashed("collision-0", collision_hash)
        ));
        drop(surviving);
        for _ in 0..2 {
            collision_pool.state.lock().unwrap().prune_some();
        }
        assert!(!collision_pool
            .state
            .lock()
            .unwrap()
            .buckets
            .contains_key(&collision_hash));
        assert!(
            collision_pool.state.lock().unwrap().buckets.capacity() < INTERN_SHRINK_MIN_CAPACITY
        );
    }

    #[test]
    fn fixture_roundtrips_and_preserves_top_level_metadata() {
        let source = fixture();
        let store = WorldStore::from_snapshot(&source).unwrap();
        assert_eq!(store.len(), source["nodes"].as_array().unwrap().len());
        assert_eq!(store.to_snapshot(), source);
    }

    #[test]
    fn borrowed_set_delta_shares_text_and_binary_and_keeps_old_views_atomic() {
        use serde_json::json;

        let original_blob = json!({"$bytes_hex":"00"});
        let snapshot = json!({"version":1,"sequence":0,"nodes":[{
            "id":"payload","class_name":"Folder","name":"payload",
            "properties":{"Text":"old","Blob":original_blob}
        }]});
        let mut store = WorldStore::from_snapshot(&snapshot).unwrap();
        let old_view = store.view();
        let old_node = old_view.read_only_node("payload").unwrap();

        let text = "delta text that remains borrowed ".repeat(64);
        let text_payload = crate::shared_payload::SharedPayload::from_raw(text.as_bytes().to_vec());
        let raw = (0..256).map(|i| (i ^ (i >> 3)) as u8).collect::<Vec<_>>();
        let binary_payload = crate::shared_payload::SharedPayload::from_raw(raw.clone());
        let mut hex = String::with_capacity(raw.len() * 2);
        for byte in &raw {
            hex.push_str(&format!("{byte:02x}"));
        }
        let expected_binary = json!({"$bytes_hex":hex});
        let mut delta = json!({"version":1,"delta":true,"sequence":1,"actions":[
            {"kind":"set","id":"payload","sequence":1,"fields":{
                "Text":text,"Blob":expected_binary
            }}
        ]});
        {
            let resolve = |bytes: &[u8]| {
                if text_payload.matches_exact(bytes) {
                    Some(Arc::clone(&text_payload))
                } else if binary_payload.matches_exact(bytes) {
                    Some(Arc::clone(&binary_payload))
                } else {
                    None
                }
            };
            store
                .apply_delta_with_shared(&delta, Some(&resolve))
                .unwrap();
        }
        delta["actions"][0]["fields"]["Text"] = json!("mutated after apply");
        delta["actions"][0]["fields"]["Blob"] = Value::Null;
        drop(delta);

        let new_node = store.view().read_only_node("payload").unwrap();
        assert_eq!(new_node.property("Text"), Some(json!(text)));
        assert_eq!(new_node.property("Blob"), Some(expected_binary));
        assert_eq!(old_node.property("Text"), Some(json!("old")));
        assert_eq!(old_node.property("Blob"), Some(json!({"$bytes_hex":"00"})));
        assert_eq!(
            store.storage_profile()["shared_payload_backed_property_count"],
            2
        );

        let before = store.to_snapshot();
        let rejected_payload = crate::shared_payload::SharedPayload::from_raw(vec![b'z'; 512]);
        {
            let resolve = |bytes: &[u8]| {
                rejected_payload
                    .matches_exact(bytes)
                    .then(|| Arc::clone(&rejected_payload))
            };
            let rejected = json!({"version":1,"delta":true,"sequence":3,"actions":[
                {"kind":"set","id":"payload","sequence":2,"fields":{
                    "Text":"z".repeat(512)
                }},
                {"kind":"unsupported","id":"payload","sequence":3}
            ]});
            assert!(store
                .apply_delta_with_shared(&rejected, Some(&resolve))
                .is_err());
        }
        assert_eq!(store.to_snapshot(), before);
        assert_eq!(Arc::strong_count(&rejected_payload), 1);
    }

    #[test]
    fn compact_shared_create_set_bindings_retain_arcs_and_rollback() {
        use crate::packed_properties::CompactSharedProperty;
        use crate::shared_payload::SharedPayload;
        use serde_json::json;

        let text_first = SharedPayload::from_raw("first shared text ".repeat(32).into_bytes());
        let text_final = SharedPayload::from_raw("final shared text ".repeat(32).into_bytes());
        let binary_bytes = (0..256)
            .map(|value| (value ^ 0xa5) as u8)
            .collect::<Vec<_>>();
        let binary = SharedPayload::from_raw(binary_bytes.clone());
        let mut store = WorldStore::from_snapshot(&json!({"version":1,"sequence":0,"nodes":[{
            "id":"payload","class_name":"Folder","properties":{"Text":"preexisting","Blob":{"$bytes_hex":"00"}}
        }]})).unwrap();
        let delta = json!({"version":1,"delta":true,"sequence":2,"actions":[
            {"sequence":1,"kind":"create","id":"payload","node":{
                "id":"payload","class_name":"Folder","properties":{"Text":null,"Blob":null}}},
            {"sequence":2,"kind":"set","id":"payload","fields":{"Text":null}}
        ]});
        let bindings = [
            CompactSharedProperty {
                action_index: 0,
                property: "Text".into(),
                payload: Arc::clone(&text_first),
                force_bytes: false,
            },
            CompactSharedProperty {
                action_index: 0,
                property: "Blob".into(),
                payload: Arc::clone(&binary),
                force_bytes: false,
            },
            CompactSharedProperty {
                action_index: 1,
                property: "Text".into(),
                payload: Arc::clone(&text_final),
                force_bytes: false,
            },
        ];
        let old_view = store.view();
        store.apply_compact_delta(&delta, None, &bindings).unwrap();
        let current = store.data.get("payload").unwrap();
        let mut found_text = false;
        let mut found_binary = false;
        current.properties.for_each_shared_payload(|payload| {
            found_text |= Arc::ptr_eq(payload, &text_final);
            found_binary |= Arc::ptr_eq(payload, &binary);
        });
        assert!(found_text && found_binary);
        assert_eq!(
            store
                .view()
                .read_only_node("payload")
                .unwrap()
                .property("Text"),
            Some(json!("final shared text ".repeat(32)))
        );
        assert_eq!(
            old_view.read_only_node("payload").unwrap().property("Text"),
            Some(json!("preexisting"))
        );

        let before = store.to_snapshot();
        let rejected = SharedPayload::from_raw("rejected payload ".repeat(40).into_bytes());
        let bad = json!({"version":1,"delta":true,"sequence":4,"actions":[
            {"sequence":3,"kind":"set","id":"payload","fields":{"Text":null}},
            {"sequence":4,"kind":"unsupported","id":"payload"}
        ]});
        let rejected_binding = [CompactSharedProperty {
            action_index: 0,
            property: "Text".into(),
            payload: Arc::clone(&rejected),
            force_bytes: false,
        }];
        assert!(store
            .apply_compact_delta(&bad, None, &rejected_binding)
            .is_err());
        assert_eq!(store.to_snapshot(), before);
        drop(rejected_binding);
        assert_eq!(Arc::strong_count(&rejected), 1);
    }

    #[test]
    fn shared_received_payloads_preserve_json_rollback_and_pinned_lifetimes() {
        use serde_json::json;

        let payload = crate::shared_payload::SharedPayload::from_raw(vec![0xab; 512]);
        let weak = Arc::downgrade(&payload);
        let original_value = json!({"$bytes_hex":"ab".repeat(512)});
        let create = json!({"version":1,"delta":true,"sequence":1,"actions":[
            {"kind":"create","id":"payload","sequence":1,"node":{
                "id":"payload","class_name":"Folder","name":"payload",
                "properties":{"Blob":original_value.clone()}}}
        ]});
        let empty = json!({"version":1,"nodes":[]});
        let mut shared = WorldStore::from_snapshot(&empty).unwrap();
        let mut ordinary = WorldStore::from_snapshot(&empty).unwrap();
        {
            let resolve = |bytes: &[u8]| payload.matches_exact(bytes).then(|| Arc::clone(&payload));
            shared
                .apply_delta_with_shared(&create, Some(&resolve))
                .unwrap();
        }
        ordinary.apply_delta(&create).unwrap();
        assert_eq!(shared.to_snapshot(), ordinary.to_snapshot());
        assert_eq!(
            shared.storage_profile()["shared_payload_backed_property_count"],
            1
        );
        assert_eq!(
            shared.storage_profile()["shared_property_unique_payload_bytes"],
            512
        );
        assert_eq!(
            shared.storage_profile()["shared_property_unique_stored_bytes"],
            payload.stored_bytes()
        );
        assert!(payload.stored_bytes() < payload.len());
        assert_eq!(
            shared.storage_profile()["world_state_blake2b512"],
            ordinary.storage_profile()["world_state_blake2b512"]
        );
        drop(payload);
        let pinned = shared.view().read_only_node("payload").unwrap();

        let rejected = crate::shared_payload::SharedPayload::from_raw(vec![0xcd; 512]);
        let before = shared.to_snapshot();
        {
            let resolve =
                |bytes: &[u8]| rejected.matches_exact(bytes).then(|| Arc::clone(&rejected));
            let bad = json!({"version":1,"delta":true,"sequence":3,"actions":[
                {"kind":"set","id":"payload","sequence":2,
                 "fields":{"Blob":{"$bytes_hex":"cd".repeat(512)}}},
                {"kind":"unsupported","id":"payload","sequence":3}
            ]});
            assert!(shared
                .apply_delta_with_shared(&bad, Some(&resolve))
                .is_err());
        }
        assert_eq!(shared.to_snapshot(), before);
        assert_eq!(Arc::strong_count(&rejected), 1);

        shared
            .apply_delta(&json!({"version":1,"delta":true,"sequence":2,"actions":[
                {"kind":"set","id":"payload","sequence":2,"fields":{"Blob":null}}
            ]}))
            .unwrap();
        assert_eq!(
            shared.storage_profile()["shared_payload_backed_property_count"],
            0
        );
        assert_eq!(
            shared
                .view()
                .read_only_node("payload")
                .unwrap()
                .property("Blob"),
            Some(Value::Null)
        );
        drop(shared);
        assert_eq!(pinned.property("Blob"), Some(original_value));
        assert!(weak.upgrade().is_some());
        drop(pinned);
        assert!(weak.upgrade().is_none());
    }

    #[test]
    fn snapshot_rejects_unsupported_version_and_malformed_sequence() {
        let mut source = fixture();
        source["version"] = Value::from(2);
        assert!(WorldStore::from_snapshot(&source).is_err());

        let mut source = fixture();
        source["sequence"] = Value::String("7".into());
        assert!(WorldStore::from_snapshot(&source).is_err());
    }

    #[test]
    fn views_share_the_base_and_keep_private_overlays() {
        let store = WorldStore::from_snapshot(&fixture()).unwrap();
        let first = store.view();
        let mut second = store.view();
        assert!(Arc::ptr_eq(&first.base, &second.base));
        assert_eq!(first.overlay_bytes(), 0);
        second
            .set_property("scope:workspace", "Gravity", Value::from(80))
            .unwrap();
        assert_eq!(
            first.get_property("scope:workspace", "Gravity"),
            Some(Value::from(196.2))
        );
        assert_eq!(
            second.get_property("scope:workspace", "Gravity"),
            Some(Value::from(80))
        );
        let usage = store.shared_memory_usage(&[first, second]);
        assert_eq!(usage.view_count, 2);
        assert!(usage.overlay_bytes > 0);
    }

    #[test]
    fn children_query_preserves_order_and_view_local_representation() {
        let store = WorldStore::from_snapshot(&serde_json::json!({"version":1,"nodes":[
            {"id":"root","class_name":"Folder","parent":null,"properties":{}},
            {"id":"a","class_name":"Folder","parent":"root","properties":{}},
            {"id":"b","class_name":"Folder","parent":"root","properties":{}},
            {"id":"other","class_name":"Folder","parent":null,"properties":{}}
        ]}))
        .unwrap();
        let base = store.view();
        let mut overlay = store.view();
        assert_eq!(
            base.children_of("root")
                .iter()
                .map(|node| node.id())
                .collect::<Vec<_>>(),
            ["a", "b"]
        );
        overlay
            .set_property("a", "Parent", serde_json::json!("other"))
            .unwrap();
        overlay.remove("b").unwrap();
        assert!(overlay.children_of("root").is_empty());
        assert_eq!(
            overlay
                .children_of("other")
                .iter()
                .map(|node| node.id())
                .collect::<Vec<_>>(),
            ["a"]
        );
        assert_eq!(base.children_of("root").len(), 2);
    }

    #[test]
    fn memory_report_counts_a_retained_old_revision_after_update() {
        let mut store = WorldStore::from_snapshot(&fixture()).unwrap();
        let old = store.view();
        let next_sequence = store.sequence() + 1;
        store
            .apply_delta(
                &serde_json::json!({"version":1,"delta":true,"sequence":next_sequence,"actions":[
                    {"sequence":next_sequence,"kind":"set","id":"scope:workspace","fields":{"Gravity":80}}
                ]}),
            )
            .unwrap();
        let current = store.view();
        let usage = store.shared_memory_usage(&[old, current]);
        assert_eq!(usage.view_count, 2);
        assert!(usage.shared_base_bytes >= store.data.estimated_bytes() * 2);
        assert!(usage.total_estimated_bytes >= usage.shared_base_bytes);
    }

    #[test]
    fn absent_and_null_properties_and_parent_fields_stay_distinct() {
        let snapshot = serde_json::json!({"version":1,"sequence":0,"services":{},"nodes":[
            {"id":"a","class_name":"Folder","name":"A","parent":null,"properties":{"PresentNull":null}},
            {"id":"b","class_name":"Folder","properties":{}}
        ]});
        let store = WorldStore::from_snapshot(&snapshot).unwrap();
        assert_eq!(store.to_snapshot(), snapshot);
        let view = store.view();
        assert_eq!(view.get_property("a", "PresentNull"), Some(Value::Null));
        assert_eq!(view.get_property("a", "Absent"), None);
        assert_eq!(view.name("b"), None);
    }

    #[test]
    fn metadata_field_lookup_handles_large_sections_and_deep_fallback() {
        let packed_map = Map::from_iter([(
            "origins".to_owned(),
            serde_json::json!({"Null":null,"Large":"x".repeat(512)}),
        )]);
        let packed = PackedMetadata::new(&packed_map).unwrap();
        assert!(matches!(packed.0.as_ref(), MetadataBacking::Packed(_)));
        assert_eq!(packed.get_path(&["origins", "Null"]), Some(Value::Null));
        assert_eq!(
            packed.get_path(&["origins", "Large"]),
            Some(Value::String("x".repeat(512)))
        );
        assert_eq!(packed.get_path(&["origins", "Missing"]), None);
        assert_eq!(packed.get_path(&["Large", "child"]), None);

        let mut deep_value = Value::Null;
        for _ in 0..100 {
            deep_value = Value::Array(vec![deep_value]);
        }
        let deep_map = Map::from_iter([
            ("deep".to_owned(), deep_value),
            (
                "origins".to_owned(),
                serde_json::json!({"Null":null,"Count":3}),
            ),
        ]);
        let deep = PackedMetadata::new(&deep_map).unwrap();
        assert!(matches!(deep.0.as_ref(), MetadataBacking::Deep(_)));
        assert_eq!(deep.get_path(&["origins", "Null"]), Some(Value::Null));
        assert_eq!(
            deep.get_path(&["origins", "Count"]),
            Some(serde_json::json!(3))
        );
        assert_eq!(deep.get_path(&["deep", "child"]), None);
        assert_eq!(deep.unpack(), deep_map);
    }

    #[test]
    fn compact_metadata_interning_is_exact_bounded_weak_and_cow_safe() {
        let negative_zero =
            serde_json::json!({"origins":{"Value":-0.0},"attributes":{"null":null}});
        let mut duplicate_map = negative_zero.as_object().unwrap().clone();
        let first = PackedMetadata::new(negative_zero.as_object().unwrap()).unwrap();
        let second = PackedMetadata::new(&duplicate_map).unwrap();
        let (first_backing, second_backing) = (first.packed_backing().unwrap(), second.packed_backing().unwrap());
        assert!(Arc::ptr_eq(first_backing, second_backing));
        assert_eq!(
            first.get_path(&["origins", "Value"]),
            Some(serde_json::json!(-0.0))
        );
        let negative_bytes = serde_json::to_vec(&first.unpack()).unwrap();
        duplicate_map.insert("origins".into(), serde_json::json!({"Value":"mutated"}));
        drop(negative_zero);
        drop(duplicate_map);
        assert_eq!(serde_json::to_vec(&first.unpack()).unwrap(), negative_bytes);

        let positive_zero = serde_json::json!({"origins":{"Value":0.0},"attributes":{"null":null}});
        let distinct = PackedMetadata::new(positive_zero.as_object().unwrap()).unwrap();
        let distinct_backing = distinct.packed_backing().unwrap();
        assert!(
            !Arc::ptr_eq(first_backing, distinct_backing),
            "canonical JSON interning must distinguish negative and positive zero"
        );
        assert_ne!(
            serde_json::to_vec(&first.unpack()).unwrap(),
            serde_json::to_vec(&distinct.unpack()).unwrap()
        );

        let too_large = Map::from_iter([("opaque".to_owned(), Value::String("x".repeat(600)))]);
        let large_first = PackedMetadata::new(&too_large).unwrap();
        let large_second = PackedMetadata::new(&too_large).unwrap();
        assert!(
            !Arc::ptr_eq(
                large_first.packed_backing().unwrap(),
                large_second.packed_backing().unwrap()
            ),
            "metadata above the bounded canonical serialization limit must not be interned"
        );

        let weak = Arc::downgrade(first_backing);
        drop(first);
        drop(second);
        assert!(
            weak.upgrade().is_none(),
            "the weak interner must not keep unused metadata alive"
        );
        drop(positive_zero);
    }

    #[test]
    fn metadata_interner_collision_and_capacity_limits_are_bounded() {
        let mut collisions = MetadataInterner::default();
        let make = |value: i64| {
            let map = Map::from_iter([("value".to_owned(), Value::from(value))]);
            let canonical = serde_json::to_vec(&map).unwrap();
            (map, canonical)
        };
        let (first_map, first_bytes) = make(0);
        let first = collisions.intern(17, &first_bytes, PackedProperties::new(&first_map).unwrap());
        let (other_map, other_bytes) = make(1);
        let other = collisions.intern(17, &other_bytes, PackedProperties::new(&other_map).unwrap());
        assert!(
            !Arc::ptr_eq(&first, &other),
            "hash collisions must be checked by exact content"
        );
        let (repeat_map, repeat_bytes) = make(0);
        let repeated = collisions.intern(
            17,
            &repeat_bytes,
            PackedProperties::new(&repeat_map).unwrap(),
        );
        assert!(Arc::ptr_eq(&first, &repeated));
        let mut collision_owners = vec![first, other, repeated];
        for value in 2..MAX_METADATA_INTERN_COLLISIONS as i64 {
            let (map, bytes) = make(value);
            collision_owners.push(collisions.intern(
                17,
                &bytes,
                PackedProperties::new(&map).unwrap(),
            ));
        }
        let (overflow_map, overflow_bytes) = make(99);
        let overflow_a = collisions.intern(
            17,
            &overflow_bytes,
            PackedProperties::new(&overflow_map).unwrap(),
        );
        let overflow_b = collisions.intern(
            17,
            &overflow_bytes,
            PackedProperties::new(&overflow_map).unwrap(),
        );
        assert!(
            !Arc::ptr_eq(&overflow_a, &overflow_b),
            "collision chains must stop at their cap"
        );
        assert_eq!(
            collisions.buckets.get(&17).unwrap().len(),
            MAX_METADATA_INTERN_COLLISIONS
        );

        let mut full = MetadataInterner::default();
        let mut live = Vec::with_capacity(MAX_METADATA_INTERN_BUCKETS);
        for key in 0..MAX_METADATA_INTERN_BUCKETS {
            let (map, bytes) = make(key as i64);
            live.push(full.intern(key as u64, &bytes, PackedProperties::new(&map).unwrap()));
        }
        assert_eq!(full.buckets.len(), MAX_METADATA_INTERN_BUCKETS);
        live.clear();
        for offset in 0..METADATA_PRUNE_INTERVAL {
            let (map, bytes) = make((MAX_METADATA_INTERN_BUCKETS + offset) as i64);
            drop(full.intern(
                (MAX_METADATA_INTERN_BUCKETS + offset) as u64,
                &bytes,
                PackedProperties::new(&map).unwrap(),
            ));
        }
        assert_eq!(
            full.buckets.len(),
            1,
            "capacity cleanup should reclaim expired buckets after the amortized interval"
        );
    }

    #[test]
    fn metadata_interner_keeps_missing_and_explicit_null_distinct() {
        let present_null = serde_json::json!({"origins":{"Value":null}});
        let absent = serde_json::json!({"origins":{}});
        let left = PackedMetadata::new(present_null.as_object().unwrap()).unwrap();
        let right = PackedMetadata::new(absent.as_object().unwrap()).unwrap();
        assert_eq!(left.get_path(&["origins", "Value"]), Some(Value::Null));
        assert_eq!(right.get_path(&["origins", "Value"]), None);
        assert!(!Arc::ptr_eq(
            left.packed_backing().unwrap(),
            right.packed_backing().unwrap()
        ));
    }

    #[test]
    fn pinned_world_view_keeps_old_metadata_after_update_and_store_drop() {
        let snapshot = serde_json::json!({"version":1,"sequence":0,"services":{},"nodes":[
            {"id":"n","class_name":"Folder","properties":{},
             "origins":{"Name":"received"},"attributes":{"phase":1},"attributes_known":true}
        ]});
        let mut store = WorldStore::from_snapshot(&snapshot).unwrap();
        let pinned = store.view();
        let pinned_node = pinned.read_only_node("n").unwrap();
        store.apply_delta(&serde_json::json!({"version":1,"delta":true,"sequence":1,"actions":[
            {"sequence":1,"kind":"attribute","id":"n","attribute_update":{"name":"phase","known":true,"value":2}}
        ]})).unwrap();
        assert_eq!(
            store
                .view()
                .read_only_node("n")
                .unwrap()
                .metadata_field("attributes", "phase"),
            Some(Value::from(2))
        );
        drop(store);
        assert_eq!(
            pinned_node.metadata_field("attributes", "phase"),
            Some(Value::from(1))
        );
        assert_eq!(
            pinned_node.metadata_field("origins", "Name"),
            Some(Value::from("received"))
        );
        assert_eq!(pinned.to_snapshot(), snapshot);
    }

    #[test]
    fn metadata_profile_reports_shared_backings_and_authoritative_layouts() {
        let repeated = serde_json::json!({"version":1,"sequence":0,"services":{},"nodes":[
            {"id":"a","class_name":"Folder","properties":{},"origins":{"Name":"received"}},
            {"id":"b","class_name":"Folder","properties":{},"origins":{"Name":"received"}},
            {"id":"c","class_name":"Folder","properties":{},"origins":{"Name":"local"}}
        ]});
        let store = WorldStore::from_snapshot(&repeated).unwrap();
        let profile = store.storage_profile();
        assert_eq!(profile["packed_metadata_reference_count"], 3);
        assert_eq!(profile["metadata_unique_backing_count"], 2);
        assert_eq!(profile["metadata_backing_reference_count"], 2);
        assert_eq!(
            profile["layout_packed_properties_bytes"],
            size_of::<PackedProperties>()
        );
        assert_eq!(
            profile["layout_packed_value_bytes"],
            packed_value_layout_bytes()
        );
        assert_eq!(
            profile["layout_packed_metadata_bytes"],
            size_of::<PackedMetadata>()
        );
        assert_eq!(profile["layout_node_record_bytes"], size_of::<NodeRecord>());
        assert_eq!(
            profile["layout_metadata_backing_arc_bytes"],
            size_of::<Arc<MetadataBacking>>()
        );
        assert_eq!(profile["metadata_duplicate_backing_references"], 1);
        assert!(profile["metadata_unique_backing_stored_bytes"]
            .as_u64()
            .is_some());
        assert_eq!(
            profile["estimated_node_metadata_bytes"].as_u64().is_some(),
            true,
            "legacy metadata estimate remains available"
        );
    }

    #[test]
    fn read_only_node_handles_pin_only_the_record_and_preserve_field_states() {
        let snapshot = serde_json::json!({"version":1,"sequence":0,"services":{},"nodes":[
            {"id":"a","class_name":"Part","name":null,"parent":null,
             "properties":{"PresentNull":null,"Count":1},
             "origins":{"PresentNull":null,"Count":"received"},
             "attributes":{"phase":2},"attributes_known":true,
             "property_revisions":{"Count":7}},
            {"id":"b","class_name":"Folder","properties":{}}
        ]});
        let mut store = WorldStore::from_snapshot(&snapshot).unwrap();
        let old_view = store.view();
        let old_node = old_view.read_only_node("a").unwrap();
        assert_eq!(old_node.id(), "a");
        assert_eq!(old_node.class_name(), "Part");
        assert_eq!(old_node.name(), ReadOnlyField::Null);
        assert_eq!(old_node.parent(), ReadOnlyField::Null);
        assert_eq!(old_node.property("PresentNull"), Some(Value::Null));
        assert_eq!(old_node.property("Absent"), None);
        assert_eq!(
            old_node.metadata_field("origins", "PresentNull"),
            Some(Value::Null)
        );
        assert_eq!(old_node.metadata_field("origins", "Absent"), None);
        assert_eq!(
            old_node.metadata_section("attributes"),
            ReadOnlyField::Value(serde_json::json!({"phase":2}))
        );
        assert_eq!(
            old_view.read_only_node("b").unwrap().name(),
            ReadOnlyField::Missing
        );
        assert_eq!(
            old_view.read_only_node("b").unwrap().parent(),
            ReadOnlyField::Missing
        );
        assert_eq!(
            old_view
                .read_only_node("b")
                .unwrap()
                .metadata_section("attributes"),
            ReadOnlyField::Missing
        );

        let old_record = Arc::clone(&old_node.0);
        let next_sequence = store.sequence() + 1;
        store
            .apply_delta(&serde_json::json!({"version":1,"delta":true,
            "sequence":next_sequence,"actions":[{"sequence":next_sequence,"kind":"set",
            "id":"a","fields":{"Count":3}}]}))
            .unwrap();
        let new_node = store.view().read_only_node("a").unwrap();
        assert!(!Arc::ptr_eq(&old_record, &new_node.0));
        assert_eq!(old_node.property("Count"), Some(Value::from(1)));
        assert_eq!(new_node.property("Count"), Some(Value::from(3)));

        drop(store);
        drop(old_view);
        assert_eq!(old_node.property("PresentNull"), Some(Value::Null));
        assert_eq!(
            old_node.metadata_field("property_revisions", "Count"),
            Some(Value::from(7))
        );
    }

    #[test]
    fn packed_node_metadata_preserves_absence_null_values_and_cow_updates() {
        let source = serde_json::json!({"version":1,"sequence":0,"services":{},"nodes":[
            {"id":"a","class_name":"Part","properties":{},
                "origins":{"Color":"received","Transparency":"derived_received"},
                "attributes":{"active":true},"attributes_known":true,
                "property_revisions":{"Color":9},"opaque":null},
            {"id":"b","class_name":"Folder","properties":{}}
        ]});
        let original = WorldStore::from_snapshot(&source).unwrap();
        assert_eq!(original.to_snapshot(), source);
        let profile = original.storage_profile();
        let packed = profile["estimated_node_metadata_bytes"].as_u64().unwrap() as usize;
        let expanded = source["nodes"]
            .as_array()
            .unwrap()
            .iter()
            .map(|node| {
                node.as_object()
                    .unwrap()
                    .iter()
                    .filter(|(key, _)| {
                        !matches!(
                            key.as_str(),
                            "id" | "class_name" | "name" | "parent" | "properties"
                        )
                    })
                    .map(|(key, value)| {
                        key.len() + size_of::<(String, Value)>() + estimate_value(value)
                    })
                    .sum::<usize>()
            })
            .sum::<usize>();
        assert!(
            packed < expanded,
            "packed metadata {packed} bytes must beat its expanded maps {expanded}"
        );
        let old_view = original.view();
        let mut changed = original.clone();
        let sequence = changed.sequence() + 1;
        changed.apply_delta(&serde_json::json!({"version":1,"delta":true,"sequence":sequence,"actions":[
            {"sequence":sequence,"kind":"attribute","id":"a","attribute_update":{"name":"phase","known":true,"value":4}}
        ]})).unwrap();
        assert_eq!(old_view.to_snapshot(), source);
        let updated = changed.to_snapshot();
        assert_eq!(updated["nodes"][0]["attributes"]["phase"], 4);
        assert_eq!(
            updated["nodes"][0]["origins"],
            source["nodes"][0]["origins"]
        );
        assert_eq!(
            updated["nodes"][0]["property_revisions"],
            source["nodes"][0]["property_revisions"]
        );
        assert_eq!(updated["nodes"][0]["opaque"], Value::Null);
        assert!(updated["nodes"][0].get("not_present").is_none());
        assert_eq!(old_view.get_property("a", "Transparency"), None);
        assert_eq!(changed.storage_profile()["world_state_blake2b512"], {
            use blake2::{Blake2b512, Digest};
            let mut bytes = Vec::new();
            bytes.extend_from_slice(&sequence.to_le_bytes());
            for node in updated["nodes"].as_array().unwrap() {
                let bytes_node = serde_json::to_vec(node).unwrap();
                bytes.extend_from_slice(&(bytes_node.len() as u64).to_le_bytes());
                bytes.extend(bytes_node);
            }
            format!("{:x}", Blake2b512::digest(bytes))
        });
    }

    #[test]
    fn packed_metadata_snapshots_merge_existing_fields_and_reject_invalid_maps_atomically() {
        let snapshot = serde_json::json!({"version":1,"sequence":2,"nodes":[
            {"id":"p","class_name":"Part","properties":{"Anchored":false},
                "origins":{"Anchored":"received","Color":"local"},
                "property_revisions":{"Anchored":2,"Color":1},
                "attributes":{"old":true},"attributes_known":true,
                "tags":{"old_tag":true},"custom":null}
        ]});
        let mut store = WorldStore::from_snapshot(&snapshot).unwrap();
        let before = store.to_snapshot();
        let invalid = serde_json::json!({"version":1,"delta":true,"sequence":3,"actions":[
            {"sequence":3,"kind":"set","id":"p","fields":{"Anchored":true},"attribute_snapshot":null}
        ]});
        assert!(store.apply_delta(&invalid).is_err());
        assert_eq!(store.to_snapshot(), before);
        let good = serde_json::json!({"version":1,"delta":true,"sequence":4,"actions":[
            {"sequence":3,"kind":"set","id":"p","fields":{"Anchored":true},
                "attribute_snapshot":{"attributes":{"new":7},"attributes_known":false,"custom":null},
                "tag_snapshot":{"tags":{"new_tag":false}}}
        ]});
        store.apply_delta(&good).unwrap();
        let updated = store.to_snapshot();
        assert_eq!(
            updated["nodes"][0]["origins"],
            before["nodes"][0]["origins"]
        );
        let mut revisions = before["nodes"][0]["property_revisions"].clone();
        revisions["Anchored"] = serde_json::json!(3);
        assert_eq!(updated["nodes"][0]["property_revisions"], revisions);
        assert_eq!(
            updated["nodes"][0]["attributes"],
            serde_json::json!({"new":7})
        );
        assert_eq!(updated["nodes"][0]["attributes_known"], false);
        assert_eq!(
            updated["nodes"][0]["tags"],
            serde_json::json!({"new_tag":false})
        );
        assert_eq!(updated["nodes"][0]["custom"], Value::Null);
        assert!(updated["nodes"][0].get("not_present").is_none());
    }

    #[test]
    fn deep_opaque_metadata_keeps_legacy_acceptance_without_loosening_properties() {
        let mut deep = Value::Null;
        for _ in 0..100 {
            deep = Value::Array(vec![deep]);
        }
        let snapshot = serde_json::json!({"version":1,"sequence":0,"nodes":[
            {"id":"a","class_name":"Folder","properties":{},"custom":{"deep":deep}}
        ]});
        let store = WorldStore::from_snapshot(&snapshot).unwrap();
        assert_eq!(store.to_snapshot(), snapshot);
        let mut invalid = snapshot;
        invalid["nodes"][0]["properties"]["deep"] = invalid["nodes"][0]["custom"]["deep"].clone();
        assert!(WorldStore::from_snapshot(&invalid).is_err());
    }

    #[test]
    fn deltas_are_ordered_transactional_and_preserve_extra_fields() {
        let mut store = WorldStore::from_snapshot(&fixture()).unwrap();
        let original = store.to_snapshot();
        let base_sequence = store.sequence();
        let bad = serde_json::json!({"version":1,"delta":true,"sequence":base_sequence + 2,"actions":[
            {"sequence":base_sequence + 1,"kind":"set","id":"scope:workspace","fields":{"Gravity":80}},
            {"sequence":base_sequence + 2,"kind":"made_up","id":"scope:workspace"}
        ]});
        assert!(store.apply_delta(&bad).is_err());
        assert_eq!(store.to_snapshot(), original);

        let good = serde_json::json!({"version":1,"delta":true,"sequence":base_sequence + 4,"actions":[
            {"sequence":base_sequence + 3,"kind":"set","id":"scope:workspace","fields":{"Gravity":80,"ExplicitNull":null}},
            {"sequence":base_sequence + 4,"kind":"create","id":"child","node":{"id":"child","class_name":"Part","name":"Child","parent":"scope:workspace","properties":{"Anchored":false},"origins":{"Anchored":"received"},"attributes":{"tag":true},"custom":17}}
        ]});
        store.apply_delta(&good).unwrap();
        assert_eq!(store.sequence(), base_sequence + 4);
        let out = store.to_snapshot();
        assert_eq!(out["nodes"][0]["properties"]["Gravity"], 80);
        assert_eq!(out["nodes"][0]["properties"]["ExplicitNull"], Value::Null);
        assert_eq!(
            out["nodes"][out["nodes"].as_array().unwrap().len() - 1]["origins"]["Anchored"],
            "received"
        );
        assert_eq!(
            out["nodes"][out["nodes"].as_array().unwrap().len() - 1]["custom"],
            17
        );
        assert!(store
            .apply_delta(&serde_json::json!({
                "version":1,"delta":true,"sequence":base_sequence + 3,"actions":[]
            }))
            .is_err());
    }

    #[test]
    fn normalized_create_can_take_identity_from_node() {
        let mut store = WorldStore::from_snapshot(&fixture()).unwrap();
        let sequence = store.sequence() + 1;
        // Normalized replication create records carry the stable ID on the
        // node record; some producers omit the redundant action-level ID.
        let delta = serde_json::json!({"version":1,"delta":true,"sequence":sequence,"actions":[
            {"sequence":sequence,"kind":"create","node":{"id":"created:17","class_name":"Part","name":"Created","parent":"scope:workspace","properties":{"Anchored":false},"origins":{"Anchored":"received"},"attributes":{},"constructor_defaults_known":true}}
        ]});
        store.apply_delta(&delta).unwrap();
        assert!(store.contains("created:17"));

        let mismatch = serde_json::json!({"version":1,"delta":true,"sequence":sequence + 1,"actions":[
            {"sequence":sequence + 1,"kind":"create","id":"wrong:18","node":{"id":"created:18","class_name":"Part","name":"Mismatch"}}
        ]});
        assert!(store.apply_delta(&mismatch).is_err());
        assert!(!store.contains("created:18"));
    }

    #[test]
    fn cloned_store_stays_isolated_when_only_one_clone_applies_delta() {
        let mut updated = WorldStore::from_snapshot(&fixture()).unwrap();
        let untouched = updated.clone();
        let sequence = updated.sequence() + 1;
        let delta = serde_json::json!({"version":1,"delta":true,"sequence":sequence + 1,"actions":[
            {"sequence":sequence,"kind":"set","id":"scope:workspace","fields":{"Gravity":80}},
            {"sequence":sequence + 1,"kind":"create","node":{"id":"clone-only","class_name":"Folder","name":"Clone only","parent":"scope:workspace","properties":{}}}
        ]});
        updated.apply_delta(&delta).unwrap();
        assert_eq!(
            updated.view().get_property("scope:workspace", "Gravity"),
            Some(Value::from(80))
        );
        assert_eq!(
            untouched.view().get_property("scope:workspace", "Gravity"),
            Some(Value::from(196.2))
        );
        assert!(!untouched.view().contains("clone-only"));
        assert!(updated.view().contains("clone-only"));
    }

    #[test]
    fn delta_cannot_grow_world_past_snapshot_node_limit() {
        let nodes: Vec<Value> = (0..MAX_NODES)
            .map(|index| serde_json::json!({"id":format!("n{index}"),"class_name":"Folder","properties":{}}))
            .collect();
        let snapshot = serde_json::json!({"version":1,"sequence":0,"nodes":nodes});
        let mut store = WorldStore::from_snapshot(&snapshot).unwrap();
        let delta = serde_json::json!({"version":1,"delta":true,"sequence":1,"actions":[
            {"sequence":1,"kind":"create","node":{"id":"n-extra","class_name":"Folder","properties":{}}}
        ]});
        assert!(store.apply_delta(&delta).is_err());
        assert_eq!(store.len(), MAX_NODES);
        assert_eq!(store.sequence(), 0);
    }

    #[test]
    fn repeated_set_attribute_and_event_actions_keep_receipt_order() {
        let mut store = WorldStore::from_snapshot(&fixture()).unwrap();
        let base_sequence = store.sequence();
        let delta = serde_json::json!({"version":1,"delta":true,"sequence":base_sequence + 4,"actions":[
            {"sequence":base_sequence + 1,"kind":"set","id":"scope:workspace","fields":{"Gravity":90}},
            {"sequence":base_sequence + 2,"kind":"set","id":"scope:workspace","fields":{"Gravity":80}},
            {"sequence":base_sequence + 3,"kind":"attribute","id":"scope:workspace","attribute_update":{"name":"phase","known":true,"value":2}},
            {"sequence":base_sequence + 4,"kind":"event","id":"scope:workspace","name":"Ping","arguments":[1]}
        ]});
        store.apply_delta(&delta).unwrap();
        assert_eq!(
            store.get_property("scope:workspace", "Gravity"),
            Some(Value::from(80))
        );
        assert_eq!(store.to_snapshot()["nodes"][0]["attributes"]["phase"], 2);
        assert_eq!(store.pending_events().len(), 1);
        assert_eq!(store.pending_events()[0]["name"], "Ping");
        store.acknowledge_events(base_sequence + 4);
        assert!(store.pending_events().is_empty());
    }

    #[test]
    fn remove_cascades_through_children_and_view_mutation_does_not_touch_base() {
        let snapshot = serde_json::json!({"version":1,"sequence":0,"nodes":[
            {"id":"a","class_name":"Folder","parent":null,"properties":{}},
            {"id":"b","class_name":"Folder","parent":"a","properties":{}},
            {"id":"c","class_name":"Part","parent":"b","properties":{}}
        ]});
        let mut store = WorldStore::from_snapshot(&snapshot).unwrap();
        let mut view = store.view();
        view.remove("b").unwrap();
        assert!(view.contains("a"));
        assert!(!view.contains("b") && !view.contains("c"));
        assert_eq!(store.len(), 3);
        store
            .apply_delta(
                &serde_json::json!({"version":1,"delta":true,"sequence":1,"actions":[
                    {"sequence":1,"kind":"remove","id":"b"}
                ]}),
            )
            .unwrap();
        assert_eq!(store.len(), 1);
    }
    #[test]
    fn equal_walk_speed_receipts_advance_only_the_speed_revision() {
        let mut store = WorldStore::from_snapshot(&serde_json::json!({"version":1,"sequence":1,"nodes":[
            {"id":"h","class_name":"Humanoid","name":"Humanoid","properties":{"WalkSpeed":16}}
        ]})).unwrap();
        let before = store.view();
        store.apply_delta(&serde_json::json!({"version":1,"delta":true,"sequence":3,"actions":[
            {"kind":"set","id":"h","sequence":2,"fields":{"WalkSpeed":16}},
            {"kind":"set","id":"h","sequence":3,"fields":{"Health":90}}
        ]})).unwrap();
        let node = store.view().read_only_node("h").unwrap();
        assert_eq!(node.metadata_field("property_revisions","WalkSpeed"), Some(serde_json::json!(2)));
        assert!(node.metadata_field("property_revisions","Health").is_none());
        assert!(before.read_only_node("h").unwrap().metadata_field("property_revisions","WalkSpeed").is_none());
        let committed = store.to_snapshot();
        assert!(store.apply_delta(&serde_json::json!({"version":1,"delta":true,"sequence":5,"actions":[
            {"kind":"set","id":"h","sequence":4,"fields":{"WalkSpeed":30}},
            {"kind":"invalid","sequence":5}
        ]})).is_err());
        assert_eq!(store.to_snapshot(), committed);
    }

    #[test]
    fn assembly_dependency_revisions_are_sparse_ordered_and_atomic() {
        let mut store=WorldStore::from_snapshot(&serde_json::json!({"version":1,"sequence":0,"nodes":[
            {"id":"p","class_name":"Part","name":"p","properties":{}}
        ]})).unwrap();
        let before=store.view();
        store.apply_delta(&serde_json::json!({"version":1,"delta":true,"sequence":3,"actions":[
            {"kind":"set","id":"p","sequence":1,"fields":{"Size":{"$vector3":[2,2,2]},"Anchored":false,"Massless":false,"RootPriority":0,"Name":"Body","Transparency":0.5}},
            {"kind":"set","id":"p","sequence":2,"fields":{"Mass":8,"CenterOfMass":{"$vector3":[0,0,0]},"AssemblyMass":8,"AssemblyCenterOfMass":{"$vector3":[0,0,0]}}},
            {"kind":"set","id":"p","sequence":3,"fields":{"Transparency":0.75}}
        ]})).unwrap();
        let snapshot=store.to_snapshot();
        let revisions=&snapshot["nodes"][0]["property_revisions"];
        for key in ["Size","Anchored","Massless","RootPriority","Name"] {assert_eq!(revisions[key],1);}
        for key in ["Mass","CenterOfMass","AssemblyMass","AssemblyCenterOfMass"] {assert_eq!(revisions[key],2);}
        assert!(revisions.get("Transparency").is_none());
        assert!(before.read_only_node("p").unwrap().metadata_field("property_revisions","Size").is_none());
        assert!(store.apply_delta(&serde_json::json!({"version":1,"delta":true,"sequence":5,"actions":[
            {"kind":"set","id":"p","sequence":4,"fields":{"AssemblyMass":9}},
            {"kind":"invalid","sequence":5}
        ]})).is_err());
        assert_eq!(store.to_snapshot(),snapshot);
    }

    #[test]
    fn default_named_nodes_reuse_class_name_and_parent_id_arcs_without_extra_pool_entries() {
        use serde_json::json;

        let snapshot = json!({
            "version": 1,
            "sequence": 0,
            "nodes": [
                {
                    "id": "1:1",
                    "class_name": "Workspace",
                    "name": "Workspace",
                    "parent": null,
                    "properties": {}
                },
                {
                    "id": "1:2",
                    "class_name": "Part",
                    "name": "Part",
                    "parent": "1:1",
                    "properties": {
                        "Anchored": true,
                        "Size": {"$vector3": [4.0, 1.0, 2.0]},
                        "CFrame": {"$cframe": {"position": [10.0, 5.0, -3.0], "rotation_id": 2}},
                        "Color3uint8": {"$color3": [163.0 / 255.0, 162.0 / 255.0, 165.0 / 255.0]}
                    }
                },
                {
                    "id": "1:3",
                    "class_name": "Attachment",
                    "name": "Attachment",
                    "parent": "1:2",
                    "properties": {
                        "CFrame": {"position": [0.0, 0.5, 0.0], "rotation_id": 2, "packed_rotation": null}
                    }
                }
            ]
        });
        let mut store = WorldStore::from_snapshot(&snapshot).unwrap();
        assert_eq!(store.to_snapshot(), snapshot);

        let ws = Arc::clone(store.data.get("1:1").unwrap());
        let part = Arc::clone(store.data.get("1:2").unwrap());
        let attachment = Arc::clone(store.data.get("1:3").unwrap());

        // Name == ClassName shares the exact same Arc<str> without a second pool entry.
        assert!(Arc::ptr_eq(ws.name.as_ref().unwrap(), &ws.class_name));
        assert!(Arc::ptr_eq(part.name.as_ref().unwrap(), &part.class_name));
        assert!(Arc::ptr_eq(
            attachment.name.as_ref().unwrap(),
            &attachment.class_name
        ));

        // Parent references reuse the live parent node's id Arc<str> directly.
        assert!(Arc::ptr_eq(part.parent.as_ref().unwrap(), &ws.id));
        assert!(Arc::ptr_eq(attachment.parent.as_ref().unwrap(), &part.id));

        let lookups_before = store.pool.state.lock().unwrap().lookups_since_prune;
        let buckets_before = store.pool.state.lock().unwrap().buckets.len();

        // Creating more default-named Parts under an existing parent only looks up
        // `class_name` ("Part"), skipping both `name` and `parent` pool lookups.
        store
            .apply_delta(&json!({
                "version": 1,
                "delta": true,
                "sequence": 2,
                "actions": [
                    {
                        "kind": "create",
                        "sequence": 1,
                        "node": {
                            "id": "1:4",
                            "class_name": "Part",
                            "name": "Part",
                            "parent": "1:1",
                            "properties": {
                                "Anchored": false,
                                "CFrame": {"$cframe": {"position": [20.0, 5.0, 0.0], "rotation_id": 2}}
                            }
                        }
                    },
                    {
                        "kind": "set",
                        "sequence": 2,
                        "id": "1:4",
                        "fields": {
                            "Name": "Part",
                            "Parent": {"$ref": "1:2"}
                        }
                    }
                ]
            }))
            .unwrap();

        let created = store.data.get("1:4").unwrap();
        assert!(Arc::ptr_eq(created.name.as_ref().unwrap(), &part.class_name));
        assert!(Arc::ptr_eq(created.parent.as_ref().unwrap(), &part.id));
        assert_eq!(store.pool.state.lock().unwrap().buckets.len(), buckets_before);
        // Only one pool.get("Part") occurred across both the create and set actions!
        assert_eq!(
            store.pool.state.lock().unwrap().lookups_since_prune,
            (lookups_before + 1) % INTERN_PRUNE_INTERVAL
        );
    }

    #[test]
    fn thousand_part_world_retained_bytes_stays_far_below_json_snapshot_size() {
        use serde_json::json;

        let mut nodes = Vec::with_capacity(1001);
        nodes.push(json!({
            "id": "1:1",
            "class_name": "Workspace",
            "name": "Workspace",
            "parent": null,
            "properties": {"Gravity": 196.2}
        }));
        for idx in 2..=1001 {
            nodes.push(json!({
                "id": format!("1:{idx}"),
                "class_name": "Part",
                "name": "Part",
                "parent": "1:1",
                "properties": {
                    "Anchored": true,
                    "CanCollide": true,
                    "Transparency": 0.0,
                    "BrickColor": {"$brickcolor": 194},
                    "Material": {"$enum": {"type": "Material", "name": "Plastic", "value": 256}},
                    "Color3uint8": {"$color3": [163.0 / 255.0, 162.0 / 255.0, 165.0 / 255.0]},
                    "Size": {"$vector3": [4.0, 1.0, 2.0]},
                    "CFrame": {"$cframe": {"position": [(idx as f32) * 4.0, 10.0, -12.5], "rotation_id": 2}},
                    "AssemblyLinearVelocity": {"$vector3": [0.0, 0.0, 0.0]},
                    "AssemblyAngularVelocity": {"$vector3": [0.0, 0.0, 0.0]}
                },
                "origins": {"Anchored": "received", "CFrame": "received", "Size": "received"}
            }));
        }
        let snapshot = json!({"version": 1, "sequence": 2000, "nodes": nodes});
        let raw_json_len = serde_json::to_vec(&snapshot).unwrap().len();
        let expanded_value_bytes = estimate_value(&snapshot);
        let store = WorldStore::from_snapshot(&snapshot).unwrap();
        assert_eq!(store.to_snapshot(), snapshot);
        let retained = store.retained_bytes();
        assert!(
            retained * 2 < raw_json_len,
            "retained world bytes ({retained}) must stay under half of raw JSON ({raw_json_len})"
        );
        assert!(
            retained * 6 < expanded_value_bytes,
            "retained world bytes ({retained}) must stay >6x below unpacked Value tree ({expanded_value_bytes})"
        );

        // Even when every single Part carries a distinct revision sequence
        // (defeating whole-metadata interning), `TAG_FLAT_META_MAP` keeps each
        // node's metadata inline without allocating overflow JSON buffers.
        let mut unique_rev_snapshot = snapshot;
        for (idx, node) in unique_rev_snapshot["nodes"]
            .as_array_mut()
            .unwrap()
            .iter_mut()
            .enumerate()
            .skip(1)
        {
            node["property_revisions"] = json!({"CFrame": idx + 1});
        }
        let unique_raw_len = serde_json::to_vec(&unique_rev_snapshot).unwrap().len();
        let unique_expanded = estimate_value(&unique_rev_snapshot);
        let unique_store = WorldStore::from_snapshot(&unique_rev_snapshot).unwrap();
        assert_eq!(unique_store.to_snapshot(), unique_rev_snapshot);
        let unique_retained = unique_store.retained_bytes();
        assert!(
            unique_retained * 5 < unique_raw_len * 3,
            "unique-revision world bytes ({unique_retained}) must stay <60% of raw JSON ({unique_raw_len})"
        );
        assert!(
            unique_retained * 6 < unique_expanded,
            "unique-revision world bytes ({unique_retained}) must stay >6x below unpacked Value tree ({unique_expanded})"
        );
    }

    #[test]
    fn read_only_node_typed_getters_match_property_bit_for_bit_and_handle_deep_metadata() {
        use serde_json::json;

        let mut deep = Value::Null;
        for _ in 0..100 {
            deep = Value::Array(vec![deep]);
        }
        let px = -1789.1234567890123_f64;
        let py = 42.98765432109876_f64;
        let pz = -0.0_f64;
        let snapshot = json!({
            "version": 1,
            "sequence": 10,
            "nodes": [
                {
                    "id": "part-packed",
                    "class_name": "Part",
                    "name": "Part",
                    "parent": null,
                    "properties": {
                        "Anchored": true,
                        "CanCollide": false,
                        "Shape": 1,
                        "NegInt": -999_999_999_999i64,
                        "BigU64": u64::MAX,
                        "Transparency": 0.5,
                        "NegZero": -0.0,
                        "Material": "SmoothPlastic",
                        "CustomTag": "Arena_07",
                        "MeshId": "rbxassetid://9876543210",
                        "AnchorPoint": {"$vector2": [0.5, -0.0]},
                        "Size": {"$vector3": [4.0, 1.25, 2.0]},
                        "Position": {"$vector3": [px, py, pz]},
                        "Color": {"$color3": [0.6, 0.2, 1.0]},
                        "CFrame": {"$cframe": {"position": [px, py, pz], "rotation": [1, 0, 0, 0, 1, 0, 0, 0, 1]}},
                        "RawFrame": {"position": [10.0, 20.0, 30.0], "rotation_id": 2, "packed_rotation": null},
                        "MixedOverflowVec3": {"$vector3": [px, 0, 2]},
                        "ExplicitNull": null
                    },
                    "property_revisions": {"CFrame": 9u64, "Position": 10u64}
                },
                {
                    "id": "part-deep-meta",
                    "class_name": "Folder",
                    "properties": null,
                    "custom_deep": deep,
                    "property_revisions": {"Name": 77u64}
                },
                {
                    "id": "part-missing-props",
                    "class_name": "Folder"
                }
            ]
        });

        let store = WorldStore::from_snapshot(&snapshot).unwrap();
        let mut view = store.view();
        let node = view.read_only_node("part-packed").unwrap();

        assert!(node.has_property("Anchored"));
        assert!(node.has_property("ExplicitNull"));
        assert!(!node.has_property("Missing"));

        assert_eq!(node.property_bool("Anchored"), Some(true));
        assert_eq!(node.property_bool("CanCollide"), Some(false));
        assert_eq!(node.property_bool("Shape"), None);
        assert_eq!(node.property_bool("ExplicitNull"), None);
        assert_eq!(node.property_bool("Missing"), None);

        assert_eq!(node.property_i64("Shape"), Some(1));
        assert_eq!(node.property_i64("NegInt"), Some(-999_999_999_999));
        assert_eq!(node.property_i64("BigU64"), None);
        assert_eq!(node.property_i64("Transparency"), None);

        assert_eq!(node.property_f64("Transparency"), Some(0.5));
        assert_eq!(node.property_f64("Shape"), Some(1.0));
        assert_eq!(
            node.property_f64("NegZero").map(f64::to_bits),
            Some((-0.0_f64).to_bits())
        );
        assert_eq!(node.property_f64("Material"), None);

        assert_eq!(node.property_str("Material"), Some("SmoothPlastic"));
        assert_eq!(node.property_str("CustomTag"), Some("Arena_07"));
        assert_eq!(node.property_str("MeshId"), None);
        assert_eq!(
            node.property_cow_str("MeshId").as_deref(),
            Some("rbxassetid://9876543210")
        );
        assert_eq!(node.property_str("Anchored"), None);

        let ap = node.property_vec2("AnchorPoint").unwrap();
        assert_eq!(ap[0].to_bits(), 0.5_f64.to_bits());
        assert_eq!(ap[1].to_bits(), (-0.0_f64).to_bits());
        assert_eq!(node.property_vec2("Size"), None);

        assert_eq!(node.property_vec3("Size"), Some([4.0, 1.25, 2.0]));
        let pos = node.property_vec3("Position").unwrap();
        assert_eq!(
            pos.map(f64::to_bits),
            [px.to_bits(), py.to_bits(), pz.to_bits()]
        );
        assert_eq!(
            node.property_vec3("MixedOverflowVec3").unwrap().map(f64::to_bits),
            [px.to_bits(), 0.0_f64.to_bits(), 2.0_f64.to_bits()]
        );

        assert_eq!(node.property_color3("Color"), Some([0.6, 0.2, 1.0]));
        assert_eq!(node.property_color3("Size"), None);

        let (cf_pos, cf_rot) = node.property_cframe("CFrame").unwrap();
        assert_eq!(
            cf_pos.map(f64::to_bits),
            [px.to_bits(), py.to_bits(), pz.to_bits()]
        );
        assert_eq!(
            cf_rot,
            Some([1.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 1.0])
        );
        assert_eq!(
            node.property_cframe("RawFrame"),
            Some(([10.0, 20.0, 30.0], None))
        );
        assert_eq!(node.property_cframe("Position"), None);

        assert_eq!(node.metadata_u64("property_revisions", "CFrame"), Some(9));
        assert_eq!(node.metadata_u64("property_revisions", "Position"), Some(10));
        assert_eq!(node.metadata_u64("property_revisions", "Missing"), None);

        // Deep metadata fallback and null/missing property maps:
        let deep_node = view.read_only_node("part-deep-meta").unwrap();
        assert_eq!(deep_node.property_bool("Anchored"), None);
        assert_eq!(deep_node.metadata_u64("property_revisions", "Name"), Some(77));
        let missing_node = view.read_only_node("part-missing-props").unwrap();
        assert_eq!(missing_node.property_f64("Any"), None);

        // View local overlay mutation updates typed getters cleanly without touching base:
        view.set_property("part-packed", "Transparency", json!(0.25))
            .unwrap();
        assert_eq!(
            view.read_only_node("part-packed")
                .unwrap()
                .property_f64("Transparency"),
            Some(0.25)
        );
        assert_eq!(node.property_f64("Transparency"), Some(0.5));
    }

    #[test]
    fn bulk_remove_and_event_drain_shrink_shard_tables_receipt_order_and_retained_bytes() {
        use serde_json::json;

        let mut nodes = Vec::with_capacity(4001);
        nodes.push(json!({
            "id": "root",
            "class_name": "Workspace",
            "name": "Workspace",
            "parent": null,
            "properties": {}
        }));
        for folder in 0..40 {
            let folder_id = format!("folder-{folder}");
            nodes.push(json!({
                "id": folder_id,
                "class_name": "Folder",
                "name": "Folder",
                "parent": "root",
                "properties": {}
            }));
            for item in 0..99 {
                nodes.push(json!({
                    "id": format!("part-{folder}-{item}"),
                    "class_name": "Part",
                    "name": "Part",
                    "parent": format!("folder-{folder}"),
                    "properties": {
                        "Anchored": true,
                        "CFrame": {"$cframe": {"position": [folder as f64 + 0.123456789, item as f64, 0.0], "rotation": [1, 0, 0, 0, 1, 0, 0, 0, 1]}}
                    }
                }));
            }
        }
        let snapshot = json!({"version": 1, "sequence": 0, "nodes": nodes});
        let mut store = WorldStore::from_snapshot(&snapshot).unwrap();
        let pinned_old_view = store.view();

        let peak_shard_cap: usize = store.data.shards.iter().map(|s| s.capacity()).sum();
        let peak_order_bytes = store.data.order.storage_bytes();
        let peak_retained = store.retained_bytes();
        assert!(peak_shard_cap >= 4000);
        assert!(peak_order_bytes >= 4000 * size_of::<Option<Arc<str>>>());

        // Queue a burst of events and pending sets, then remove 39 of 40 folders in one batch.
        let mut seq = 0u64;
        let mut actions = Vec::new();
        for idx in 0..256 {
            seq += 1;
            actions.push(json!({"kind": "event", "sequence": seq, "name": "Burst", "idx": idx}));
        }
        for folder in 0..39 {
            seq += 1;
            actions.push(json!({"kind": "remove", "sequence": seq, "id": format!("folder-{folder}")}));
        }
        store
            .apply_delta(&json!({"version": 1, "delta": true, "sequence": seq, "actions": actions}))
            .unwrap();
        assert_eq!(store.len(), 101); // root + folder-39 + 99 parts
        assert!(store.data.events.capacity() >= 256);

        store.acknowledge_events(seq);
        assert_eq!(store.data.events.capacity(), 0);

        let after_partial_cap: usize = store.data.shards.iter().map(|s| s.capacity()).sum();
        let after_partial_order = store.data.order.storage_bytes();
        assert!(
            after_partial_cap * 2 < peak_shard_cap,
            "expected shard capacity ({after_partial_cap}) to shrink well below peak ({peak_shard_cap})"
        );
        assert!(
            after_partial_order * 4 < peak_order_bytes,
            "expected compacted ReceiptOrder ({after_partial_order}) to shrink >4x below peak ({peak_order_bytes})"
        );

        // Old view must remain 100% intact despite shard shrinking and ReceiptOrder compaction!
        assert_eq!(pinned_old_view.node_count(), 4001);
        drop(pinned_old_view);

        // Remove the root (clearing the entire world to 0 nodes): all shard capacities and ReceiptOrder drop to 0!
        seq += 1;
        store
            .apply_delta(&json!({
                "version": 1,
                "delta": true,
                "sequence": seq,
                "actions": [{"kind": "remove", "sequence": seq, "id": "root"}]
            }))
            .unwrap();
        assert_eq!(store.len(), 0);
        let cleared_shard_cap: usize = store.data.shards.iter().map(|s| s.capacity()).sum();
        assert_eq!(cleared_shard_cap, 0, "cleared world must release all shard HashTable capacity");
        assert_eq!(store.data.order.storage_bytes(), 0, "cleared world must release ReceiptOrder chunks");
        assert!(store.retained_bytes() * 8 < peak_retained);
    }
}
