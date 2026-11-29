//! keep received properties packed without losing anything.
//! decoded maps are temporary; keeping one for every node would eat a lot of ram.
use crate::property_storage::StoredBytes;
use crate::shared_payload::{compress_bytes, decompress_bytes, SharedPayload};
use serde::{
    de::{DeserializeSeed, IgnoredAny, MapAccess, Visitor},
    ser::SerializeMap,
    Serialize, Serializer,
};
use serde_json::{Map, Number, Value};
use std::{
    borrow::Cow,
    cell::RefCell,
    collections::{hash_map::DefaultHasher, HashMap, VecDeque},
    fmt,
    hash::{Hash, Hasher},
    io,
    sync::{Arc, Mutex, OnceLock, Weak},
};

pub(crate) fn packed_value_layout_bytes() -> usize {
    std::mem::size_of::<PackedValue>()
}

thread_local! {
    // Weak, bounded deduplication of immutable large values. Removing a world
    // releases its payloads; this cache cannot retain an old world's data.
    static LARGE_VALUES: RefCell<HashMap<u64, Vec<Weak<PackedValue>>>> = RefCell::new(HashMap::new());
    // Hot reads often select several fields from the same immutable packed
    // property block. Keep only content-validated decompressions, with no
    // references back to the world or its property owners.
    static DECODED_PATH_CACHE: RefCell<DecodedPathCache> = RefCell::new(DecodedPathCache::default());
    // Short Weak MRU cache of PropertyShape handles so bulk instance creation
    // with identical property sets avoids re-hashing and global shard locks.
    static SHAPE_MRU_CACHE: RefCell<[(u64, Weak<PropertyShape>); 4]> =
        const { RefCell::new([(0, Weak::new()), (0, Weak::new()), (0, Weak::new()), (0, Weak::new())]) };
    // Reusable scratch buffer for encoding typed property blocks without
    // per-instance heap allocations.
    static TYPED_PACK_SCRATCH: RefCell<Vec<u8>> = const { RefCell::new(Vec::new()) };
}

const DECODED_PATH_CACHE_BYTES: usize = 64 * 1024;
const DECODED_PATH_CACHE_ENTRIES: usize = 32;
const DECODED_PATH_CACHE_MAX_BLOCK: usize = 32 * 1024;

const KEY_SHARDS: usize = 16;
const MAX_KEY_BUCKETS_PER_SHARD: usize = 512;
const MAX_SHAPE_BUCKETS_PER_SHARD: usize = 512;
const MAX_TYPED_BYTES_BUCKETS_PER_SHARD: usize = 256;
const MAX_INTERN_COLLISIONS: usize = 8;
const MAX_INTERNED_TYPED_BYTES: usize = 512;
const INLINE_TYPED_CAP: usize = 22;

struct DecodedPathBlock {
    hash: u64,
    expanded: usize,
    compressed: Box<[u8]>,
    decoded: Arc<[u8]>,
}

fn decoded_path_block_cost(compressed_len: usize, decoded_len: usize) -> usize {
    compressed_len
        .saturating_add(decoded_len)
        .saturating_add(std::mem::size_of::<DecodedPathBlock>() + 32)
}

#[derive(Default)]
struct DecodedPathCache {
    blocks: VecDeque<DecodedPathBlock>,
    bytes: usize,
    #[cfg(test)]
    hits: usize,
    #[cfg(test)]
    misses: usize,
}

impl DecodedPathCache {
    #[cfg(test)]
    fn clear(&mut self) {
        self.blocks.clear();
        self.blocks.shrink_to_fit();
        self.bytes = 0;
        #[cfg(test)]
        {
            self.hits = 0;
            self.misses = 0;
        }
    }

    fn get_or_decode(&mut self, compressed: Cow<'_, [u8]>, expanded: usize) -> Arc<[u8]> {
        let mut hasher = DefaultHasher::new();
        compressed.hash(&mut hasher);
        let hash = hasher.finish();
        if let Some(index) = self.blocks.iter().rposition(|block| {
            block.hash == hash
                && block.expanded == expanded
                && block.compressed.as_ref() == compressed.as_ref()
        }) {
            let decoded = Arc::clone(&self.blocks[index].decoded);
            if index + 1 < self.blocks.len() {
                let block = self.blocks.remove(index).expect("cache index exists");
                self.blocks.push_back(block);
            }
            #[cfg(test)]
            {
                self.hits += 1;
            }
            return decoded;
        }

        #[cfg(test)]
        {
            self.misses += 1;
        }

        let decoded: Arc<[u8]> = decompress_bytes(compressed.as_ref(), expanded).into();
        // Count the cache entry and Arc allocation headers too, not just the
        // two byte buffers, so retained cache memory stays within the budget.
        let cost = decoded_path_block_cost(compressed.len(), decoded.len());
        if expanded <= DECODED_PATH_CACHE_MAX_BLOCK
            && compressed.len() <= DECODED_PATH_CACHE_MAX_BLOCK
            && cost <= DECODED_PATH_CACHE_BYTES
        {
            while self.blocks.len() >= DECODED_PATH_CACHE_ENTRIES
                || self.bytes.saturating_add(cost) > DECODED_PATH_CACHE_BYTES
            {
                let Some(old) = self.blocks.pop_front() else {
                    break;
                };
                self.bytes = self.bytes.saturating_sub(decoded_path_block_cost(
                    old.compressed.len(),
                    old.decoded.len(),
                ));
            }
            self.bytes = self.bytes.saturating_add(cost);
            self.blocks.push_back(DecodedPathBlock {
                hash,
                expanded,
                compressed: compressed.into_owned().into_boxed_slice(),
                decoded: Arc::clone(&decoded),
            });
            if self.blocks.capacity() > DECODED_PATH_CACHE_ENTRIES * 2 {
                self.blocks.shrink_to(DECODED_PATH_CACHE_ENTRIES);
            }
        }
        decoded
    }
}

#[cfg(test)]
fn decoded_path_cache_state() -> (usize, usize, usize) {
    DECODED_PATH_CACHE.with(|cache| {
        let cache = cache.borrow();
        (cache.bytes, cache.blocks.len(), cache.hits)
    })
}

#[cfg(test)]
fn clear_decoded_path_cache() {
    DECODED_PATH_CACHE.with(|cache| cache.borrow_mut().clear());
}

#[inline]
fn key_prefix_be(s: &str) -> u64 {
    let bytes = s.as_bytes();
    if bytes.len() >= 8 {
        u64::from_be_bytes([
            bytes[0], bytes[1], bytes[2], bytes[3], bytes[4], bytes[5], bytes[6], bytes[7],
        ])
    } else {
        let mut buf = [0u8; 8];
        buf[..bytes.len()].copy_from_slice(bytes);
        u64::from_be_bytes(buf)
    }
}

/// Sorted list of interned property names shared across all nodes with the
/// same typed property set (e.g. 20,000 `Part` or `Attachment` instances).
/// `prefixes` stores big-endian 8-byte prefixes in one contiguous L1 cache line
/// so hits and misses avoid chasing `Arc<str>` pointers across the heap.
#[derive(Debug)]
struct PropertyShape {
    prefixes: Box<[u64]>,
    keys: Box<[Arc<str>]>,
}

impl PropertyShape {
    fn new(keys: Box<[Arc<str>]>) -> Self {
        let prefixes = keys.iter().map(|k| key_prefix_be(k)).collect();
        Self { prefixes, keys }
    }

    #[inline]
    fn index_of(&self, target: &str) -> Option<usize> {
        let target_prefix = key_prefix_be(target);
        let prefixes = &*self.prefixes;
        if prefixes.len() <= 16 {
            for (idx, &p) in prefixes.iter().enumerate() {
                if p == target_prefix && self.keys[idx].as_ref() == target {
                    return Some(idx);
                }
                if p > target_prefix {
                    return None;
                }
            }
            None
        } else {
            let mut idx = prefixes.partition_point(|&p| p < target_prefix);
            while idx < prefixes.len() && prefixes[idx] == target_prefix {
                match self.keys[idx].as_ref().cmp(target) {
                    std::cmp::Ordering::Equal => return Some(idx),
                    std::cmp::Ordering::Greater => return None,
                    std::cmp::Ordering::Less => idx += 1,
                }
            }
            None
        }
    }
}

#[derive(Default)]
struct KeyInternShard {
    buckets: HashMap<u64, Vec<Weak<str>>>,
}

#[derive(Default)]
struct ShapeInternShard {
    buckets: HashMap<u64, Vec<Weak<PropertyShape>>>,
}

#[derive(Default)]
struct TypedBytesInternShard {
    buckets: HashMap<u64, Vec<Weak<[u8]>>>,
}

pub(crate) fn intern_property_key(key: &str) -> Arc<str> {
    static SHARDS: OnceLock<[Mutex<KeyInternShard>; KEY_SHARDS]> = OnceLock::new();
    let shards = SHARDS.get_or_init(|| std::array::from_fn(|_| Mutex::new(KeyInternShard::default())));
    let mut hasher = DefaultHasher::new();
    key.hash(&mut hasher);
    let hash = hasher.finish();
    let mut shard = shards[(hash as usize) & (KEY_SHARDS - 1)]
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    if let Some(bucket) = shard.buckets.get_mut(&hash) {
        let mut found = None;
        bucket.retain(|weak| {
            if let Some(live) = weak.upgrade() {
                if found.is_none() && live.as_ref() == key {
                    found = Some(live);
                }
                true
            } else {
                false
            }
        });
        if let Some(found) = found {
            return found;
        }
    }
    if !shard.buckets.contains_key(&hash) && shard.buckets.len() >= MAX_KEY_BUCKETS_PER_SHARD {
        shard.buckets.retain(|_, bucket| {
            bucket.retain(|weak| weak.strong_count() > 0);
            !bucket.is_empty()
        });
        if shard.buckets.capacity() >= 64
            && shard.buckets.capacity() > shard.buckets.len().saturating_mul(4)
        {
            let target = shard.buckets.len().saturating_mul(2);
            shard.buckets.shrink_to(target);
        }
    }
    let arc: Arc<str> = Arc::from(key);
    if shard.buckets.contains_key(&hash) || shard.buckets.len() < MAX_KEY_BUCKETS_PER_SHARD {
        let bucket = shard.buckets.entry(hash).or_default();
        if bucket.len() < MAX_INTERN_COLLISIONS {
            bucket.push(Arc::downgrade(&arc));
        }
    }
    arc
}

fn shape_hash_strs(keys: &[&str]) -> u64 {
    let mut hasher = DefaultHasher::new();
    keys.len().hash(&mut hasher);
    for key in keys {
        key.hash(&mut hasher);
    }
    hasher.finish()
}

fn shape_hash_arcs(keys: &[Arc<str>]) -> u64 {
    let mut hasher = DefaultHasher::new();
    keys.len().hash(&mut hasher);
    for key in keys {
        key.as_ref().hash(&mut hasher);
    }
    hasher.finish()
}

fn intern_property_shape_strs(keys: &[&str]) -> Option<Arc<PropertyShape>> {
    if keys.is_empty() {
        return None;
    }
    let hash = shape_hash_strs(keys);
    if let Some(hit) = SHAPE_MRU_CACHE.with(|cell| {
        let mru = cell.borrow();
        for (cached_hash, weak) in mru.iter() {
            if *cached_hash == hash {
                if let Some(live) = weak.upgrade() {
                    if live.keys.len() == keys.len()
                        && live.keys.iter().zip(keys).all(|(a, b)| a.as_ref() == *b)
                    {
                        return Some(live);
                    }
                }
            }
        }
        None
    }) {
        return Some(hit);
    }

    static SHARDS: OnceLock<[Mutex<ShapeInternShard>; KEY_SHARDS]> = OnceLock::new();
    let shards =
        SHARDS.get_or_init(|| std::array::from_fn(|_| Mutex::new(ShapeInternShard::default())));
    {
        let mut shard = shards[(hash as usize) & (KEY_SHARDS - 1)]
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if let Some(bucket) = shard.buckets.get_mut(&hash) {
            let mut found = None;
            bucket.retain(|weak| {
                if let Some(live) = weak.upgrade() {
                    if found.is_none()
                        && live.keys.len() == keys.len()
                        && live.keys.iter().zip(keys).all(|(a, b)| a.as_ref() == *b)
                    {
                        found = Some(live);
                    }
                    true
                } else {
                    false
                }
            });
            if let Some(found) = found {
                SHAPE_MRU_CACHE.with(|cell| {
                    let mut mru = cell.borrow_mut();
                    mru.rotate_right(1);
                    mru[0] = (hash, Arc::downgrade(&found));
                });
                return Some(found);
            }
        }
    }
    // Intern individual key Arcs outside the shape-shard lock.
    let arc_keys: Box<[Arc<str>]> = keys.iter().map(|k| intern_property_key(k)).collect();
    let shape = Arc::new(PropertyShape::new(arc_keys));
    let mut shard = shards[(hash as usize) & (KEY_SHARDS - 1)]
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    if !shard.buckets.contains_key(&hash) && shard.buckets.len() >= MAX_SHAPE_BUCKETS_PER_SHARD {
        shard.buckets.retain(|_, bucket| {
            bucket.retain(|weak| weak.strong_count() > 0);
            !bucket.is_empty()
        });
        if shard.buckets.capacity() >= 64
            && shard.buckets.capacity() > shard.buckets.len().saturating_mul(4)
        {
            let target = shard.buckets.len().saturating_mul(2);
            shard.buckets.shrink_to(target);
        }
    }
    if shard.buckets.contains_key(&hash) || shard.buckets.len() < MAX_SHAPE_BUCKETS_PER_SHARD {
        let bucket = shard.buckets.entry(hash).or_default();
        if bucket.len() < MAX_INTERN_COLLISIONS {
            bucket.push(Arc::downgrade(&shape));
        }
    }
    drop(shard);
    SHAPE_MRU_CACHE.with(|cell| {
        let mut mru = cell.borrow_mut();
        mru.rotate_right(1);
        mru[0] = (hash, Arc::downgrade(&shape));
    });
    Some(shape)
}

fn intern_property_shape_arcs(keys: Vec<Arc<str>>) -> Option<Arc<PropertyShape>> {
    if keys.is_empty() {
        return None;
    }
    static SHARDS: OnceLock<[Mutex<ShapeInternShard>; KEY_SHARDS]> = OnceLock::new();
    let shards =
        SHARDS.get_or_init(|| std::array::from_fn(|_| Mutex::new(ShapeInternShard::default())));
    let hash = shape_hash_arcs(&keys);
    let mut shard = shards[(hash as usize) & (KEY_SHARDS - 1)]
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    if let Some(bucket) = shard.buckets.get_mut(&hash) {
        let mut found = None;
        bucket.retain(|weak| {
            if let Some(live) = weak.upgrade() {
                if found.is_none()
                    && live.keys.len() == keys.len()
                    && live
                        .keys
                        .iter()
                        .zip(&keys)
                        .all(|(a, b)| Arc::ptr_eq(a, b) || a.as_ref() == b.as_ref())
                {
                    found = Some(live);
                }
                true
            } else {
                false
            }
        });
        if let Some(found) = found {
            return Some(found);
        }
    }
    if !shard.buckets.contains_key(&hash) && shard.buckets.len() >= MAX_SHAPE_BUCKETS_PER_SHARD {
        shard.buckets.retain(|_, bucket| {
            bucket.retain(|weak| weak.strong_count() > 0);
            !bucket.is_empty()
        });
        if shard.buckets.capacity() >= 64
            && shard.buckets.capacity() > shard.buckets.len().saturating_mul(4)
        {
            let target = shard.buckets.len().saturating_mul(2);
            shard.buckets.shrink_to(target);
        }
    }
    let shape = Arc::new(PropertyShape::new(keys.into_boxed_slice()));
    if shard.buckets.contains_key(&hash) || shard.buckets.len() < MAX_SHAPE_BUCKETS_PER_SHARD {
        let bucket = shard.buckets.entry(hash).or_default();
        if bucket.len() < MAX_INTERN_COLLISIONS {
            bucket.push(Arc::downgrade(&shape));
        }
    }
    Some(shape)
}

fn intern_typed_heap_slice(bytes: &[u8]) -> Arc<[u8]> {
    if bytes.len() > MAX_INTERNED_TYPED_BYTES {
        return Arc::from(bytes);
    }
    static SHARDS: OnceLock<[Mutex<TypedBytesInternShard>; KEY_SHARDS]> = OnceLock::new();
    let shards = SHARDS
        .get_or_init(|| std::array::from_fn(|_| Mutex::new(TypedBytesInternShard::default())));
    let mut hasher = DefaultHasher::new();
    bytes.hash(&mut hasher);
    let hash = hasher.finish();
    let mut shard = shards[(hash as usize) & (KEY_SHARDS - 1)]
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    if let Some(bucket) = shard.buckets.get_mut(&hash) {
        let mut found = None;
        bucket.retain(|weak| {
            if let Some(live) = weak.upgrade() {
                if found.is_none() && live.as_ref() == bytes {
                    found = Some(live);
                }
                true
            } else {
                false
            }
        });
        if let Some(found) = found {
            return found;
        }
    }
    if !shard.buckets.contains_key(&hash)
        && shard.buckets.len() >= MAX_TYPED_BYTES_BUCKETS_PER_SHARD
    {
        shard.buckets.retain(|_, bucket| {
            bucket.retain(|weak| weak.strong_count() > 0);
            !bucket.is_empty()
        });
        if shard.buckets.capacity() >= 64
            && shard.buckets.capacity() > shard.buckets.len().saturating_mul(4)
        {
            let target = shard.buckets.len().saturating_mul(2);
            shard.buckets.shrink_to(target);
        }
    }
    let arc: Arc<[u8]> = Arc::from(bytes);
    if shard.buckets.contains_key(&hash) || shard.buckets.len() < MAX_TYPED_BYTES_BUCKETS_PER_SHARD
    {
        let bucket = shard.buckets.entry(hash).or_default();
        if bucket.len() < MAX_INTERN_COLLISIONS {
            bucket.push(Arc::downgrade(&arc));
        }
    }
    arc
}

/// Inline buffer for small nodes (<= 22 encoded bytes, zero heap allocations)
/// or a deduplicated immutable slice for larger property sets.
#[derive(Clone, Debug)]
enum TypedBytes {
    Inline {
        len: u8,
        buf: [u8; INLINE_TYPED_CAP],
    },
    Heap(Arc<[u8]>),
}

impl Default for TypedBytes {
    #[inline]
    fn default() -> Self {
        Self::Inline {
            len: 0,
            buf: [0; INLINE_TYPED_CAP],
        }
    }
}

impl TypedBytes {
    #[inline]
    fn from_slice(bytes: &[u8]) -> Self {
        if bytes.len() <= INLINE_TYPED_CAP {
            let mut buf = [0u8; INLINE_TYPED_CAP];
            buf[..bytes.len()].copy_from_slice(bytes);
            Self::Inline {
                len: bytes.len() as u8,
                buf,
            }
        } else {
            Self::Heap(intern_typed_heap_slice(bytes))
        }
    }

    #[inline]
    fn from_vec(bytes: Vec<u8>) -> Self {
        Self::from_slice(&bytes)
    }

    #[inline]
    fn as_slice(&self) -> &[u8] {
        match self {
            Self::Inline { len, buf } => &buf[..usize::from(*len)],
            Self::Heap(bytes) => bytes,
        }
    }

    #[inline]
    fn heap_bytes(&self) -> usize {
        match self {
            Self::Inline { .. } => 0,
            Self::Heap(bytes) => bytes.len(),
        }
    }
}

const COMMON_STRINGS: &[&str] = &[
    "Part",
    "MeshPart",
    "Attachment",
    "Weld",
    "WeldConstraint",
    "Motor6D",
    "Folder",
    "Model",
    "Humanoid",
    "HumanoidRootPart",
    "Head",
    "UpperTorso",
    "LowerTorso",
    "LeftUpperArm",
    "RightUpperArm",
    "LeftUpperLeg",
    "RightUpperLeg",
    "Frame",
    "ScrollingFrame",
    "TextLabel",
    "TextButton",
    "TextBox",
    "ImageLabel",
    "ImageButton",
    "UIStroke",
    "UICorner",
    "UIListLayout",
    "UIPadding",
    "UIGradient",
    "UIAspectRatioConstraint",
    "UIScale",
    "Sound",
    "ParticleEmitter",
    "PointLight",
    "SpotLight",
    "SurfaceLight",
    "SurfaceGui",
    "BillboardGui",
    "ScreenGui",
    "LocalScript",
    "ModuleScript",
    "Script",
    "RemoteEvent",
    "RemoteFunction",
    "BindableEvent",
    "BindableFunction",
    "Configuration",
    "Animator",
    "Animation",
    "Decal",
    "Texture",
    "SpecialMesh",
    "BlockMesh",
    "WedgePart",
    "CornerWedgePart",
    "TrussPart",
    "UnionOperation",
    "SpawnLocation",
    "Seat",
    "VehicleSeat",
    "Tool",
    "Accessory",
    "Shirt",
    "Pants",
    "BodyColors",
    "Value",
    "BoolValue",
    "IntValue",
    "NumberValue",
    "StringValue",
    "ObjectValue",
    "CFrameValue",
    "Vector3Value",
    "Color3Value",
    "BrickColorValue",
    "RayValue",
    "received",
    "derived_received",
    "constructor_default",
    "local",
    "rbxassetid://",
    "\u{0000}",
    "Default",
    "Material",
    "Plastic",
    "SmoothPlastic",
    "Neon",
    "Glass",
    "Wood",
    "WoodPlanks",
    "Metal",
    "CorrodedMetal",
    "DiamondPlate",
    "Foil",
    "Grass",
    "Concrete",
    "Brick",
    "Granite",
    "Marble",
    "Slate",
    "Sand",
    "Fabric",
    "Ice",
    "ForceField",
    "PartType",
    "Block",
    "Ball",
    "Cylinder",
    "Wedge",
    "CornerWedge",
    "Anchored",
    "CFrame",
    "ReplicationPV",
    "Size",
    "size",
    "Position",
    "Orientation",
    "Rotation",
    "Color",
    "Color3uint8",
    "BrickColor",
    "Transparency",
    "Reflectance",
    "CanCollide",
    "CanQuery",
    "CanTouch",
    "CastShadow",
    "Massless",
    "RootPriority",
    "Name",
    "Parent",
    "Velocity",
    "RotVelocity",
    "AssemblyLinearVelocity",
    "AssemblyAngularVelocity",
    "WalkSpeed",
    "Health",
    "MaxHealth",
    "JumpPower",
    "JumpHeight",
    "Gravity",
    "Mass",
    "AssemblyMass",
    "CenterOfMass",
    "AssemblyCenterOfMass",
    "Shape",
    "MaterialVariant",
    "PivotOffset",
    "WorldPivotData",
    "C0",
    "C1",
    "Part0",
    "Part1",
    "Enabled",
    "Visible",
    "Text",
    "TextColor3",
    "BackgroundColor3",
    "BorderColor3",
    "ZIndex",
    "LayoutOrder",
];

fn common_string_index(value: &str) -> Option<u8> {
    if value.is_empty() || value.len() > 24 {
        return None;
    }
    static INDEX: OnceLock<HashMap<&'static str, u8>> = OnceLock::new();
    let table = INDEX.get_or_init(|| {
        assert!(COMMON_STRINGS.len() <= 255);
        COMMON_STRINGS
            .iter()
            .enumerate()
            .map(|(idx, &text)| (text, idx as u8))
            .collect()
    });
    table.get(value).copied()
}

// Self-delimiting lossless binary tags for Roblox & JSON property values.
const TAG_NULL: u8 = 0x00;
const TAG_FALSE: u8 = 0x01;
const TAG_TRUE: u8 = 0x02;
const TAG_EMPTY_ARRAY: u8 = 0x03;
const TAG_EMPTY_OBJECT: u8 = 0x04;
const TAG_U64_ZERO: u8 = 0x05;
const TAG_U64_ONE: u8 = 0x06;
const TAG_U8: u8 = 0x07;
const TAG_U16: u8 = 0x08;
const TAG_U32: u8 = 0x09;
const TAG_U64: u8 = 0x0A;
const TAG_NEG_I8: u8 = 0x0B;
const TAG_NEG_I16: u8 = 0x0C;
const TAG_NEG_I32: u8 = 0x0D;
const TAG_NEG_I64: u8 = 0x0E;
const TAG_F64_POS_ZERO: u8 = 0x0F;
const TAG_F64_ONE: u8 = 0x10;
const TAG_F32_EXACT: u8 = 0x11;
const TAG_F64: u8 = 0x12;
const TAG_EMPTY_STR: u8 = 0x13;
const TAG_COMMON_STR: u8 = 0x14;
const TAG_RBXASSETID_U64: u8 = 0x15;
const TAG_STR_U8: u8 = 0x16;

const TAG_VEC3_F32_ZERO: u8 = 0x20;
const TAG_VEC3_COMP: u8 = 0x21;
const TAG_VEC3_F64: u8 = 0x22;
const TAG_VEC2_F32_ZERO: u8 = 0x23;
const TAG_VEC2_COMP: u8 = 0x24;
const TAG_VEC2_F64: u8 = 0x25;
const TAG_COLOR3_U8: u8 = 0x26;
const TAG_COLOR3_COMP: u8 = 0x27;
const TAG_COLOR3_F64: u8 = 0x28;
const TAG_UDIM_COMP: u8 = 0x29;
const TAG_UDIM2_NESTED: u8 = 0x2A;
const TAG_UDIM2_NESTED_ZERO: u8 = 0x2B;
const TAG_UDIM2_FLAT: u8 = 0x2C;
const TAG_BRICKCOLOR_U16: u8 = 0x2D;
const TAG_BRICKCOLOR_U32: u8 = 0x2E;
const TAG_ENUM_U32: u8 = 0x2F;
const TAG_ENUM_NAMED: u8 = 0x30;
const TAG_REF_S1_U32: u8 = 0x31;
const TAG_REF_PAIR_U32: u8 = 0x32;
const TAG_REF_STR: u8 = 0x33;

const TAG_RAW_CF_IDENTITY_ZERO: u8 = 0x34;
const TAG_RAW_CF_AXIS: u8 = 0x35;
const TAG_RAW_CF_QUAT: u8 = 0x36;
const TAG_RAW_CF2_AXIS: u8 = 0x37;
const TAG_OPT_CF_AXIS: u8 = 0x38;
const TAG_OPT_CF_QUAT: u8 = 0x39;
const TAG_CF_ROT_ID: u8 = 0x3A;
const TAG_CF_ROT_ID_NULL: u8 = 0x3B;
const TAG_CF_ROT_ID_QUAT: u8 = 0x3C;
const TAG_CF_NORM_IDENT: u8 = 0x3D;
const TAG_CF_MAT_IDENT_FLOAT: u8 = 0x3E;
const TAG_CF_MAT_IDENT_INT: u8 = 0x3F;
const TAG_CF_MAT_FULL: u8 = 0x40;
const TAG_CF_MAT_F64: u8 = 0x41;

const TAG_BYTES_HEX_EMPTY: u8 = 0x42;
const TAG_BYTES_HEX_SMALL: u8 = 0x43;
const TAG_NUMBER_RANGE: u8 = 0x44;
const TAG_RECT_ARR: u8 = 0x45;
const TAG_RECT_VEC2: u8 = 0x46;
const TAG_FACES_U8: u8 = 0x47;
const TAG_DATETIME_I64: u8 = 0x48;
const TAG_NONFINITE: u8 = 0x49;
const TAG_FLAT_META_MAP: u8 = 0x4A;
const TAG_AXES_U8: u8 = 0x4B;
const TAG_VEC2_I16: u8 = 0x4C;
const TAG_VEC3_I16: u8 = 0x4D;
const TAG_REGION3_I16_VEC: u8 = 0x4E;
const TAG_REGION3_I16_ARR: u8 = 0x4F;
const TAG_RAY_VEC3_F32: u8 = 0x50;
const TAG_RAY_VEC3_COMP: u8 = 0x51;
const TAG_RAY_ARR_COMP: u8 = 0x52;
const TAG_REGION3_VEC3_F32: u8 = 0x53;
const TAG_REGION3_VEC3_COMP: u8 = 0x54;
const TAG_REGION3_ARR_COMP: u8 = 0x55;
const TAG_UNIQUE_ID: u8 = 0x56;
const TAG_CF_F64_MAT_IDENT_FLOAT: u8 = 0x57;
const TAG_CF_F64_MAT_IDENT_INT: u8 = 0x58;
const TAG_CF_F64_ROT_ID: u8 = 0x59;
const TAG_CF_F64_NORM_IDENT: u8 = 0x5A;
const TAG_CF_F64_POS_COMP_ROT: u8 = 0x5B;
const TAG_CF_F64_ROT_ID_NULL: u8 = 0x5C;
const TAG_CF_F64_ROT_ID_QUAT: u8 = 0x5D;

// 0 means variable-length tag; non-zero is the exact total item byte length.
const FIXED_TAG_LEN: [u8; 256] = {
    let mut table = [0u8; 256];
    table[TAG_NULL as usize] = 1;
    table[TAG_FALSE as usize] = 1;
    table[TAG_TRUE as usize] = 1;
    table[TAG_EMPTY_ARRAY as usize] = 1;
    table[TAG_EMPTY_OBJECT as usize] = 1;
    table[TAG_U64_ZERO as usize] = 1;
    table[TAG_U64_ONE as usize] = 1;
    table[TAG_U8 as usize] = 2;
    table[TAG_U16 as usize] = 3;
    table[TAG_U32 as usize] = 5;
    table[TAG_U64 as usize] = 9;
    table[TAG_NEG_I8 as usize] = 2;
    table[TAG_NEG_I16 as usize] = 3;
    table[TAG_NEG_I32 as usize] = 5;
    table[TAG_NEG_I64 as usize] = 9;
    table[TAG_F64_POS_ZERO as usize] = 1;
    table[TAG_F64_ONE as usize] = 1;
    table[TAG_F32_EXACT as usize] = 5;
    table[TAG_F64 as usize] = 9;
    table[TAG_EMPTY_STR as usize] = 1;
    table[TAG_COMMON_STR as usize] = 2;
    table[TAG_RBXASSETID_U64 as usize] = 9;
    table[TAG_VEC3_F32_ZERO as usize] = 1;
    table[TAG_VEC3_COMP as usize] = 14;
    table[TAG_VEC3_F64 as usize] = 25;
    table[TAG_VEC2_F32_ZERO as usize] = 1;
    table[TAG_VEC2_COMP as usize] = 10;
    table[TAG_VEC2_F64 as usize] = 17;
    table[TAG_COLOR3_U8 as usize] = 4;
    table[TAG_COLOR3_COMP as usize] = 14;
    table[TAG_COLOR3_F64 as usize] = 25;
    table[TAG_UDIM_COMP as usize] = 10;
    table[TAG_UDIM2_NESTED as usize] = 18;
    table[TAG_UDIM2_NESTED_ZERO as usize] = 1;
    table[TAG_UDIM2_FLAT as usize] = 18;
    table[TAG_BRICKCOLOR_U16 as usize] = 3;
    table[TAG_BRICKCOLOR_U32 as usize] = 5;
    table[TAG_ENUM_U32 as usize] = 5;
    table[TAG_REF_S1_U32 as usize] = 5;
    table[TAG_REF_PAIR_U32 as usize] = 9;
    table[TAG_RAW_CF_IDENTITY_ZERO as usize] = 1;
    table[TAG_RAW_CF_AXIS as usize] = 15;
    table[TAG_RAW_CF_QUAT as usize] = 21;
    table[TAG_RAW_CF2_AXIS as usize] = 15;
    table[TAG_OPT_CF_AXIS as usize] = 15;
    table[TAG_OPT_CF_QUAT as usize] = 20;
    table[TAG_CF_ROT_ID as usize] = 15;
    table[TAG_CF_ROT_ID_NULL as usize] = 15;
    table[TAG_CF_ROT_ID_QUAT as usize] = 21;
    table[TAG_CF_NORM_IDENT as usize] = 15;
    table[TAG_CF_MAT_IDENT_FLOAT as usize] = 14;
    table[TAG_CF_MAT_IDENT_INT as usize] = 14;
    table[TAG_CF_MAT_FULL as usize] = 52;
    table[TAG_CF_MAT_F64 as usize] = 97;
    table[TAG_BYTES_HEX_EMPTY as usize] = 1;
    table[TAG_NUMBER_RANGE as usize] = 10;
    table[TAG_RECT_ARR as usize] = 18;
    table[TAG_RECT_VEC2 as usize] = 18;
    table[TAG_FACES_U8 as usize] = 2;
    table[TAG_DATETIME_I64 as usize] = 9;
    table[TAG_NONFINITE as usize] = 2;
    table[TAG_AXES_U8 as usize] = 2;
    table[TAG_VEC2_I16 as usize] = 5;
    table[TAG_VEC3_I16 as usize] = 7;
    table[TAG_REGION3_I16_VEC as usize] = 13;
    table[TAG_REGION3_I16_ARR as usize] = 13;
    table[TAG_RAY_VEC3_F32 as usize] = 25;
    table[TAG_RAY_VEC3_COMP as usize] = 27;
    table[TAG_RAY_ARR_COMP as usize] = 27;
    table[TAG_REGION3_VEC3_F32 as usize] = 25;
    table[TAG_REGION3_VEC3_COMP as usize] = 27;
    table[TAG_REGION3_ARR_COMP as usize] = 27;
    table[TAG_UNIQUE_ID as usize] = 17;
    table[TAG_CF_F64_MAT_IDENT_FLOAT as usize] = 25;
    table[TAG_CF_F64_MAT_IDENT_INT as usize] = 25;
    table[TAG_CF_F64_ROT_ID as usize] = 26;
    table[TAG_CF_F64_NORM_IDENT as usize] = 26;
    table[TAG_CF_F64_POS_COMP_ROT as usize] = 64;
    table[TAG_CF_F64_ROT_ID_NULL as usize] = 26;
    table[TAG_CF_F64_ROT_ID_QUAT as usize] = 32;
    table
};

#[inline]
fn inline_str_encoded_len(bytes: &[u8]) -> usize {
    if bytes[0] == 0xFF {
        2
    } else {
        1 + usize::from(bytes[0])
    }
}

#[cold]
#[inline(never)]
fn encoded_var_item_len(tag: u8, bytes: &[u8]) -> usize {
    match tag {
        TAG_STR_U8 | TAG_REF_STR | TAG_BYTES_HEX_SMALL => 2 + usize::from(bytes[1]),
        TAG_ENUM_NAMED => {
            let t_len = inline_str_encoded_len(&bytes[1..]);
            let n_len = inline_str_encoded_len(&bytes[1 + t_len..]);
            1 + t_len + n_len + 4
        }
        TAG_FLAT_META_MAP => 3 + usize::from(u16::from_le_bytes([bytes[1], bytes[2]])),
        _ => unreachable!("unknown compact property tag {tag:#x}"),
    }
}

#[inline(always)]
fn encoded_item_len(bytes: &[u8]) -> usize {
    let tag = bytes[0];
    let fixed = FIXED_TAG_LEN[usize::from(tag)];
    if fixed != 0 {
        usize::from(fixed)
    } else {
        encoded_var_item_len(tag, bytes)
    }
}

#[inline]
fn typed_item_range(bytes: &[u8], target_idx: usize) -> std::ops::Range<usize> {
    let mut offset = 0usize;
    for _ in 0..target_idx {
        offset += encoded_item_len(&bytes[offset..]);
    }
    let len = encoded_item_len(&bytes[offset..]);
    offset..(offset + len)
}

#[inline]
fn is_f64_pos_zero(v: &Value) -> bool {
    match v {
        Value::Number(n) if !n.is_u64() && !n.is_i64() => {
            n.as_f64().is_some_and(|f| f.to_bits() == 0)
        }
        _ => false,
    }
}

#[inline]
fn is_f64_one(v: &Value) -> bool {
    match v {
        Value::Number(n) if !n.is_u64() && !n.is_i64() => n
            .as_f64()
            .is_some_and(|f| f.to_bits() == 1.0_f64.to_bits()),
        _ => false,
    }
}

#[inline]
fn encode_comp(v: &Value) -> Option<(u8, u32)> {
    let Value::Number(n) = v else { return None };
    if n.is_u64() {
        let u = u32::try_from(n.as_u64()?).ok()?;
        Some((1, u))
    } else if n.is_i64() {
        let i = n.as_i64()?;
        if i >= 0 {
            return None;
        }
        let w = i32::try_from(i).ok()? as u32;
        Some((2, w))
    } else {
        let f = n.as_f64()?;
        let f32_v = f as f32;
        if f64::from(f32_v).to_bits() == f.to_bits() {
            Some((0, f32_v.to_bits()))
        } else {
            None
        }
    }
}

#[inline]
fn decode_comp(kind: u8, word: u32) -> Value {
    match kind & 0b11 {
        0 => Value::Number(
            Number::from_f64(f64::from(f32::from_bits(word))).expect("finite encoded f32"),
        ),
        1 => Value::Number(Number::from(u64::from(word))),
        2 => Value::Number(Number::from(i64::from(word as i32))),
        _ => unreachable!("invalid component kind"),
    }
}

#[inline(always)]
fn decode_comp_f64(kind: u8, word: u32) -> f64 {
    match kind & 0b11 {
        0 => f64::from(f32::from_bits(word)),
        1 => f64::from(word),
        2 => f64::from(word as i32),
        _ => unreachable!("invalid component kind"),
    }
}

#[inline(always)]
fn decode_comp2_f64(kinds: u8, bytes: &[u8]) -> [f64; 2] {
    let w0 = u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]);
    let w1 = u32::from_le_bytes([bytes[4], bytes[5], bytes[6], bytes[7]]);
    [decode_comp_f64(kinds, w0), decode_comp_f64(kinds >> 2, w1)]
}

#[inline(always)]
fn decode_comp3_f64(kinds: u8, bytes: &[u8]) -> [f64; 3] {
    let w0 = u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]);
    let w1 = u32::from_le_bytes([bytes[4], bytes[5], bytes[6], bytes[7]]);
    let w2 = u32::from_le_bytes([bytes[8], bytes[9], bytes[10], bytes[11]]);
    [
        decode_comp_f64(kinds, w0),
        decode_comp_f64(kinds >> 2, w1),
        decode_comp_f64(kinds >> 4, w2),
    ]
}

#[inline(always)]
fn decode_f64_2(bytes: &[u8]) -> [f64; 2] {
    let b0 = u64::from_le_bytes(bytes[0..8].try_into().unwrap());
    let b1 = u64::from_le_bytes(bytes[8..16].try_into().unwrap());
    [f64::from_bits(b0), f64::from_bits(b1)]
}

#[inline(always)]
fn decode_f64_3(bytes: &[u8]) -> [f64; 3] {
    let b0 = u64::from_le_bytes(bytes[0..8].try_into().unwrap());
    let b1 = u64::from_le_bytes(bytes[8..16].try_into().unwrap());
    let b2 = u64::from_le_bytes(bytes[16..24].try_into().unwrap());
    [f64::from_bits(b0), f64::from_bits(b1), f64::from_bits(b2)]
}

#[inline(always)]
fn decode_f64_9(bytes: &[u8]) -> [f64; 9] {
    let mut out = [0.0; 9];
    for (idx, dst) in out.iter_mut().enumerate() {
        let bits = u64::from_le_bytes(bytes[idx * 8..(idx + 1) * 8].try_into().unwrap());
        *dst = f64::from_bits(bits);
    }
    out
}

#[inline]
fn encode_comp2(items: &[Value]) -> Option<(u8, [u32; 2])> {
    if items.len() != 2 {
        return None;
    }
    let (k0, w0) = encode_comp(&items[0])?;
    let (k1, w1) = encode_comp(&items[1])?;
    Some((k0 | (k1 << 2), [w0, w1]))
}

#[inline]
fn decode_comp2(kinds: u8, bytes: &[u8]) -> [Value; 2] {
    let w0 = u32::from_le_bytes(bytes[0..4].try_into().unwrap());
    let w1 = u32::from_le_bytes(bytes[4..8].try_into().unwrap());
    [decode_comp(kinds, w0), decode_comp(kinds >> 2, w1)]
}

#[inline]
fn encode_comp3(items: &[Value]) -> Option<(u8, [u32; 3])> {
    if items.len() != 3 {
        return None;
    }
    let (k0, w0) = encode_comp(&items[0])?;
    let (k1, w1) = encode_comp(&items[1])?;
    let (k2, w2) = encode_comp(&items[2])?;
    Some((k0 | (k1 << 2) | (k2 << 4), [w0, w1, w2]))
}

#[inline]
fn decode_comp3(kinds: u8, bytes: &[u8]) -> [Value; 3] {
    let w0 = u32::from_le_bytes(bytes[0..4].try_into().unwrap());
    let w1 = u32::from_le_bytes(bytes[4..8].try_into().unwrap());
    let w2 = u32::from_le_bytes(bytes[8..12].try_into().unwrap());
    [
        decode_comp(kinds, w0),
        decode_comp(kinds >> 2, w1),
        decode_comp(kinds >> 4, w2),
    ]
}

#[inline]
fn encode_comp4(a: &[Value], b: &[Value]) -> Option<(u8, [u32; 4])> {
    if a.len() != 2 || b.len() != 2 {
        return None;
    }
    let (k0, w0) = encode_comp(&a[0])?;
    let (k1, w1) = encode_comp(&a[1])?;
    let (k2, w2) = encode_comp(&b[0])?;
    let (k3, w3) = encode_comp(&b[1])?;
    Some((k0 | (k1 << 2) | (k2 << 4) | (k3 << 6), [w0, w1, w2, w3]))
}

#[inline]
fn decode_comp4(kinds: u8, bytes: &[u8]) -> [Value; 4] {
    let w0 = u32::from_le_bytes(bytes[0..4].try_into().unwrap());
    let w1 = u32::from_le_bytes(bytes[4..8].try_into().unwrap());
    let w2 = u32::from_le_bytes(bytes[8..12].try_into().unwrap());
    let w3 = u32::from_le_bytes(bytes[12..16].try_into().unwrap());
    [
        decode_comp(kinds, w0),
        decode_comp(kinds >> 2, w1),
        decode_comp(kinds >> 4, w2),
        decode_comp(kinds >> 6, w3),
    ]
}

#[inline]
fn encode_json_i16(v: &Value) -> Option<i16> {
    let Value::Number(n) = v else { return None };
    if n.is_u64() {
        i16::try_from(n.as_u64()?).ok()
    } else if n.is_i64() {
        let i = n.as_i64()?;
        debug_assert!(i < 0);
        i16::try_from(i).ok()
    } else {
        None
    }
}

#[inline]
fn decode_json_i16(bytes: &[u8]) -> Value {
    let v = i16::from_le_bytes([bytes[0], bytes[1]]);
    if v >= 0 {
        Value::Number(Number::from(v as u64))
    } else {
        Value::Number(Number::from(i64::from(v)))
    }
}

fn encode_i16_slice<const N: usize>(items: &[Value]) -> Option<[i16; N]> {
    if items.len() != N {
        return None;
    }
    let mut out = [0i16; N];
    for (idx, item) in items.iter().enumerate() {
        out[idx] = encode_json_i16(item)?;
    }
    Some(out)
}

fn decode_i16_vec(bytes: &[u8], count: usize) -> Vec<Value> {
    let mut out = Vec::with_capacity(count);
    for idx in 0..count {
        out.push(decode_json_i16(&bytes[idx * 2..(idx + 1) * 2]));
    }
    out
}

const F32_TAGGED_NAN_BITS: u32 = 0x7fc0_0000;
const F32_TAGGED_POS_INF_BITS: u32 = 0x7f80_0000;
const F32_TAGGED_NEG_INF_BITS: u32 = 0xff80_0000;

#[inline]
fn encode_f32_or_tagged(v: &Value) -> Option<u32> {
    match v {
        Value::Number(n) => {
            if n.is_u64() || n.is_i64() {
                return None;
            }
            let f = n.as_f64()?;
            if !f.is_finite() {
                return None;
            }
            let f32_v = f as f32;
            if f32_v.is_finite() && f64::from(f32_v).to_bits() == f.to_bits() {
                Some(f32_v.to_bits())
            } else {
                None
            }
        }
        Value::Object(obj) if obj.len() == 1 => match obj.get("$number").and_then(Value::as_str) {
            Some("nan") => Some(F32_TAGGED_NAN_BITS),
            Some("inf") => Some(F32_TAGGED_POS_INF_BITS),
            Some("-inf") => Some(F32_TAGGED_NEG_INF_BITS),
            _ => None,
        },
        _ => None,
    }
}

#[inline]
fn decode_f32_or_tagged(bytes: &[u8]) -> Value {
    let bits = u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]);
    match bits {
        F32_TAGGED_NAN_BITS => single_key_obj("$number", Value::String("nan".to_owned())),
        F32_TAGGED_POS_INF_BITS => single_key_obj("$number", Value::String("inf".to_owned())),
        F32_TAGGED_NEG_INF_BITS => single_key_obj("$number", Value::String("-inf".to_owned())),
        finite => Value::Number(
            Number::from_f64(f64::from(f32::from_bits(finite))).expect("finite encoded f32"),
        ),
    }
}

fn encode_f32_vec3_pair(a: &[Value], b: &[Value]) -> Option<[u32; 6]> {
    if a.len() != 3 || b.len() != 3 {
        return None;
    }
    Some([
        encode_f32_or_tagged(&a[0])?,
        encode_f32_or_tagged(&a[1])?,
        encode_f32_or_tagged(&a[2])?,
        encode_f32_or_tagged(&b[0])?,
        encode_f32_or_tagged(&b[1])?,
        encode_f32_or_tagged(&b[2])?,
    ])
}

fn decode_f32_vec3_pair(bytes: &[u8]) -> ([Value; 3], [Value; 3]) {
    (
        [
            decode_f32_or_tagged(&bytes[0..4]),
            decode_f32_or_tagged(&bytes[4..8]),
            decode_f32_or_tagged(&bytes[8..12]),
        ],
        [
            decode_f32_or_tagged(&bytes[12..16]),
            decode_f32_or_tagged(&bytes[16..20]),
            decode_f32_or_tagged(&bytes[20..24]),
        ],
    )
}

fn encode_f64_slice<const N: usize>(items: &[Value]) -> Option<[u64; N]> {
    if items.len() != N {
        return None;
    }
    let mut out = [0u64; N];
    for (idx, item) in items.iter().enumerate() {
        let Value::Number(n) = item else { return None };
        if n.is_u64() || n.is_i64() {
            return None;
        }
        out[idx] = n.as_f64()?.to_bits();
    }
    Some(out)
}

fn decode_f64_vec(bytes: &[u8], count: usize) -> Vec<Value> {
    let mut out = Vec::with_capacity(count);
    for idx in 0..count {
        let bits = u64::from_le_bytes(bytes[idx * 8..(idx + 1) * 8].try_into().unwrap());
        out.push(Value::Number(
            Number::from_f64(f64::from_bits(bits)).expect("finite encoded f64"),
        ));
    }
    out
}

fn parse_canonical_u32(text: &str) -> Option<u32> {
    if text.is_empty() || (text.len() > 1 && text.starts_with('0')) {
        return None;
    }
    if !text.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    text.parse::<u32>().ok()
}

fn parse_canonical_u64(text: &str) -> Option<u64> {
    if text.is_empty() || (text.len() > 1 && text.starts_with('0')) {
        return None;
    }
    if !text.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    text.parse::<u64>().ok()
}

fn decode_lower_hex_6(text: &str) -> Option<[u8; 6]> {
    if text.len() != 12 {
        return None;
    }
    let mut out = [0u8; 6];
    for (idx, pair) in text.as_bytes().chunks_exact(2).enumerate() {
        let nibble = |b: u8| match b {
            b'0'..=b'9' => Some(b - b'0'),
            b'a'..=b'f' => Some(b - b'a' + 10),
            _ => None,
        };
        out[idx] = (nibble(pair[0])? << 4) | nibble(pair[1])?;
    }
    Some(out)
}

fn encode_lower_hex(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(HEX[usize::from(b >> 4)] as char);
        out.push(HEX[usize::from(b & 0x0f)] as char);
    }
    out
}

fn encode_inline_str(text: &str, out: &mut Vec<u8>) -> bool {
    if text.len() >= 2 {
        if let Some(idx) = common_string_index(text) {
            out.push(0xFF);
            out.push(idx);
            return true;
        }
    }
    if text.len() >= 0xFF {
        return false;
    }
    out.push(text.len() as u8);
    out.extend_from_slice(text.as_bytes());
    true
}

fn decode_inline_str(bytes: &[u8]) -> (&str, usize) {
    if bytes[0] == 0xFF {
        (COMMON_STRINGS[usize::from(bytes[1])], 2)
    } else {
        let len = usize::from(bytes[0]);
        let s = std::str::from_utf8(&bytes[1..1 + len]).expect("internally encoded UTF-8");
        (s, 1 + len)
    }
}

fn is_identity_rot_float(rot: &[Value]) -> bool {
    rot.len() == 9
        && is_f64_one(&rot[0])
        && is_f64_pos_zero(&rot[1])
        && is_f64_pos_zero(&rot[2])
        && is_f64_pos_zero(&rot[3])
        && is_f64_one(&rot[4])
        && is_f64_pos_zero(&rot[5])
        && is_f64_pos_zero(&rot[6])
        && is_f64_pos_zero(&rot[7])
        && is_f64_one(&rot[8])
}

fn is_identity_rot_int(rot: &[Value]) -> bool {
    rot.len() == 9
        && rot[0].as_u64() == Some(1)
        && rot[1].as_u64() == Some(0)
        && rot[2].as_u64() == Some(0)
        && rot[3].as_u64() == Some(0)
        && rot[4].as_u64() == Some(1)
        && rot[5].as_u64() == Some(0)
        && rot[6].as_u64() == Some(0)
        && rot[7].as_u64() == Some(0)
        && rot[8].as_u64() == Some(1)
}

fn push_words(out: &mut Vec<u8>, words: &[u32]) {
    for &w in words {
        out.extend_from_slice(&w.to_le_bytes());
    }
}

fn push_u64s(out: &mut Vec<u8>, words: &[u64]) {
    for &w in words {
        out.extend_from_slice(&w.to_le_bytes());
    }
}

fn encode_typed_entry(prop_name: &str, value: &Value, out: &mut Vec<u8>) -> bool {
    if encode_typed_value(value, out) {
        return true;
    }
    if !matches!(prop_name, "origins" | "property_revisions") {
        return false;
    }
    let Some(map) = value.as_object() else {
        return false;
    };
    if map.is_empty() || map.len() > 32 {
        return false;
    }
    let mut body = Vec::with_capacity(1 + map.len() * 4);
    body.push(map.len() as u8);
    for (k, v) in map {
        if !encode_inline_str(k, &mut body) {
            return false;
        }
        match v {
            Value::Null => body.push(0),
            Value::String(s) => {
                let Some(idx) = common_string_index(s) else {
                    return false;
                };
                body.push(1);
                body.push(idx);
            }
            Value::Number(n) if n.is_u64() => {
                let u = n.as_u64().expect("checked u64");
                if let Ok(b) = u8::try_from(u) {
                    body.push(2);
                    body.push(b);
                } else if let Ok(v16) = u16::try_from(u) {
                    body.push(3);
                    body.extend_from_slice(&v16.to_le_bytes());
                } else if let Ok(v32) = u32::try_from(u) {
                    body.push(4);
                    body.extend_from_slice(&v32.to_le_bytes());
                } else {
                    body.push(5);
                    body.extend_from_slice(&u.to_le_bytes());
                }
            }
            _ => return false,
        }
    }
    let Ok(payload_len) = u16::try_from(body.len()) else {
        return false;
    };
    #[cfg(debug_assertions)]
    let start_len = out.len();

    out.push(TAG_FLAT_META_MAP);
    out.extend_from_slice(&payload_len.to_le_bytes());
    out.extend_from_slice(&body);

    #[cfg(debug_assertions)]
    {
        let slice = &out[start_len..];
        debug_assert_eq!(encoded_item_len(slice), slice.len());
        let roundtrip = decode_typed_value(slice);
        debug_assert_eq!(&roundtrip, value);
        debug_assert_eq!(
            serde_json::to_vec(&roundtrip).unwrap(),
            serde_json::to_vec(value).unwrap()
        );
    }
    true
}

#[inline]
fn decode_flat_meta_val(bytes: &[u8]) -> (Value, usize) {
    match bytes[0] {
        0 => (Value::Null, 1),
        1 => (
            Value::String(COMMON_STRINGS[usize::from(bytes[1])].to_owned()),
            2,
        ),
        2 => (Value::Number(Number::from(u64::from(bytes[1]))), 2),
        3 => (
            Value::Number(Number::from(u64::from(u16::from_le_bytes([
                bytes[1], bytes[2],
            ])))),
            3,
        ),
        4 => (
            Value::Number(Number::from(u64::from(u32::from_le_bytes(
                bytes[1..5].try_into().unwrap(),
            )))),
            5,
        ),
        5 => (
            Value::Number(Number::from(u64::from_le_bytes(
                bytes[1..9].try_into().unwrap(),
            ))),
            9,
        ),
        other => unreachable!("unknown flat metadata value tag {other}"),
    }
}

#[inline]
fn flat_meta_val_len(tag: u8) -> usize {
    match tag {
        0 => 1,
        1 | 2 => 2,
        3 => 3,
        4 => 5,
        5 => 9,
        other => unreachable!("unknown flat metadata value tag {other}"),
    }
}

fn lookup_flat_meta_map(bytes: &[u8], target: &str) -> Option<Value> {
    let count = usize::from(bytes[3]);
    let mut pos = 4usize;
    for _ in 0..count {
        let (k, k_len) = decode_inline_str(&bytes[pos..]);
        pos += k_len;
        match k.cmp(target) {
            std::cmp::Ordering::Equal => return Some(decode_flat_meta_val(&bytes[pos..]).0),
            std::cmp::Ordering::Greater => return None,
            std::cmp::Ordering::Less => pos += flat_meta_val_len(bytes[pos]),
        }
    }
    None
}

fn lookup_flat_meta_u64(bytes: &[u8], target: &str) -> Option<u64> {
    let count = usize::from(bytes[3]);
    let mut pos = 4usize;
    for _ in 0..count {
        let (k, k_len) = decode_inline_str(&bytes[pos..]);
        pos += k_len;
        match k.cmp(target) {
            std::cmp::Ordering::Equal => {
                return match bytes[pos] {
                    2 => Some(u64::from(bytes[pos + 1])),
                    3 => Some(u64::from(u16::from_le_bytes([
                        bytes[pos + 1],
                        bytes[pos + 2],
                    ]))),
                    4 => Some(u64::from(u32::from_le_bytes(
                        bytes[pos + 1..pos + 5].try_into().unwrap(),
                    ))),
                    5 => Some(u64::from_le_bytes(
                        bytes[pos + 1..pos + 9].try_into().unwrap(),
                    )),
                    _ => None,
                };
            }
            std::cmp::Ordering::Greater => return None,
            std::cmp::Ordering::Less => pos += flat_meta_val_len(bytes[pos]),
        }
    }
    None
}

/// Encode `value` into `out` if and only if `decode_typed_value` reproduces the
/// exact JSON representation bit-for-bit. Assumes `!large(value)`.
fn encode_typed_value(value: &Value, out: &mut Vec<u8>) -> bool {
    #[cfg(debug_assertions)]
    let start_len = out.len();

    let encoded = match value {
        Value::Null => {
            out.push(TAG_NULL);
            true
        }
        Value::Bool(false) => {
            out.push(TAG_FALSE);
            true
        }
        Value::Bool(true) => {
            out.push(TAG_TRUE);
            true
        }
        Value::Number(n) => {
            if n.is_u64() {
                let u = n.as_u64().expect("checked u64");
                if u == 0 {
                    out.push(TAG_U64_ZERO);
                } else if u == 1 {
                    out.push(TAG_U64_ONE);
                } else if let Ok(b) = u8::try_from(u) {
                    out.push(TAG_U8);
                    out.push(b);
                } else if let Ok(v) = u16::try_from(u) {
                    out.push(TAG_U16);
                    out.extend_from_slice(&v.to_le_bytes());
                } else if let Ok(v) = u32::try_from(u) {
                    out.push(TAG_U32);
                    out.extend_from_slice(&v.to_le_bytes());
                } else {
                    out.push(TAG_U64);
                    out.extend_from_slice(&u.to_le_bytes());
                }
                true
            } else if n.is_i64() {
                let i = n.as_i64().expect("checked neg i64");
                debug_assert!(i < 0);
                if let Ok(b) = i8::try_from(i) {
                    out.push(TAG_NEG_I8);
                    out.push(b as u8);
                } else if let Ok(v) = i16::try_from(i) {
                    out.push(TAG_NEG_I16);
                    out.extend_from_slice(&v.to_le_bytes());
                } else if let Ok(v) = i32::try_from(i) {
                    out.push(TAG_NEG_I32);
                    out.extend_from_slice(&v.to_le_bytes());
                } else {
                    out.push(TAG_NEG_I64);
                    out.extend_from_slice(&i.to_le_bytes());
                }
                true
            } else if let Some(f) = n.as_f64() {
                let bits = f.to_bits();
                if bits == 0 {
                    out.push(TAG_F64_POS_ZERO);
                } else if bits == 1.0_f64.to_bits() {
                    out.push(TAG_F64_ONE);
                } else {
                    let f32_v = f as f32;
                    if f64::from(f32_v).to_bits() == bits {
                        out.push(TAG_F32_EXACT);
                        out.extend_from_slice(&f32_v.to_bits().to_le_bytes());
                    } else {
                        out.push(TAG_F64);
                        out.extend_from_slice(&bits.to_le_bytes());
                    }
                }
                true
            } else {
                false
            }
        }
        Value::String(s) => {
            if s.is_empty() {
                out.push(TAG_EMPTY_STR);
                true
            } else if let Some(idx) = common_string_index(s) {
                out.push(TAG_COMMON_STR);
                out.push(idx);
                true
            } else if let Some(id) = s.strip_prefix("rbxassetid://").and_then(parse_canonical_u64) {
                out.push(TAG_RBXASSETID_U64);
                out.extend_from_slice(&id.to_le_bytes());
                true
            } else if s.len() <= usize::from(u8::MAX) {
                out.push(TAG_STR_U8);
                out.push(s.len() as u8);
                out.extend_from_slice(s.as_bytes());
                true
            } else {
                false
            }
        }
        Value::Array(items) if items.is_empty() => {
            out.push(TAG_EMPTY_ARRAY);
            true
        }
        Value::Array(_) => false,
        Value::Object(map) => encode_typed_object(map, out),
    };

    #[cfg(debug_assertions)]
    if encoded {
        let slice = &out[start_len..];
        debug_assert_eq!(encoded_item_len(slice), slice.len());
        let roundtrip = decode_typed_value(slice);
        debug_assert_eq!(&roundtrip, value);
        debug_assert_eq!(
            serde_json::to_vec(&roundtrip).unwrap(),
            serde_json::to_vec(value).unwrap()
        );
    }

    encoded
}

fn encode_typed_object(map: &Map<String, Value>, out: &mut Vec<u8>) -> bool {
    match map.len() {
        0 => {
            out.push(TAG_EMPTY_OBJECT);
            true
        }
        1 => {
            let (key, val) = map.iter().next().expect("single entry");
            match key.as_str() {
                "$vector3" => {
                    let Some(items) = val.as_array() else { return false };
                    if items.len() == 3 && items.iter().all(is_f64_pos_zero) {
                        out.push(TAG_VEC3_F32_ZERO);
                        true
                    } else if let Some((kinds, words)) = encode_comp3(items) {
                        out.push(TAG_VEC3_COMP);
                        out.push(kinds);
                        push_words(out, &words);
                        true
                    } else if let Some(words) = encode_f64_slice::<3>(items) {
                        out.push(TAG_VEC3_F64);
                        push_u64s(out, &words);
                        true
                    } else {
                        false
                    }
                }
                "$vector2" => {
                    let Some(items) = val.as_array() else { return false };
                    if items.len() == 2 && items.iter().all(is_f64_pos_zero) {
                        out.push(TAG_VEC2_F32_ZERO);
                        true
                    } else if let Some((kinds, words)) = encode_comp2(items) {
                        out.push(TAG_VEC2_COMP);
                        out.push(kinds);
                        push_words(out, &words);
                        true
                    } else if let Some(words) = encode_f64_slice::<2>(items) {
                        out.push(TAG_VEC2_F64);
                        push_u64s(out, &words);
                        true
                    } else {
                        false
                    }
                }
                "$color3" => {
                    let Some(items) = val.as_array() else { return false };
                    if items.len() != 3 {
                        return false;
                    }
                    if let Some(rgb) = try_encode_color3_u8(items) {
                        out.push(TAG_COLOR3_U8);
                        out.extend_from_slice(&rgb);
                        true
                    } else if let Some((kinds, words)) = encode_comp3(items) {
                        out.push(TAG_COLOR3_COMP);
                        out.push(kinds);
                        push_words(out, &words);
                        true
                    } else if let Some(words) = encode_f64_slice::<3>(items) {
                        out.push(TAG_COLOR3_F64);
                        push_u64s(out, &words);
                        true
                    } else {
                        false
                    }
                }
                "$udim" => {
                    let Some(items) = val.as_array() else { return false };
                    let Some((kinds, words)) = encode_comp2(items) else { return false };
                    out.push(TAG_UDIM_COMP);
                    out.push(kinds);
                    push_words(out, &words);
                    true
                }
                "$udim2" => {
                    let Some(items) = val.as_array() else { return false };
                    if items.len() == 2 {
                        let Some(x_obj) = items[0].as_object().filter(|m| m.len() == 1) else {
                            return false;
                        };
                        let Some(y_obj) = items[1].as_object().filter(|m| m.len() == 1) else {
                            return false;
                        };
                        let Some(x) = x_obj.get("$udim").and_then(Value::as_array) else {
                            return false;
                        };
                        let Some(y) = y_obj.get("$udim").and_then(Value::as_array) else {
                            return false;
                        };
                        if x.len() == 2
                            && y.len() == 2
                            && is_f64_pos_zero(&x[0])
                            && x[1].as_u64() == Some(0)
                            && is_f64_pos_zero(&y[0])
                            && y[1].as_u64() == Some(0)
                        {
                            out.push(TAG_UDIM2_NESTED_ZERO);
                            return true;
                        }
                        let Some((kinds, words)) = encode_comp4(x, y) else {
                            return false;
                        };
                        out.push(TAG_UDIM2_NESTED);
                        out.push(kinds);
                        push_words(out, &words);
                        true
                    } else if items.len() == 4 {
                        let Some((kinds, words)) = encode_comp4(&items[0..2], &items[2..4]) else {
                            return false;
                        };
                        out.push(TAG_UDIM2_FLAT);
                        out.push(kinds);
                        push_words(out, &words);
                        true
                    } else {
                        false
                    }
                }
                "$brickcolor" => {
                    let Value::Number(n) = val else { return false };
                    if !n.is_u64() {
                        return false;
                    }
                    let Some(u) = n.as_u64() else { return false };
                    if let Ok(v) = u16::try_from(u) {
                        out.push(TAG_BRICKCOLOR_U16);
                        out.extend_from_slice(&v.to_le_bytes());
                        true
                    } else if let Ok(v) = u32::try_from(u) {
                        out.push(TAG_BRICKCOLOR_U32);
                        out.extend_from_slice(&v.to_le_bytes());
                        true
                    } else {
                        false
                    }
                }
                "$enum" => match val {
                    Value::Number(n) if n.is_u64() => {
                        let Some(u) = n.as_u64().and_then(|u| u32::try_from(u).ok()) else {
                            return false;
                        };
                        out.push(TAG_ENUM_U32);
                        out.extend_from_slice(&u.to_le_bytes());
                        true
                    }
                    Value::Object(inner) if inner.len() == 3 => {
                        let Some(t) = inner.get("type").and_then(Value::as_str) else {
                            return false;
                        };
                        let Some(name) = inner.get("name").and_then(Value::as_str) else {
                            return false;
                        };
                        let Some(v_num) = inner.get("value").and_then(Value::as_number_ref) else {
                            return false;
                        };
                        if !v_num.is_u64() {
                            return false;
                        }
                        let Some(v) = v_num.as_u64().and_then(|u| u32::try_from(u).ok()) else {
                            return false;
                        };
                        if t.len() >= 0xFF || name.len() >= 0xFF {
                            return false;
                        }
                        out.push(TAG_ENUM_NAMED);
                        let ok_t = encode_inline_str(t, out);
                        let ok_n = encode_inline_str(name, out);
                        debug_assert!(ok_t && ok_n);
                        out.extend_from_slice(&v.to_le_bytes());
                        true
                    }
                    _ => false,
                },
                "$ref" => {
                    let Some(s) = val.as_str() else { return false };
                    if let Some((scope_s, idx_s)) = s.split_once(':') {
                        if let (Some(scope), Some(idx)) =
                            (parse_canonical_u32(scope_s), parse_canonical_u32(idx_s))
                        {
                            if scope == 1 {
                                out.push(TAG_REF_S1_U32);
                                out.extend_from_slice(&idx.to_le_bytes());
                            } else {
                                out.push(TAG_REF_PAIR_U32);
                                out.extend_from_slice(&scope.to_le_bytes());
                                out.extend_from_slice(&idx.to_le_bytes());
                            }
                            return true;
                        }
                    }
                    if s.len() <= usize::from(u8::MAX) {
                        out.push(TAG_REF_STR);
                        out.push(s.len() as u8);
                        out.extend_from_slice(s.as_bytes());
                        true
                    } else {
                        false
                    }
                }
                "$cframe" => {
                    let Some(cf) = val.as_object() else { return false };
                    encode_cframe_inner(cf, out)
                }
                "$bytes_hex" => {
                    let Some(raw) = canonical_hex_bytes_map(map) else {
                        return false;
                    };
                    if raw.is_empty() {
                        out.push(TAG_BYTES_HEX_EMPTY);
                        true
                    } else if raw.len() <= usize::from(u8::MAX) {
                        out.push(TAG_BYTES_HEX_SMALL);
                        out.push(raw.len() as u8);
                        out.extend_from_slice(&raw);
                        true
                    } else {
                        false
                    }
                }
                "$number_range" => {
                    let Some(items) = val.as_array() else { return false };
                    let Some((kinds, words)) = encode_comp2(items) else { return false };
                    out.push(TAG_NUMBER_RANGE);
                    out.push(kinds);
                    push_words(out, &words);
                    true
                }
                "$rect" => {
                    let Some(items) = val.as_array().filter(|a| a.len() == 2) else {
                        return false;
                    };
                    if let (Some(a), Some(b)) = (items[0].as_array(), items[1].as_array()) {
                        let Some((kinds, words)) = encode_comp4(a, b) else {
                            return false;
                        };
                        out.push(TAG_RECT_ARR);
                        out.push(kinds);
                        push_words(out, &words);
                        true
                    } else if let (Some(oa), Some(ob)) = (
                        items[0].as_object().filter(|m| m.len() == 1),
                        items[1].as_object().filter(|m| m.len() == 1),
                    ) {
                        let (Some(a), Some(b)) = (
                            oa.get("$vector2").and_then(Value::as_array),
                            ob.get("$vector2").and_then(Value::as_array),
                        ) else {
                            return false;
                        };
                        let Some((kinds, words)) = encode_comp4(a, b) else {
                            return false;
                        };
                        out.push(TAG_RECT_VEC2);
                        out.push(kinds);
                        push_words(out, &words);
                        true
                    } else {
                        false
                    }
                }
                "$faces" => {
                    let Value::Number(n) = val else { return false };
                    if !n.is_u64() {
                        return false;
                    }
                    let Some(b) = n.as_u64().and_then(|u| u8::try_from(u).ok()) else {
                        return false;
                    };
                    out.push(TAG_FACES_U8);
                    out.push(b);
                    true
                }
                "$axes" => {
                    let Value::Number(n) = val else { return false };
                    if !n.is_u64() {
                        return false;
                    }
                    let Some(b) = n.as_u64().and_then(|u| u8::try_from(u).ok()) else {
                        return false;
                    };
                    out.push(TAG_AXES_U8);
                    out.push(b);
                    true
                }
                "$vector2int16" => {
                    let Some(items) = val.as_array() else { return false };
                    let Some([x, y]) = encode_i16_slice::<2>(items) else {
                        return false;
                    };
                    out.push(TAG_VEC2_I16);
                    out.extend_from_slice(&x.to_le_bytes());
                    out.extend_from_slice(&y.to_le_bytes());
                    true
                }
                "$vector3int16" => {
                    let Some(items) = val.as_array() else { return false };
                    let Some([x, y, z]) = encode_i16_slice::<3>(items) else {
                        return false;
                    };
                    out.push(TAG_VEC3_I16);
                    out.extend_from_slice(&x.to_le_bytes());
                    out.extend_from_slice(&y.to_le_bytes());
                    out.extend_from_slice(&z.to_le_bytes());
                    true
                }
                "$region3int16" => {
                    let Some(items) = val.as_array().filter(|a| a.len() == 2) else {
                        return false;
                    };
                    if let (Some(oa), Some(ob)) = (
                        items[0].as_object().filter(|m| m.len() == 1),
                        items[1].as_object().filter(|m| m.len() == 1),
                    ) {
                        let (Some(a), Some(b)) = (
                            oa.get("$vector3int16").and_then(Value::as_array),
                            ob.get("$vector3int16").and_then(Value::as_array),
                        ) else {
                            return false;
                        };
                        let (Some(va), Some(vb)) =
                            (encode_i16_slice::<3>(a), encode_i16_slice::<3>(b))
                        else {
                            return false;
                        };
                        out.push(TAG_REGION3_I16_VEC);
                        for v in va.into_iter().chain(vb) {
                            out.extend_from_slice(&v.to_le_bytes());
                        }
                        true
                    } else if let (Some(a), Some(b)) = (items[0].as_array(), items[1].as_array()) {
                        let (Some(va), Some(vb)) =
                            (encode_i16_slice::<3>(a), encode_i16_slice::<3>(b))
                        else {
                            return false;
                        };
                        out.push(TAG_REGION3_I16_ARR);
                        for v in va.into_iter().chain(vb) {
                            out.extend_from_slice(&v.to_le_bytes());
                        }
                        true
                    } else {
                        false
                    }
                }
                "$ray" => {
                    let Some(items) = val.as_array().filter(|a| a.len() == 2) else {
                        return false;
                    };
                    if let (Some(oa), Some(ob)) = (
                        items[0].as_object().filter(|m| m.len() == 1),
                        items[1].as_object().filter(|m| m.len() == 1),
                    ) {
                        let (Some(a), Some(b)) = (
                            oa.get("$vector3").and_then(Value::as_array),
                            ob.get("$vector3").and_then(Value::as_array),
                        ) else {
                            return false;
                        };
                        if let Some(words) = encode_f32_vec3_pair(a, b) {
                            out.push(TAG_RAY_VEC3_F32);
                            push_words(out, &words);
                            true
                        } else if let (Some((k0, w0)), Some((k1, w1))) =
                            (encode_comp3(a), encode_comp3(b))
                        {
                            out.push(TAG_RAY_VEC3_COMP);
                            out.push(k0);
                            out.push(k1);
                            push_words(out, &w0);
                            push_words(out, &w1);
                            true
                        } else {
                            false
                        }
                    } else if let (Some(a), Some(b)) = (items[0].as_array(), items[1].as_array()) {
                        let (Some((k0, w0)), Some((k1, w1))) = (encode_comp3(a), encode_comp3(b))
                        else {
                            return false;
                        };
                        out.push(TAG_RAY_ARR_COMP);
                        out.push(k0);
                        out.push(k1);
                        push_words(out, &w0);
                        push_words(out, &w1);
                        true
                    } else {
                        false
                    }
                }
                "$region3" => {
                    let Some(items) = val.as_array().filter(|a| a.len() == 2) else {
                        return false;
                    };
                    if let (Some(oa), Some(ob)) = (
                        items[0].as_object().filter(|m| m.len() == 1),
                        items[1].as_object().filter(|m| m.len() == 1),
                    ) {
                        let (Some(a), Some(b)) = (
                            oa.get("$vector3").and_then(Value::as_array),
                            ob.get("$vector3").and_then(Value::as_array),
                        ) else {
                            return false;
                        };
                        if let Some(words) = encode_f32_vec3_pair(a, b) {
                            out.push(TAG_REGION3_VEC3_F32);
                            push_words(out, &words);
                            true
                        } else if let (Some((k0, w0)), Some((k1, w1))) =
                            (encode_comp3(a), encode_comp3(b))
                        {
                            out.push(TAG_REGION3_VEC3_COMP);
                            out.push(k0);
                            out.push(k1);
                            push_words(out, &w0);
                            push_words(out, &w1);
                            true
                        } else {
                            false
                        }
                    } else if let (Some(a), Some(b)) = (items[0].as_array(), items[1].as_array()) {
                        let (Some((k0, w0)), Some((k1, w1))) = (encode_comp3(a), encode_comp3(b))
                        else {
                            return false;
                        };
                        out.push(TAG_REGION3_ARR_COMP);
                        out.push(k0);
                        out.push(k1);
                        push_words(out, &w0);
                        push_words(out, &w1);
                        true
                    } else {
                        false
                    }
                }
                "$unique_id" => {
                    let Some(inner) = val.as_object().filter(|m| m.len() == 3) else {
                        return false;
                    };
                    let Some(idx_n) = inner.get("index").and_then(Value::as_number_ref) else {
                        return false;
                    };
                    let Some(time_n) = inner.get("time").and_then(Value::as_number_ref) else {
                        return false;
                    };
                    let Some(rand_n) = inner.get("random").and_then(Value::as_number_ref) else {
                        return false;
                    };
                    if !idx_n.is_u64() || !time_n.is_u64() || !rand_n.is_u64() {
                        return false;
                    }
                    let Some(index) = idx_n.as_u64().and_then(|u| u32::try_from(u).ok()) else {
                        return false;
                    };
                    let Some(time) = time_n.as_u64().and_then(|u| u32::try_from(u).ok()) else {
                        return false;
                    };
                    let Some(random) = rand_n.as_u64() else {
                        return false;
                    };
                    out.push(TAG_UNIQUE_ID);
                    out.extend_from_slice(&index.to_le_bytes());
                    out.extend_from_slice(&time.to_le_bytes());
                    out.extend_from_slice(&random.to_le_bytes());
                    true
                }
                "$datetime" => {
                    let Value::Number(n) = val else { return false };
                    let ts = if n.is_u64() {
                        n.as_u64().and_then(|u| i64::try_from(u).ok())
                    } else if n.is_i64() {
                        n.as_i64()
                    } else {
                        None
                    };
                    let Some(ts) = ts else { return false };
                    out.push(TAG_DATETIME_I64);
                    out.extend_from_slice(&ts.to_le_bytes());
                    true
                }
                "$number" => {
                    let code = match val.as_str() {
                        Some("nan") => 0u8,
                        Some("inf") => 1u8,
                        Some("-inf") => 2u8,
                        _ => return false,
                    };
                    out.push(TAG_NONFINITE);
                    out.push(code);
                    true
                }
                _ => false,
            }
        }
        2 => {
            let Some(pos) = map.get("position").and_then(Value::as_array) else {
                return false;
            };
            let Some((kinds, words)) = encode_comp3(pos) else {
                return false;
            };
            if let Some(rot_val) = map.get("rotation_id") {
                let Some(rot) = as_u8_posint(rot_val) else {
                    return false;
                };
                out.push(TAG_RAW_CF2_AXIS);
                out.push(kinds);
                push_words(out, &words);
                out.push(rot);
                true
            } else if let Some(rot_val) = map.get("rotation") {
                if let Some(rot) = as_u8_posint(rot_val) {
                    out.push(TAG_OPT_CF_AXIS);
                    out.push(kinds);
                    push_words(out, &words);
                    out.push(rot);
                    true
                } else if let Some(quat) = rot_val.as_str().and_then(decode_lower_hex_6) {
                    out.push(TAG_OPT_CF_QUAT);
                    out.push(kinds);
                    push_words(out, &words);
                    out.extend_from_slice(&quat);
                    true
                } else {
                    false
                }
            } else {
                false
            }
        }
        3 => {
            let Some(pos) = map.get("position").and_then(Value::as_array) else {
                return false;
            };
            let Some(rot) = map.get("rotation_id").and_then(as_u8_posint) else {
                return false;
            };
            let Some(packed_rot) = map.get("packed_rotation") else {
                return false;
            };
            if packed_rot.is_null() {
                if rot == 2 && pos.len() == 3 && pos.iter().all(is_f64_pos_zero) {
                    out.push(TAG_RAW_CF_IDENTITY_ZERO);
                    return true;
                }
                let Some((kinds, words)) = encode_comp3(pos) else {
                    return false;
                };
                out.push(TAG_RAW_CF_AXIS);
                out.push(kinds);
                push_words(out, &words);
                out.push(rot);
                true
            } else if let Some(quat) = packed_rot.as_str().and_then(decode_lower_hex_6) {
                let Some((kinds, words)) = encode_comp3(pos) else {
                    return false;
                };
                out.push(TAG_RAW_CF_QUAT);
                out.push(kinds);
                push_words(out, &words);
                out.push(rot);
                out.extend_from_slice(&quat);
                true
            } else {
                false
            }
        }
        _ => false,
    }
}

fn encode_cframe_inner(cf: &Map<String, Value>, out: &mut Vec<u8>) -> bool {
    let Some(pos) = cf.get("position").and_then(Value::as_array) else {
        return false;
    };
    match cf.len() {
        2 => {
            if let Some(rot) = cf.get("rotation_id").and_then(as_u8_posint) {
                if let Some((kinds, words)) = encode_comp3(pos) {
                    out.push(TAG_CF_ROT_ID);
                    out.push(kinds);
                    push_words(out, &words);
                    out.push(rot);
                    return true;
                }
                if let Some(p64) = encode_f64_slice::<3>(pos) {
                    out.push(TAG_CF_F64_ROT_ID);
                    push_u64s(out, &p64);
                    out.push(rot);
                    return true;
                }
                false
            } else if let Some(rot) = cf.get("rotation").and_then(Value::as_array) {
                if rot.len() != 9 {
                    return false;
                }
                if let Some((pos_kinds, pos_words)) = encode_comp3(pos) {
                    if is_identity_rot_float(rot) {
                        out.push(TAG_CF_MAT_IDENT_FLOAT);
                        out.push(pos_kinds);
                        push_words(out, &pos_words);
                        return true;
                    }
                    if is_identity_rot_int(rot) {
                        out.push(TAG_CF_MAT_IDENT_INT);
                        out.push(pos_kinds);
                        push_words(out, &pos_words);
                        return true;
                    }
                    if let (Some((rk0, rw0)), Some((rk1, rw1)), Some((rk2, rw2))) = (
                        encode_comp3(&rot[0..3]),
                        encode_comp3(&rot[3..6]),
                        encode_comp3(&rot[6..9]),
                    ) {
                        let bits24: u32 = u32::from(pos_kinds)
                            | (u32::from(rk0) << 6)
                            | (u32::from(rk1) << 12)
                            | (u32::from(rk2) << 18);
                        out.push(TAG_CF_MAT_FULL);
                        out.extend_from_slice(&bits24.to_le_bytes()[0..3]);
                        push_words(out, &pos_words);
                        push_words(out, &rw0);
                        push_words(out, &rw1);
                        push_words(out, &rw2);
                        return true;
                    }
                }
                if let Some(p64) = encode_f64_slice::<3>(pos) {
                    if is_identity_rot_float(rot) {
                        out.push(TAG_CF_F64_MAT_IDENT_FLOAT);
                        push_u64s(out, &p64);
                        return true;
                    }
                    if is_identity_rot_int(rot) {
                        out.push(TAG_CF_F64_MAT_IDENT_INT);
                        push_u64s(out, &p64);
                        return true;
                    }
                    if let (Some((rk0, rw0)), Some((rk1, rw1)), Some((rk2, rw2))) = (
                        encode_comp3(&rot[0..3]),
                        encode_comp3(&rot[3..6]),
                        encode_comp3(&rot[6..9]),
                    ) {
                        let bits18: u32 =
                            u32::from(rk0) | (u32::from(rk1) << 6) | (u32::from(rk2) << 12);
                        out.push(TAG_CF_F64_POS_COMP_ROT);
                        out.extend_from_slice(&bits18.to_le_bytes()[0..3]);
                        push_u64s(out, &p64);
                        push_words(out, &rw0);
                        push_words(out, &rw1);
                        push_words(out, &rw2);
                        return true;
                    }
                    if let Some(r64) = encode_f64_slice::<9>(rot) {
                        out.push(TAG_CF_MAT_F64);
                        push_u64s(out, &p64);
                        push_u64s(out, &r64);
                        return true;
                    }
                }
                false
            } else {
                false
            }
        }
        3 => {
            let Some(rot) = cf.get("rotation_id").and_then(as_u8_posint) else {
                return false;
            };
            let Some(packed_rot) = cf.get("packed_rotation") else {
                return false;
            };
            if let Some((kinds, words)) = encode_comp3(pos) {
                if packed_rot.is_null() {
                    out.push(TAG_CF_ROT_ID_NULL);
                    out.push(kinds);
                    push_words(out, &words);
                    out.push(rot);
                    true
                } else if let Some(quat) = packed_rot.as_str().and_then(decode_lower_hex_6) {
                    out.push(TAG_CF_ROT_ID_QUAT);
                    out.push(kinds);
                    push_words(out, &words);
                    out.push(rot);
                    out.extend_from_slice(&quat);
                    true
                } else {
                    false
                }
            } else if let Some(p64) = encode_f64_slice::<3>(pos) {
                if packed_rot.is_null() {
                    out.push(TAG_CF_F64_ROT_ID_NULL);
                    push_u64s(out, &p64);
                    out.push(rot);
                    true
                } else if let Some(quat) = packed_rot.as_str().and_then(decode_lower_hex_6) {
                    out.push(TAG_CF_F64_ROT_ID_QUAT);
                    push_u64s(out, &p64);
                    out.push(rot);
                    out.extend_from_slice(&quat);
                    true
                } else {
                    false
                }
            } else {
                false
            }
        }
        4..=6 => {
            // Normalized identity CFrame produced by runtime_snapshot::normalize_cframe.
            let Some(rot) = cf.get("rotation").and_then(Value::as_array) else {
                return false;
            };
            if !is_identity_rot_float(rot) {
                return false;
            }
            if cf.get("rotation_mapping").and_then(Value::as_str) != Some("native_745_identity") {
                return false;
            }
            let Some(selector) = cf.get("rotation_selector").and_then(as_u8_posint) else {
                return false;
            };
            let has_rot_id = match cf.get("rotation_id") {
                Some(v) if as_u8_posint(v) == Some(selector) => true,
                None => false,
                _ => return false,
            };
            let has_packed_null = match cf.get("packed_rotation") {
                Some(Value::Null) => true,
                None => false,
                _ => return false,
            };
            let expected_keys = 4 + usize::from(has_rot_id) + usize::from(has_packed_null);
            if cf.len() != expected_keys {
                return false;
            }
            let flags = (u8::from(has_rot_id)) | (u8::from(has_packed_null) << 1) | (selector << 2);
            if usize::from(flags >> 2) != usize::from(selector) {
                return false;
            }
            if let Some((kinds, words)) = encode_comp3(pos) {
                out.push(TAG_CF_NORM_IDENT);
                out.push(kinds);
                push_words(out, &words);
                out.push(flags);
                true
            } else if let Some(p64) = encode_f64_slice::<3>(pos) {
                out.push(TAG_CF_F64_NORM_IDENT);
                push_u64s(out, &p64);
                out.push(flags);
                true
            } else {
                false
            }
        }
        _ => false,
    }
}

trait AsNumberRef {
    fn as_number_ref(&self) -> Option<&Number>;
}

impl AsNumberRef for Value {
    #[inline]
    fn as_number_ref(&self) -> Option<&Number> {
        match self {
            Value::Number(n) => Some(n),
            _ => None,
        }
    }
}

#[inline]
fn as_u8_posint(v: &Value) -> Option<u8> {
    let Value::Number(n) = v else { return None };
    if !n.is_u64() {
        return None;
    }
    u8::try_from(n.as_u64()?).ok()
}

fn try_encode_color3_u8(items: &[Value]) -> Option<[u8; 3]> {
    let mut rgb = [0u8; 3];
    for (idx, item) in items.iter().enumerate() {
        let Value::Number(n) = item else { return None };
        if n.is_u64() || n.is_i64() {
            return None;
        }
        let f = n.as_f64()?;
        if !(0.0..=1.0).contains(&f) {
            return None;
        }
        let candidate = (f * 255.0).round() as u8;
        if (f64::from(candidate) / 255.0).to_bits() != f.to_bits() {
            return None;
        }
        rgb[idx] = candidate;
    }
    Some(rgb)
}

fn single_key_obj(key: &str, value: Value) -> Value {
    let mut map = Map::new();
    map.insert(key.to_owned(), value);
    Value::Object(map)
}

fn decode_typed_value(bytes: &[u8]) -> Value {
    match bytes[0] {
        TAG_NULL => Value::Null,
        TAG_FALSE => Value::Bool(false),
        TAG_TRUE => Value::Bool(true),
        TAG_EMPTY_ARRAY => Value::Array(Vec::new()),
        TAG_EMPTY_OBJECT => Value::Object(Map::new()),
        TAG_U64_ZERO => Value::Number(Number::from(0u64)),
        TAG_U64_ONE => Value::Number(Number::from(1u64)),
        TAG_U8 => Value::Number(Number::from(u64::from(bytes[1]))),
        TAG_U16 => Value::Number(Number::from(u64::from(u16::from_le_bytes([
            bytes[1], bytes[2],
        ])))),
        TAG_U32 => Value::Number(Number::from(u64::from(u32::from_le_bytes(
            bytes[1..5].try_into().unwrap(),
        )))),
        TAG_U64 => Value::Number(Number::from(u64::from_le_bytes(
            bytes[1..9].try_into().unwrap(),
        ))),
        TAG_NEG_I8 => Value::Number(Number::from(i64::from(bytes[1] as i8))),
        TAG_NEG_I16 => Value::Number(Number::from(i64::from(i16::from_le_bytes([
            bytes[1], bytes[2],
        ])))),
        TAG_NEG_I32 => Value::Number(Number::from(i64::from(i32::from_le_bytes(
            bytes[1..5].try_into().unwrap(),
        )))),
        TAG_NEG_I64 => Value::Number(Number::from(i64::from_le_bytes(
            bytes[1..9].try_into().unwrap(),
        ))),
        TAG_F64_POS_ZERO => Value::Number(Number::from_f64(0.0).unwrap()),
        TAG_F64_ONE => Value::Number(Number::from_f64(1.0).unwrap()),
        TAG_F32_EXACT => {
            let bits = u32::from_le_bytes(bytes[1..5].try_into().unwrap());
            Value::Number(Number::from_f64(f64::from(f32::from_bits(bits))).unwrap())
        }
        TAG_F64 => {
            let bits = u64::from_le_bytes(bytes[1..9].try_into().unwrap());
            Value::Number(Number::from_f64(f64::from_bits(bits)).unwrap())
        }
        TAG_EMPTY_STR => Value::String(String::new()),
        TAG_COMMON_STR => Value::String(COMMON_STRINGS[usize::from(bytes[1])].to_owned()),
        TAG_RBXASSETID_U64 => {
            let id = u64::from_le_bytes(bytes[1..9].try_into().unwrap());
            Value::String(format!("rbxassetid://{id}"))
        }
        TAG_STR_U8 => {
            let len = usize::from(bytes[1]);
            Value::String(
                std::str::from_utf8(&bytes[2..2 + len])
                    .expect("internally encoded UTF-8")
                    .to_owned(),
            )
        }
        TAG_VEC3_F32_ZERO => {
            let z = Value::Number(Number::from_f64(0.0).unwrap());
            single_key_obj("$vector3", Value::Array(vec![z.clone(), z.clone(), z]))
        }
        TAG_VEC3_COMP => {
            let [x, y, z] = decode_comp3(bytes[1], &bytes[2..14]);
            single_key_obj("$vector3", Value::Array(vec![x, y, z]))
        }
        TAG_VEC3_F64 => single_key_obj("$vector3", Value::Array(decode_f64_vec(&bytes[1..25], 3))),
        TAG_VEC2_F32_ZERO => {
            let z = Value::Number(Number::from_f64(0.0).unwrap());
            single_key_obj("$vector2", Value::Array(vec![z.clone(), z]))
        }
        TAG_VEC2_COMP => {
            let [x, y] = decode_comp2(bytes[1], &bytes[2..10]);
            single_key_obj("$vector2", Value::Array(vec![x, y]))
        }
        TAG_VEC2_F64 => single_key_obj("$vector2", Value::Array(decode_f64_vec(&bytes[1..17], 2))),
        TAG_COLOR3_U8 => {
            let rgb = [bytes[1], bytes[2], bytes[3]].map(|c| {
                Value::Number(Number::from_f64(f64::from(c) / 255.0).unwrap())
            });
            single_key_obj("$color3", Value::Array(rgb.into()))
        }
        TAG_COLOR3_COMP => {
            let [r, g, b] = decode_comp3(bytes[1], &bytes[2..14]);
            single_key_obj("$color3", Value::Array(vec![r, g, b]))
        }
        TAG_COLOR3_F64 => single_key_obj("$color3", Value::Array(decode_f64_vec(&bytes[1..25], 3))),
        TAG_UDIM_COMP => {
            let [s, o] = decode_comp2(bytes[1], &bytes[2..10]);
            single_key_obj("$udim", Value::Array(vec![s, o]))
        }
        TAG_UDIM2_NESTED_ZERO => {
            let zero_f = Value::Number(Number::from_f64(0.0).unwrap());
            let zero_i = Value::Number(Number::from(0u64));
            let u = single_key_obj("$udim", Value::Array(vec![zero_f, zero_i]));
            single_key_obj("$udim2", Value::Array(vec![u.clone(), u]))
        }
        TAG_UDIM2_NESTED => {
            let [sx, ox, sy, oy] = decode_comp4(bytes[1], &bytes[2..18]);
            let ux = single_key_obj("$udim", Value::Array(vec![sx, ox]));
            let uy = single_key_obj("$udim", Value::Array(vec![sy, oy]));
            single_key_obj("$udim2", Value::Array(vec![ux, uy]))
        }
        TAG_UDIM2_FLAT => {
            let [sx, ox, sy, oy] = decode_comp4(bytes[1], &bytes[2..18]);
            single_key_obj("$udim2", Value::Array(vec![sx, ox, sy, oy]))
        }
        TAG_BRICKCOLOR_U16 => {
            let v = u16::from_le_bytes([bytes[1], bytes[2]]);
            single_key_obj("$brickcolor", Value::Number(Number::from(u64::from(v))))
        }
        TAG_BRICKCOLOR_U32 => {
            let v = u32::from_le_bytes(bytes[1..5].try_into().unwrap());
            single_key_obj("$brickcolor", Value::Number(Number::from(u64::from(v))))
        }
        TAG_ENUM_U32 => {
            let v = u32::from_le_bytes(bytes[1..5].try_into().unwrap());
            single_key_obj("$enum", Value::Number(Number::from(u64::from(v))))
        }
        TAG_ENUM_NAMED => {
            let (t, t_len) = decode_inline_str(&bytes[1..]);
            let (name, n_len) = decode_inline_str(&bytes[1 + t_len..]);
            let v_off = 1 + t_len + n_len;
            let v = u32::from_le_bytes(bytes[v_off..v_off + 4].try_into().unwrap());
            let mut inner = Map::new();
            inner.insert("name".to_owned(), Value::String(name.to_owned()));
            inner.insert("type".to_owned(), Value::String(t.to_owned()));
            inner.insert("value".to_owned(), Value::Number(Number::from(u64::from(v))));
            single_key_obj("$enum", Value::Object(inner))
        }
        TAG_REF_S1_U32 => {
            let idx = u32::from_le_bytes(bytes[1..5].try_into().unwrap());
            single_key_obj("$ref", Value::String(format!("1:{idx}")))
        }
        TAG_REF_PAIR_U32 => {
            let scope = u32::from_le_bytes(bytes[1..5].try_into().unwrap());
            let idx = u32::from_le_bytes(bytes[5..9].try_into().unwrap());
            single_key_obj("$ref", Value::String(format!("{scope}:{idx}")))
        }
        TAG_REF_STR => {
            let len = usize::from(bytes[1]);
            let s = std::str::from_utf8(&bytes[2..2 + len]).expect("internally encoded UTF-8");
            single_key_obj("$ref", Value::String(s.to_owned()))
        }
        TAG_RAW_CF_IDENTITY_ZERO => {
            let z = Value::Number(Number::from_f64(0.0).unwrap());
            let mut map = Map::new();
            map.insert("packed_rotation".to_owned(), Value::Null);
            map.insert("position".to_owned(), Value::Array(vec![z.clone(), z.clone(), z]));
            map.insert("rotation_id".to_owned(), Value::Number(Number::from(2u64)));
            Value::Object(map)
        }
        TAG_RAW_CF_AXIS => {
            let [x, y, z] = decode_comp3(bytes[1], &bytes[2..14]);
            let mut map = Map::new();
            map.insert("packed_rotation".to_owned(), Value::Null);
            map.insert("position".to_owned(), Value::Array(vec![x, y, z]));
            map.insert(
                "rotation_id".to_owned(),
                Value::Number(Number::from(u64::from(bytes[14]))),
            );
            Value::Object(map)
        }
        TAG_RAW_CF_QUAT => {
            let [x, y, z] = decode_comp3(bytes[1], &bytes[2..14]);
            let mut map = Map::new();
            map.insert(
                "packed_rotation".to_owned(),
                Value::String(encode_lower_hex(&bytes[15..21])),
            );
            map.insert("position".to_owned(), Value::Array(vec![x, y, z]));
            map.insert(
                "rotation_id".to_owned(),
                Value::Number(Number::from(u64::from(bytes[14]))),
            );
            Value::Object(map)
        }
        TAG_RAW_CF2_AXIS => {
            let [x, y, z] = decode_comp3(bytes[1], &bytes[2..14]);
            let mut map = Map::new();
            map.insert("position".to_owned(), Value::Array(vec![x, y, z]));
            map.insert(
                "rotation_id".to_owned(),
                Value::Number(Number::from(u64::from(bytes[14]))),
            );
            Value::Object(map)
        }
        TAG_OPT_CF_AXIS => {
            let [x, y, z] = decode_comp3(bytes[1], &bytes[2..14]);
            let mut map = Map::new();
            map.insert("position".to_owned(), Value::Array(vec![x, y, z]));
            map.insert(
                "rotation".to_owned(),
                Value::Number(Number::from(u64::from(bytes[14]))),
            );
            Value::Object(map)
        }
        TAG_OPT_CF_QUAT => {
            let [x, y, z] = decode_comp3(bytes[1], &bytes[2..14]);
            let mut map = Map::new();
            map.insert("position".to_owned(), Value::Array(vec![x, y, z]));
            map.insert(
                "rotation".to_owned(),
                Value::String(encode_lower_hex(&bytes[14..20])),
            );
            Value::Object(map)
        }
        TAG_CF_ROT_ID => {
            let [x, y, z] = decode_comp3(bytes[1], &bytes[2..14]);
            let mut inner = Map::new();
            inner.insert("position".to_owned(), Value::Array(vec![x, y, z]));
            inner.insert(
                "rotation_id".to_owned(),
                Value::Number(Number::from(u64::from(bytes[14]))),
            );
            single_key_obj("$cframe", Value::Object(inner))
        }
        TAG_CF_ROT_ID_NULL => {
            let [x, y, z] = decode_comp3(bytes[1], &bytes[2..14]);
            let mut inner = Map::new();
            inner.insert("packed_rotation".to_owned(), Value::Null);
            inner.insert("position".to_owned(), Value::Array(vec![x, y, z]));
            inner.insert(
                "rotation_id".to_owned(),
                Value::Number(Number::from(u64::from(bytes[14]))),
            );
            single_key_obj("$cframe", Value::Object(inner))
        }
        TAG_CF_ROT_ID_QUAT => {
            let [x, y, z] = decode_comp3(bytes[1], &bytes[2..14]);
            let mut inner = Map::new();
            inner.insert(
                "packed_rotation".to_owned(),
                Value::String(encode_lower_hex(&bytes[15..21])),
            );
            inner.insert("position".to_owned(), Value::Array(vec![x, y, z]));
            inner.insert(
                "rotation_id".to_owned(),
                Value::Number(Number::from(u64::from(bytes[14]))),
            );
            single_key_obj("$cframe", Value::Object(inner))
        }
        TAG_CF_NORM_IDENT => {
            let [x, y, z] = decode_comp3(bytes[1], &bytes[2..14]);
            let flags = bytes[14];
            let has_rot_id = (flags & 1) != 0;
            let has_packed_null = (flags & 2) != 0;
            let selector = u64::from(flags >> 2);
            let o = Value::Number(Number::from_f64(1.0).unwrap());
            let zf = Value::Number(Number::from_f64(0.0).unwrap());
            let mut inner = Map::new();
            if has_packed_null {
                inner.insert("packed_rotation".to_owned(), Value::Null);
            }
            inner.insert("position".to_owned(), Value::Array(vec![x, y, z]));
            inner.insert(
                "rotation".to_owned(),
                Value::Array(vec![
                    o.clone(),
                    zf.clone(),
                    zf.clone(),
                    zf.clone(),
                    o.clone(),
                    zf.clone(),
                    zf.clone(),
                    zf,
                    o,
                ]),
            );
            if has_rot_id {
                inner.insert(
                    "rotation_id".to_owned(),
                    Value::Number(Number::from(selector)),
                );
            }
            inner.insert(
                "rotation_mapping".to_owned(),
                Value::String("native_745_identity".to_owned()),
            );
            inner.insert(
                "rotation_selector".to_owned(),
                Value::Number(Number::from(selector)),
            );
            single_key_obj("$cframe", Value::Object(inner))
        }
        TAG_CF_MAT_IDENT_FLOAT => {
            let [x, y, z] = decode_comp3(bytes[1], &bytes[2..14]);
            let o = Value::Number(Number::from_f64(1.0).unwrap());
            let zf = Value::Number(Number::from_f64(0.0).unwrap());
            let mut inner = Map::new();
            inner.insert("position".to_owned(), Value::Array(vec![x, y, z]));
            inner.insert(
                "rotation".to_owned(),
                Value::Array(vec![
                    o.clone(),
                    zf.clone(),
                    zf.clone(),
                    zf.clone(),
                    o.clone(),
                    zf.clone(),
                    zf.clone(),
                    zf,
                    o,
                ]),
            );
            single_key_obj("$cframe", Value::Object(inner))
        }
        TAG_CF_MAT_IDENT_INT => {
            let [x, y, z] = decode_comp3(bytes[1], &bytes[2..14]);
            let o = Value::Number(Number::from(1u64));
            let zi = Value::Number(Number::from(0u64));
            let mut inner = Map::new();
            inner.insert("position".to_owned(), Value::Array(vec![x, y, z]));
            inner.insert(
                "rotation".to_owned(),
                Value::Array(vec![
                    o.clone(),
                    zi.clone(),
                    zi.clone(),
                    zi.clone(),
                    o.clone(),
                    zi.clone(),
                    zi.clone(),
                    zi,
                    o,
                ]),
            );
            single_key_obj("$cframe", Value::Object(inner))
        }
        TAG_CF_MAT_FULL => {
            let bits24 =
                u32::from_le_bytes([bytes[1], bytes[2], bytes[3], 0]);
            let pos = decode_comp3((bits24 & 0x3f) as u8, &bytes[4..16]);
            let r0 = decode_comp3(((bits24 >> 6) & 0x3f) as u8, &bytes[16..28]);
            let r1 = decode_comp3(((bits24 >> 12) & 0x3f) as u8, &bytes[28..40]);
            let r2 = decode_comp3(((bits24 >> 18) & 0x3f) as u8, &bytes[40..52]);
            let mut rot = Vec::with_capacity(9);
            rot.extend(r0);
            rot.extend(r1);
            rot.extend(r2);
            let mut inner = Map::new();
            inner.insert("position".to_owned(), Value::Array(pos.into()));
            inner.insert("rotation".to_owned(), Value::Array(rot));
            single_key_obj("$cframe", Value::Object(inner))
        }
        TAG_CF_MAT_F64 => {
            let pos = decode_f64_vec(&bytes[1..25], 3);
            let rot = decode_f64_vec(&bytes[25..97], 9);
            let mut inner = Map::new();
            inner.insert("position".to_owned(), Value::Array(pos));
            inner.insert("rotation".to_owned(), Value::Array(rot));
            single_key_obj("$cframe", Value::Object(inner))
        }
        TAG_CF_F64_MAT_IDENT_FLOAT => {
            let pos = decode_f64_vec(&bytes[1..25], 3);
            let o = Value::Number(Number::from_f64(1.0).unwrap());
            let zf = Value::Number(Number::from_f64(0.0).unwrap());
            let mut inner = Map::new();
            inner.insert("position".to_owned(), Value::Array(pos));
            inner.insert(
                "rotation".to_owned(),
                Value::Array(vec![
                    o.clone(),
                    zf.clone(),
                    zf.clone(),
                    zf.clone(),
                    o.clone(),
                    zf.clone(),
                    zf.clone(),
                    zf,
                    o,
                ]),
            );
            single_key_obj("$cframe", Value::Object(inner))
        }
        TAG_CF_F64_MAT_IDENT_INT => {
            let pos = decode_f64_vec(&bytes[1..25], 3);
            let o = Value::Number(Number::from(1u64));
            let zi = Value::Number(Number::from(0u64));
            let mut inner = Map::new();
            inner.insert("position".to_owned(), Value::Array(pos));
            inner.insert(
                "rotation".to_owned(),
                Value::Array(vec![
                    o.clone(),
                    zi.clone(),
                    zi.clone(),
                    zi.clone(),
                    o.clone(),
                    zi.clone(),
                    zi.clone(),
                    zi,
                    o,
                ]),
            );
            single_key_obj("$cframe", Value::Object(inner))
        }
        TAG_CF_F64_ROT_ID => {
            let pos = decode_f64_vec(&bytes[1..25], 3);
            let mut inner = Map::new();
            inner.insert("position".to_owned(), Value::Array(pos));
            inner.insert(
                "rotation_id".to_owned(),
                Value::Number(Number::from(u64::from(bytes[25]))),
            );
            single_key_obj("$cframe", Value::Object(inner))
        }
        TAG_CF_F64_ROT_ID_NULL => {
            let pos = decode_f64_vec(&bytes[1..25], 3);
            let mut inner = Map::new();
            inner.insert("packed_rotation".to_owned(), Value::Null);
            inner.insert("position".to_owned(), Value::Array(pos));
            inner.insert(
                "rotation_id".to_owned(),
                Value::Number(Number::from(u64::from(bytes[25]))),
            );
            single_key_obj("$cframe", Value::Object(inner))
        }
        TAG_CF_F64_ROT_ID_QUAT => {
            let pos = decode_f64_vec(&bytes[1..25], 3);
            let mut inner = Map::new();
            inner.insert(
                "packed_rotation".to_owned(),
                Value::String(encode_lower_hex(&bytes[26..32])),
            );
            inner.insert("position".to_owned(), Value::Array(pos));
            inner.insert(
                "rotation_id".to_owned(),
                Value::Number(Number::from(u64::from(bytes[25]))),
            );
            single_key_obj("$cframe", Value::Object(inner))
        }
        TAG_CF_F64_NORM_IDENT => {
            let pos = decode_f64_vec(&bytes[1..25], 3);
            let flags = bytes[25];
            let has_rot_id = (flags & 1) != 0;
            let has_packed_null = (flags & 2) != 0;
            let selector = u64::from(flags >> 2);
            let o = Value::Number(Number::from_f64(1.0).unwrap());
            let zf = Value::Number(Number::from_f64(0.0).unwrap());
            let mut inner = Map::new();
            if has_packed_null {
                inner.insert("packed_rotation".to_owned(), Value::Null);
            }
            inner.insert("position".to_owned(), Value::Array(pos));
            inner.insert(
                "rotation".to_owned(),
                Value::Array(vec![
                    o.clone(),
                    zf.clone(),
                    zf.clone(),
                    zf.clone(),
                    o.clone(),
                    zf.clone(),
                    zf.clone(),
                    zf,
                    o,
                ]),
            );
            if has_rot_id {
                inner.insert(
                    "rotation_id".to_owned(),
                    Value::Number(Number::from(selector)),
                );
            }
            inner.insert(
                "rotation_mapping".to_owned(),
                Value::String("native_745_identity".to_owned()),
            );
            inner.insert(
                "rotation_selector".to_owned(),
                Value::Number(Number::from(selector)),
            );
            single_key_obj("$cframe", Value::Object(inner))
        }
        TAG_CF_F64_POS_COMP_ROT => {
            let bits18 = u32::from_le_bytes([bytes[1], bytes[2], bytes[3], 0]);
            let pos = decode_f64_vec(&bytes[4..28], 3);
            let r0 = decode_comp3((bits18 & 0x3f) as u8, &bytes[28..40]);
            let r1 = decode_comp3(((bits18 >> 6) & 0x3f) as u8, &bytes[40..52]);
            let r2 = decode_comp3(((bits18 >> 12) & 0x3f) as u8, &bytes[52..64]);
            let mut rot = Vec::with_capacity(9);
            rot.extend(r0);
            rot.extend(r1);
            rot.extend(r2);
            let mut inner = Map::new();
            inner.insert("position".to_owned(), Value::Array(pos));
            inner.insert("rotation".to_owned(), Value::Array(rot));
            single_key_obj("$cframe", Value::Object(inner))
        }
        TAG_BYTES_HEX_EMPTY => single_key_obj("$bytes_hex", Value::String(String::new())),
        TAG_BYTES_HEX_SMALL => {
            let len = usize::from(bytes[1]);
            single_key_obj(
                "$bytes_hex",
                Value::String(encode_lower_hex(&bytes[2..2 + len])),
            )
        }
        TAG_NUMBER_RANGE => {
            let [min, max] = decode_comp2(bytes[1], &bytes[2..10]);
            single_key_obj("$number_range", Value::Array(vec![min, max]))
        }
        TAG_RECT_ARR => {
            let [x0, y0, x1, y1] = decode_comp4(bytes[1], &bytes[2..18]);
            single_key_obj(
                "$rect",
                Value::Array(vec![Value::Array(vec![x0, y0]), Value::Array(vec![x1, y1])]),
            )
        }
        TAG_RECT_VEC2 => {
            let [x0, y0, x1, y1] = decode_comp4(bytes[1], &bytes[2..18]);
            let p0 = single_key_obj("$vector2", Value::Array(vec![x0, y0]));
            let p1 = single_key_obj("$vector2", Value::Array(vec![x1, y1]));
            single_key_obj("$rect", Value::Array(vec![p0, p1]))
        }
        TAG_FACES_U8 => single_key_obj(
            "$faces",
            Value::Number(Number::from(u64::from(bytes[1]))),
        ),
        TAG_AXES_U8 => single_key_obj(
            "$axes",
            Value::Number(Number::from(u64::from(bytes[1]))),
        ),
        TAG_VEC2_I16 => single_key_obj("$vector2int16", Value::Array(decode_i16_vec(&bytes[1..5], 2))),
        TAG_VEC3_I16 => single_key_obj("$vector3int16", Value::Array(decode_i16_vec(&bytes[1..7], 3))),
        TAG_REGION3_I16_VEC => {
            let min = single_key_obj("$vector3int16", Value::Array(decode_i16_vec(&bytes[1..7], 3)));
            let max = single_key_obj(
                "$vector3int16",
                Value::Array(decode_i16_vec(&bytes[7..13], 3)),
            );
            single_key_obj("$region3int16", Value::Array(vec![min, max]))
        }
        TAG_REGION3_I16_ARR => {
            let min = Value::Array(decode_i16_vec(&bytes[1..7], 3));
            let max = Value::Array(decode_i16_vec(&bytes[7..13], 3));
            single_key_obj("$region3int16", Value::Array(vec![min, max]))
        }
        TAG_RAY_VEC3_F32 => {
            let (o, d) = decode_f32_vec3_pair(&bytes[1..25]);
            let origin = single_key_obj("$vector3", Value::Array(o.into()));
            let dir = single_key_obj("$vector3", Value::Array(d.into()));
            single_key_obj("$ray", Value::Array(vec![origin, dir]))
        }
        TAG_RAY_VEC3_COMP => {
            let o = decode_comp3(bytes[1], &bytes[3..15]);
            let d = decode_comp3(bytes[2], &bytes[15..27]);
            let origin = single_key_obj("$vector3", Value::Array(o.into()));
            let dir = single_key_obj("$vector3", Value::Array(d.into()));
            single_key_obj("$ray", Value::Array(vec![origin, dir]))
        }
        TAG_RAY_ARR_COMP => {
            let o = decode_comp3(bytes[1], &bytes[3..15]);
            let d = decode_comp3(bytes[2], &bytes[15..27]);
            single_key_obj("$ray", Value::Array(vec![Value::Array(o.into()), Value::Array(d.into())]))
        }
        TAG_REGION3_VEC3_F32 => {
            let (lo, hi) = decode_f32_vec3_pair(&bytes[1..25]);
            let min = single_key_obj("$vector3", Value::Array(lo.into()));
            let max = single_key_obj("$vector3", Value::Array(hi.into()));
            single_key_obj("$region3", Value::Array(vec![min, max]))
        }
        TAG_REGION3_VEC3_COMP => {
            let lo = decode_comp3(bytes[1], &bytes[3..15]);
            let hi = decode_comp3(bytes[2], &bytes[15..27]);
            let min = single_key_obj("$vector3", Value::Array(lo.into()));
            let max = single_key_obj("$vector3", Value::Array(hi.into()));
            single_key_obj("$region3", Value::Array(vec![min, max]))
        }
        TAG_REGION3_ARR_COMP => {
            let lo = decode_comp3(bytes[1], &bytes[3..15]);
            let hi = decode_comp3(bytes[2], &bytes[15..27]);
            single_key_obj(
                "$region3",
                Value::Array(vec![Value::Array(lo.into()), Value::Array(hi.into())]),
            )
        }
        TAG_UNIQUE_ID => {
            let index = u32::from_le_bytes(bytes[1..5].try_into().unwrap());
            let time = u32::from_le_bytes(bytes[5..9].try_into().unwrap());
            let random = u64::from_le_bytes(bytes[9..17].try_into().unwrap());
            let mut inner = Map::new();
            inner.insert("index".to_owned(), Value::Number(Number::from(u64::from(index))));
            inner.insert("random".to_owned(), Value::Number(Number::from(random)));
            inner.insert("time".to_owned(), Value::Number(Number::from(u64::from(time))));
            single_key_obj("$unique_id", Value::Object(inner))
        }
        TAG_DATETIME_I64 => {
            let ts = i64::from_le_bytes(bytes[1..9].try_into().unwrap());
            single_key_obj("$datetime", Value::Number(Number::from(ts)))
        }
        TAG_NONFINITE => {
            let text = match bytes[1] {
                0 => "nan",
                1 => "inf",
                _ => "-inf",
            };
            single_key_obj("$number", Value::String(text.to_owned()))
        }
        TAG_FLAT_META_MAP => {
            let count = usize::from(bytes[3]);
            let mut pos = 4usize;
            let mut out = Map::new();
            for _ in 0..count {
                let (k, k_len) = decode_inline_str(&bytes[pos..]);
                pos += k_len;
                let (v, v_len) = decode_flat_meta_val(&bytes[pos..]);
                pos += v_len;
                out.insert(k.to_owned(), v);
            }
            Value::Object(out)
        }
        other => unreachable!("unknown compact property tag {other:#x}"),
    }
}

const IDENTITY_ROT_F64: [f64; 9] = [1.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 1.0];

#[inline]
fn decode_typed_bool(bytes: &[u8]) -> Option<bool> {
    match bytes[0] {
        TAG_FALSE => Some(false),
        TAG_TRUE => Some(true),
        _ => None,
    }
}

#[inline]
fn decode_typed_i64(bytes: &[u8]) -> Option<i64> {
    match bytes[0] {
        TAG_U64_ZERO => Some(0),
        TAG_U64_ONE => Some(1),
        TAG_U8 => Some(i64::from(bytes[1])),
        TAG_U16 => Some(i64::from(u16::from_le_bytes([bytes[1], bytes[2]]))),
        TAG_U32 => Some(i64::from(u32::from_le_bytes(
            bytes[1..5].try_into().unwrap(),
        ))),
        TAG_U64 => i64::try_from(u64::from_le_bytes(bytes[1..9].try_into().unwrap())).ok(),
        TAG_NEG_I8 => Some(i64::from(bytes[1] as i8)),
        TAG_NEG_I16 => Some(i64::from(i16::from_le_bytes([bytes[1], bytes[2]]))),
        TAG_NEG_I32 => Some(i64::from(i32::from_le_bytes(
            bytes[1..5].try_into().unwrap(),
        ))),
        TAG_NEG_I64 => Some(i64::from_le_bytes(bytes[1..9].try_into().unwrap())),
        _ => None,
    }
}

#[inline]
fn decode_typed_f64(bytes: &[u8]) -> Option<f64> {
    match bytes[0] {
        TAG_U64_ZERO | TAG_F64_POS_ZERO => Some(0.0),
        TAG_U64_ONE | TAG_F64_ONE => Some(1.0),
        TAG_U8 => Some(f64::from(bytes[1])),
        TAG_U16 => Some(f64::from(u16::from_le_bytes([bytes[1], bytes[2]]))),
        TAG_U32 => Some(f64::from(u32::from_le_bytes(
            bytes[1..5].try_into().unwrap(),
        ))),
        TAG_U64 => Some(u64::from_le_bytes(bytes[1..9].try_into().unwrap()) as f64),
        TAG_NEG_I8 => Some(f64::from(bytes[1] as i8)),
        TAG_NEG_I16 => Some(f64::from(i16::from_le_bytes([bytes[1], bytes[2]]))),
        TAG_NEG_I32 => Some(f64::from(i32::from_le_bytes(
            bytes[1..5].try_into().unwrap(),
        ))),
        TAG_NEG_I64 => Some(i64::from_le_bytes(bytes[1..9].try_into().unwrap()) as f64),
        TAG_F32_EXACT => {
            let bits = u32::from_le_bytes(bytes[1..5].try_into().unwrap());
            Some(f64::from(f32::from_bits(bits)))
        }
        TAG_F64 => {
            let bits = u64::from_le_bytes(bytes[1..9].try_into().unwrap());
            Some(f64::from_bits(bits))
        }
        _ => None,
    }
}

#[inline]
fn decode_typed_str(bytes: &[u8]) -> Option<&str> {
    match bytes[0] {
        TAG_EMPTY_STR => Some(""),
        TAG_COMMON_STR => Some(COMMON_STRINGS[usize::from(bytes[1])]),
        TAG_STR_U8 => {
            let len = usize::from(bytes[1]);
            Some(std::str::from_utf8(&bytes[2..2 + len]).expect("internally encoded UTF-8"))
        }
        _ => None,
    }
}

#[inline]
fn decode_typed_cow_str(bytes: &[u8]) -> Option<Cow<'_, str>> {
    if let Some(borrowed) = decode_typed_str(bytes) {
        return Some(Cow::Borrowed(borrowed));
    }
    if bytes[0] == TAG_RBXASSETID_U64 {
        let id = u64::from_le_bytes(bytes[1..9].try_into().unwrap());
        return Some(Cow::Owned(format!("rbxassetid://{id}")));
    }
    None
}

#[inline]
fn decode_typed_vec2(bytes: &[u8]) -> Option<[f64; 2]> {
    match bytes[0] {
        TAG_VEC2_F32_ZERO => Some([0.0, 0.0]),
        TAG_VEC2_COMP => Some(decode_comp2_f64(bytes[1], &bytes[2..10])),
        TAG_VEC2_F64 => Some(decode_f64_2(&bytes[1..17])),
        _ => None,
    }
}

#[inline]
fn decode_typed_vec3(bytes: &[u8]) -> Option<[f64; 3]> {
    match bytes[0] {
        TAG_VEC3_F32_ZERO => Some([0.0, 0.0, 0.0]),
        TAG_VEC3_COMP => Some(decode_comp3_f64(bytes[1], &bytes[2..14])),
        TAG_VEC3_F64 => Some(decode_f64_3(&bytes[1..25])),
        _ => None,
    }
}

#[inline]
fn decode_typed_color3(bytes: &[u8]) -> Option<[f64; 3]> {
    match bytes[0] {
        TAG_COLOR3_U8 => Some([
            f64::from(bytes[1]) / 255.0,
            f64::from(bytes[2]) / 255.0,
            f64::from(bytes[3]) / 255.0,
        ]),
        TAG_COLOR3_COMP => Some(decode_comp3_f64(bytes[1], &bytes[2..14])),
        TAG_COLOR3_F64 => Some(decode_f64_3(&bytes[1..25])),
        _ => None,
    }
}

#[inline]
fn decode_typed_cframe(bytes: &[u8]) -> Option<([f64; 3], Option<[f64; 9]>)> {
    match bytes[0] {
        TAG_RAW_CF_IDENTITY_ZERO => Some(([0.0, 0.0, 0.0], None)),
        TAG_RAW_CF_AXIS
        | TAG_RAW_CF_QUAT
        | TAG_RAW_CF2_AXIS
        | TAG_OPT_CF_AXIS
        | TAG_OPT_CF_QUAT
        | TAG_CF_ROT_ID
        | TAG_CF_ROT_ID_NULL
        | TAG_CF_ROT_ID_QUAT => Some((decode_comp3_f64(bytes[1], &bytes[2..14]), None)),
        TAG_CF_F64_ROT_ID | TAG_CF_F64_ROT_ID_NULL | TAG_CF_F64_ROT_ID_QUAT => {
            Some((decode_f64_3(&bytes[1..25]), None))
        }
        TAG_CF_NORM_IDENT | TAG_CF_MAT_IDENT_FLOAT | TAG_CF_MAT_IDENT_INT => {
            Some((decode_comp3_f64(bytes[1], &bytes[2..14]), Some(IDENTITY_ROT_F64)))
        }
        TAG_CF_F64_NORM_IDENT | TAG_CF_F64_MAT_IDENT_FLOAT | TAG_CF_F64_MAT_IDENT_INT => {
            Some((decode_f64_3(&bytes[1..25]), Some(IDENTITY_ROT_F64)))
        }
        TAG_CF_MAT_FULL => {
            let bits24 = u32::from_le_bytes([bytes[1], bytes[2], bytes[3], 0]);
            let pos = decode_comp3_f64((bits24 & 0x3f) as u8, &bytes[4..16]);
            let r0 = decode_comp3_f64(((bits24 >> 6) & 0x3f) as u8, &bytes[16..28]);
            let r1 = decode_comp3_f64(((bits24 >> 12) & 0x3f) as u8, &bytes[28..40]);
            let r2 = decode_comp3_f64(((bits24 >> 18) & 0x3f) as u8, &bytes[40..52]);
            Some((
                pos,
                Some([
                    r0[0], r0[1], r0[2], r1[0], r1[1], r1[2], r2[0], r2[1], r2[2],
                ]),
            ))
        }
        TAG_CF_F64_POS_COMP_ROT => {
            let bits18 = u32::from_le_bytes([bytes[1], bytes[2], bytes[3], 0]);
            let pos = decode_f64_3(&bytes[4..28]);
            let r0 = decode_comp3_f64((bits18 & 0x3f) as u8, &bytes[28..40]);
            let r1 = decode_comp3_f64(((bits18 >> 6) & 0x3f) as u8, &bytes[40..52]);
            let r2 = decode_comp3_f64(((bits18 >> 12) & 0x3f) as u8, &bytes[52..64]);
            Some((
                pos,
                Some([
                    r0[0], r0[1], r0[2], r1[0], r1[1], r1[2], r2[0], r2[1], r2[2],
                ]),
            ))
        }
        TAG_CF_MAT_F64 => Some((decode_f64_3(&bytes[1..25]), Some(decode_f64_9(&bytes[25..97])))),
        _ => None,
    }
}

fn json_vec2(value: &Value) -> Option<[f64; 2]> {
    let obj = value.as_object().filter(|m| m.len() == 1)?;
    let arr = obj.get("$vector2")?.as_array().filter(|a| a.len() == 2)?;
    let x = arr[0].as_f64()?;
    let y = arr[1].as_f64()?;
    (x.is_finite() && y.is_finite()).then_some([x, y])
}

fn json_vec3(value: &Value) -> Option<[f64; 3]> {
    let obj = value.as_object().filter(|m| m.len() == 1)?;
    let arr = obj.get("$vector3")?.as_array().filter(|a| a.len() == 3)?;
    let x = arr[0].as_f64()?;
    let y = arr[1].as_f64()?;
    let z = arr[2].as_f64()?;
    (x.is_finite() && y.is_finite() && z.is_finite()).then_some([x, y, z])
}

fn json_color3(value: &Value) -> Option<[f64; 3]> {
    let obj = value.as_object().filter(|m| m.len() == 1)?;
    let arr = obj.get("$color3")?.as_array().filter(|a| a.len() == 3)?;
    let r = arr[0].as_f64()?;
    let g = arr[1].as_f64()?;
    let b = arr[2].as_f64()?;
    (r.is_finite() && g.is_finite() && b.is_finite()).then_some([r, g, b])
}

fn json_cframe(value: &Value) -> Option<([f64; 3], Option<[f64; 9]>)> {
    let outer = value.as_object()?;
    let frame = if let Some(inner) = outer.get("$cframe") {
        if outer.len() != 1 {
            return None;
        }
        inner.as_object()?
    } else {
        outer
    };
    let pos_arr = frame.get("position")?.as_array().filter(|a| a.len() == 3)?;
    let x = pos_arr[0].as_f64().filter(|n| n.is_finite())?;
    let y = pos_arr[1].as_f64().filter(|n| n.is_finite())?;
    let z = pos_arr[2].as_f64().filter(|n| n.is_finite())?;
    let rot = match frame.get("rotation") {
        Some(Value::Array(rot_arr)) => {
            if rot_arr.len() != 9 {
                return None;
            }
            let mut mat = [0.0; 9];
            for (dst, item) in mat.iter_mut().zip(rot_arr) {
                *dst = item.as_f64().filter(|n| n.is_finite())?;
            }
            Some(mat)
        }
        _ => None,
    };
    Some(([x, y, z], rot))
}

pub(crate) type SharedPayloadResolver<'a> = dyn Fn(&[u8]) -> Option<Arc<SharedPayload>> + 'a;

/// One received create can be packed before the rest of its packet is decoded.
/// The journal retains this immutable backing until an eager reader asks for JSON.
#[derive(Clone, Debug)]
pub(crate) struct CompactCreatedProperties {
    pub(crate) action_index: usize,
    pub(crate) properties: Arc<PackedProperties>,
    pub(crate) eager_bytes: usize,
}

#[derive(Clone, Debug)]
pub(crate) struct CompactSharedProperty {
    pub(crate) action_index: usize,
    pub(crate) property: String,
    pub(crate) payload: Arc<SharedPayload>,
    pub(crate) force_bytes: bool,
}

#[derive(Clone, Debug)]
pub(crate) struct SharedPropertyValue {
    pub(crate) key: Arc<str>,
    pub(crate) payload: Arc<SharedPayload>,
    pub(crate) force_bytes: bool,
}

// Mutually exclusive backing kinds share one tag instead of independent
// optional pointers and flags in every node's property block.
#[derive(Clone, Debug)]
enum ValueStorage {
    Raw(StoredBytes),
    Compressed(StoredBytes),
    SharedText(Arc<SharedPayload>),
    SharedHex(Arc<SharedPayload>),
}

#[derive(Clone, Debug)]
struct PackedValue {
    storage: ValueStorage,
    expanded: usize,
}

impl PackedValue {
    fn new(raw: Vec<u8>) -> Self {
        let expanded = raw.len();
        let packed = if expanded >= 64 {
            compress_bytes(&raw)
        } else {
            None
        };
        let storage = if let Some(bytes) = packed.filter(|v| v.len() + 16 < expanded) {
            ValueStorage::Compressed(StoredBytes::new(bytes))
        } else {
            ValueStorage::Raw(StoredBytes::new(raw))
        };
        Self { storage, expanded }
    }
    fn from_shared_hex(payload: Arc<SharedPayload>) -> Self {
        Self {
            expanded: 17usize.saturating_add(payload.len().saturating_mul(2)),
            storage: ValueStorage::SharedHex(payload),
        }
    }
    fn from_shared_payload(payload: Arc<SharedPayload>, is_text: bool, expanded: usize) -> Self {
        Self {
            expanded,
            storage: if is_text {
                ValueStorage::SharedText(payload)
            } else {
                ValueStorage::SharedHex(payload)
            },
        }
    }
    fn from_shared_text(payload: Arc<SharedPayload>, expanded: usize) -> Self {
        Self {
            expanded,
            storage: ValueStorage::SharedText(payload),
        }
    }
    fn bytes(&self) -> Option<&StoredBytes> {
        match &self.storage {
            ValueStorage::Raw(v) | ValueStorage::Compressed(v) => Some(v),
            _ => None,
        }
    }
    fn shared_payload(&self) -> Option<&Arc<SharedPayload>> {
        match &self.storage {
            ValueStorage::SharedText(v) | ValueStorage::SharedHex(v) => Some(v),
            _ => None,
        }
    }
    fn raw(&self) -> std::borrow::Cow<'_, [u8]> {
        match &self.storage {
            ValueStorage::Raw(bytes) => bytes.read(),
            ValueStorage::Compressed(bytes) => decompress_bytes(&bytes.read(), self.expanded).into(),
            ValueStorage::SharedText(_) | ValueStorage::SharedHex(_) => {
                serde_json::to_vec(&self.value())
                    .expect("shared binary property JSON serializes")
                    .into()
            }
        }
    }
    fn value(&self) -> Value {
        if let Some(payload) = self.shared_payload() {
            let raw = payload.raw();
            if matches!(self.storage, ValueStorage::SharedText(_)) {
                return Value::String(
                    std::str::from_utf8(&raw)
                        .expect("shared text payload was matched to valid UTF-8")
                        .to_owned(),
                );
            }
            return serde_json::json!({"$bytes_hex": encode_lower_hex(&raw)});
        }
        serde_json::from_slice(&self.raw()).expect("internally encoded property value")
    }
    fn intern(raw: Vec<u8>) -> Arc<Self> {
        let mut hasher = DefaultHasher::new();
        raw.hash(&mut hasher);
        let hash = hasher.finish();
        LARGE_VALUES.with(|cell| {
            let mut cache = cell.borrow_mut();
            if cache.len() >= 16384 {
                cache.retain(|_, v| {
                    v.retain(|w| w.strong_count() > 0);
                    !v.is_empty()
                });
                if cache.capacity() >= 64 && cache.capacity() > cache.len().saturating_mul(4) {
                    let target = cache.len().saturating_mul(2);
                    cache.shrink_to(target);
                }
            }
            if let Some(bucket) = cache.get_mut(&hash) {
                bucket.retain(|w| w.strong_count() > 0);
                for item in bucket.iter().filter_map(Weak::upgrade) {
                    if item.shared_payload().is_none() && item.raw().as_ref() == raw {
                        return item;
                    }
                }
            }
            let result = Arc::new(Self::new(raw));
            if cache.len() < 16384 {
                let bucket = cache.entry(hash).or_default();
                if bucket.len() < 8 {
                    bucket.push(Arc::downgrade(&result));
                }
            }
            result
        })
    }
}

fn select_packed_path(value: &PackedValue, path: &[&str]) -> Option<Value> {
    if let ValueStorage::Compressed(bytes) = &value.storage {
        let decoded = DECODED_PATH_CACHE.with(|cache| {
            cache
                .borrow_mut()
                .get_or_decode(bytes.read(), value.expanded)
        });
        select_path(&decoded, path)
    } else {
        select_path(&value.raw(), path)
    }
}

fn packed_value(value: &PackedValue) -> Value {
    if let ValueStorage::Compressed(bytes) = &value.storage {
        let decoded = DECODED_PATH_CACHE.with(|cache| {
            cache
                .borrow_mut()
                .get_or_decode(bytes.read(), value.expanded)
        });
        serde_json::from_slice(&decoded).expect("internally encoded property value")
    } else {
        value.value()
    }
}

/// Match a JSON object key without allocating a `String` for every skipped
/// entry. The comparison happens while serde's escaped-key scratch is valid.
struct KeyMatches<'a>(&'a str);

impl<'de> DeserializeSeed<'de> for KeyMatches<'_> {
    type Value = bool;

    fn deserialize<D: serde::Deserializer<'de>>(self, deserializer: D) -> Result<bool, D::Error> {
        struct MatchVisitor<'a>(&'a str);
        impl<'de> Visitor<'de> for MatchVisitor<'_> {
            type Value = bool;
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a JSON object key")
            }
            fn visit_str<E: serde::de::Error>(self, value: &str) -> Result<bool, E> {
                Ok(value == self.0)
            }
            fn visit_borrowed_str<E: serde::de::Error>(self, value: &'de str) -> Result<bool, E> {
                Ok(value == self.0)
            }
            fn visit_string<E: serde::de::Error>(self, value: String) -> Result<bool, E> {
                Ok(value == self.0)
            }
        }
        deserializer.deserialize_str(MatchVisitor(self.0))
    }
}

/// Select a nested object path while deserializing only the selected value.
/// All unrelated values are consumed as `IgnoredAny`, so the complete JSON
/// input is still validated without building their `Value` trees.
struct SelectPath<'a>(&'a [&'a str]);

impl<'de> DeserializeSeed<'de> for SelectPath<'_> {
    type Value = Option<Value>;

    fn deserialize<D: serde::Deserializer<'de>>(
        self,
        deserializer: D,
    ) -> Result<Self::Value, D::Error> {
        deserializer.deserialize_any(SelectVisitor(self.0))
    }
}

struct SelectVisitor<'a>(&'a [&'a str]);

impl<'de> Visitor<'de> for SelectVisitor<'_> {
    type Value = Option<Value>;

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("a JSON object")
    }

    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
        let Some((segment, rest)) = self.0.split_first() else {
            while map.next_entry::<IgnoredAny, IgnoredAny>()?.is_some() {}
            return Ok(None);
        };
        let mut selected = None;
        while let Some(matches) = map.next_key_seed(KeyMatches(segment))? {
            if matches && selected.is_none() {
                selected = if rest.is_empty() {
                    Some(Some(map.next_value::<Value>()?))
                } else {
                    Some(map.next_value_seed(SelectPath(rest))?)
                };
            } else {
                let _: IgnoredAny = map.next_value()?;
            }
        }
        Ok(selected.flatten())
    }

    fn visit_seq<A: serde::de::SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
        while seq.next_element::<IgnoredAny>()?.is_some() {}
        Ok(None)
    }
    fn visit_bool<E: serde::de::Error>(self, _: bool) -> Result<Self::Value, E> {
        Ok(None)
    }
    fn visit_i64<E: serde::de::Error>(self, _: i64) -> Result<Self::Value, E> {
        Ok(None)
    }
    fn visit_i128<E: serde::de::Error>(self, _: i128) -> Result<Self::Value, E> {
        Ok(None)
    }
    fn visit_u64<E: serde::de::Error>(self, _: u64) -> Result<Self::Value, E> {
        Ok(None)
    }
    fn visit_u128<E: serde::de::Error>(self, _: u128) -> Result<Self::Value, E> {
        Ok(None)
    }
    fn visit_f64<E: serde::de::Error>(self, _: f64) -> Result<Self::Value, E> {
        Ok(None)
    }
    fn visit_str<E: serde::de::Error>(self, _: &str) -> Result<Self::Value, E> {
        Ok(None)
    }
    fn visit_borrowed_str<E: serde::de::Error>(self, _: &'de str) -> Result<Self::Value, E> {
        Ok(None)
    }
    fn visit_string<E: serde::de::Error>(self, _: String) -> Result<Self::Value, E> {
        Ok(None)
    }
    fn visit_none<E: serde::de::Error>(self) -> Result<Self::Value, E> {
        Ok(None)
    }
    fn visit_unit<E: serde::de::Error>(self) -> Result<Self::Value, E> {
        Ok(None)
    }
}

fn select_path(bytes: &[u8], path: &[&str]) -> Option<Value> {
    let mut deserializer = serde_json::Deserializer::from_slice(bytes);
    let selected = SelectPath(path)
        .deserialize(&mut deserializer)
        .expect("internally encoded property JSON");
    deserializer
        .end()
        .expect("complete internally encoded property JSON");
    selected
}

fn check(value: &Value, depth: usize) -> Result<(), String> {
    if depth > 96 {
        return Err("property nesting exceeds storage limit".into());
    }
    match value {
        Value::Array(items) => {
            for item in items {
                check(item, depth + 1)?;
            }
        }
        Value::Object(items) => {
            for item in items.values() {
                check(item, depth + 1)?;
            }
        }
        _ => (),
    }
    Ok(())
}

fn large(value: &Value) -> bool {
    value.as_str().is_some_and(|v| v.len() >= 256)
        || value.as_object().is_some_and(|v| {
            v.values()
                .any(|v| v.as_str().is_some_and(|v| v.len() >= 256))
        })
}

fn canonical_hex_bytes_map(object: &Map<String, Value>) -> Option<Vec<u8>> {
    if object.len() != 1 {
        return None;
    }
    let text = object.get("$bytes_hex")?.as_str()?;
    if text.len() % 2 != 0 {
        return None;
    }
    let mut bytes = Vec::with_capacity(text.len() / 2);
    for pair in text.as_bytes().chunks_exact(2) {
        let digit = |value: u8| match value {
            b'0'..=b'9' => Some(value - b'0'),
            b'a'..=b'f' => Some(value - b'a' + 10),
            _ => None,
        };
        let high = digit(pair[0])?;
        let low = digit(pair[1])?;
        bytes.push((high << 4) | low);
    }
    Some(bytes)
}

fn canonical_hex_bytes(value: &Value) -> Option<Vec<u8>> {
    canonical_hex_bytes_map(value.as_object()?)
}

struct CountingWriter {
    written: usize,
}

impl io::Write for CountingWriter {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.written = self
            .written
            .checked_add(bytes.len())
            .ok_or_else(|| io::Error::new(io::ErrorKind::Other, "JSON byte count overflow"))?;
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

fn json_encoded_len(value: &Value) -> Result<usize, String> {
    let mut writer = CountingWriter { written: 0 };
    serde_json::to_writer(&mut writer, value).map_err(|_| "property serialization failed")?;
    Ok(writer.written)
}

fn shared_property_value(
    payload: Arc<SharedPayload>,
    force_bytes: bool,
) -> Result<(Option<Arc<PackedValue>>, Option<Value>), String> {
    if force_bytes && payload.len().saturating_mul(2) >= 256 {
        // Pending shared references are always exposed as hex bytes. Their
        // logical length is enough for the threshold and encoded-size fields;
        // avoid inflating compressed payloads during staged world apply.
        return Ok((Some(Arc::new(PackedValue::from_shared_hex(payload))), None));
    }

    let raw = payload.raw();
    let text = if force_bytes {
        None
    } else {
        std::str::from_utf8(raw.as_ref()).ok()
    };
    let is_large = text.map_or_else(
        || raw.len().saturating_mul(2) >= 256,
        |value| value.len() >= 256,
    );
    if !is_large {
        let value = if let Some(text) = text {
            Value::String(text.to_owned())
        } else {
            serde_json::json!({"$bytes_hex": encode_lower_hex(&raw)})
        };
        return Ok((None, Some(value)));
    }

    let expanded = if let Some(text) = text {
        let mut writer = CountingWriter { written: 0 };
        serde_json::to_writer(&mut writer, text).map_err(|_| "property serialization failed")?;
        writer.written
    } else {
        17usize.saturating_add(raw.len().saturating_mul(2))
    };
    let is_text = text.is_some();
    drop(raw);
    Ok((
        Some(Arc::new(PackedValue::from_shared_payload(
            payload, is_text, expanded,
        ))),
        None,
    ))
}

fn pack_large_value(
    value: &Value,
    resolver: Option<&SharedPayloadResolver<'_>>,
) -> Result<Arc<PackedValue>, String> {
    if let Some(resolver) = resolver {
        if let Some(decoded) = canonical_hex_bytes(value) {
            if let Some(shared) = resolver(&decoded).filter(|shared| shared.matches_exact(&decoded))
            {
                return Ok(Arc::new(PackedValue::from_shared_hex(shared)));
            }
        }
        if let Some(text) = value.as_str() {
            if let Some(shared) =
                resolver(text.as_bytes()).filter(|shared| shared.matches_exact(text.as_bytes()))
            {
                let expanded = json_encoded_len(value)?;
                return Ok(Arc::new(PackedValue::from_shared_text(shared, expanded)));
            }
        }
    }
    Ok(PackedValue::intern(
        serde_json::to_vec(value).map_err(|_| "property serialization failed")?,
    ))
}

/// Serializes borrowed `(key, value)` pairs directly without building a second JSON Map.
struct BorrowedSmallEntries<'a>(&'a [(&'a str, &'a Value)]);

impl Serialize for BorrowedSmallEntries<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut map = serializer.serialize_map(Some(self.0.len()))?;
        for &(name, value) in self.0 {
            map.serialize_entry(name, value)?;
        }
        map.end()
    }
}

/// Cold overflow for untyped nested JSON objects/arrays (`small`) and >=256-byte
/// or `SharedPayload` blobs (`large`). Ordinary replicated Roblox instances keep
/// `overflow == None` and pay zero allocation or struct bytes for either.
#[derive(Clone, Debug)]
struct OverflowProperties {
    small: Option<(PackedValue, usize)>,
    large: Box<[(Arc<str>, Arc<PackedValue>)]>,
}

impl OverflowProperties {
    fn from_parts(
        small: Option<(PackedValue, usize)>,
        large: Vec<(Arc<str>, Arc<PackedValue>)>,
    ) -> Option<Arc<Self>> {
        if small.is_none() && large.is_empty() {
            None
        } else {
            Some(Arc::new(Self {
                small,
                large: large.into_boxed_slice(),
            }))
        }
    }

    #[inline]
    fn len(&self) -> usize {
        self.small.as_ref().map_or(0, |(_, n)| *n) + self.large.len()
    }
}

#[derive(Clone, Debug, Default)]
pub(crate) struct PackedProperties {
    shape: Option<Arc<PropertyShape>>,
    typed: TypedBytes,
    overflow: Option<Arc<OverflowProperties>>,
}

impl PackedProperties {
    #[inline]
    pub(crate) fn empty() -> Self {
        Self::default()
    }

    #[cfg(test)]
    pub fn new(map: &Map<String, Value>) -> Result<Self, String> {
        Self::new_with_shared(map, None)
    }

    pub(crate) fn validate_map(map: &Map<String, Value>) -> Result<(), String> {
        for value in map.values() {
            check(value, 0)?;
        }
        Ok(())
    }

    pub(crate) fn new_validated(map: &Map<String, Value>) -> Result<Self, String> {
        Self::new_validated_with_shared(map, None)
    }

    fn new_validated_with_shared(
        map: &Map<String, Value>,
        resolver: Option<&SharedPayloadResolver<'_>>,
    ) -> Result<Self, String> {
        Self::new_validated_filtered(map, resolver, |_| true)
    }

    pub(crate) fn new_filtered_with_shared(
        map: &Map<String, Value>,
        resolver: Option<&SharedPayloadResolver<'_>>,
        keep: impl Fn(&str) -> bool,
    ) -> Result<Self, String> {
        for (key, value) in map {
            if keep(key) {
                check(value, 0)?;
            }
        }
        Self::new_validated_filtered(map, resolver, keep)
    }

    fn new_validated_filtered(
        map: &Map<String, Value>,
        resolver: Option<&SharedPayloadResolver<'_>>,
        keep: impl Fn(&str) -> bool,
    ) -> Result<Self, String> {
        if map.is_empty() {
            return Ok(Self::empty());
        }
        let mut inline_keys: [&str; 24] = [""; 24];
        let mut inline_key_len = 0usize;
        let mut spilled_keys: Vec<&str> = Vec::new();
        let mut small_entries: Vec<(&str, &Value)> = Vec::new();
        let mut large_blobs: Vec<(Arc<str>, Arc<PackedValue>)> = Vec::new();

        let typed = TYPED_PACK_SCRATCH.with(|cell| -> Result<TypedBytes, String> {
            let mut scratch = cell.borrow_mut();
            scratch.clear();
            for (name, value) in map {
                if !keep(name) {
                    continue;
                }
                if large(value) {
                    large_blobs
                        .push((intern_property_key(name), pack_large_value(value, resolver)?));
                } else if encode_typed_entry(name, value, &mut scratch) {
                    if spilled_keys.is_empty() && inline_key_len < inline_keys.len() {
                        inline_keys[inline_key_len] = name.as_str();
                        inline_key_len += 1;
                    } else {
                        if spilled_keys.is_empty() {
                            spilled_keys.reserve(map.len());
                            spilled_keys.extend_from_slice(&inline_keys[..inline_key_len]);
                        }
                        spilled_keys.push(name.as_str());
                    }
                } else {
                    small_entries.push((name.as_str(), value));
                }
            }
            let out = TypedBytes::from_slice(&scratch);
            if scratch.capacity() > 512 {
                scratch.clear();
                scratch.shrink_to(512);
            }
            Ok(out)
        })?;

        let typed_keys: &[&str] = if spilled_keys.is_empty() {
            &inline_keys[..inline_key_len]
        } else {
            &spilled_keys
        };
        let shape = intern_property_shape_strs(typed_keys);
        let small = if small_entries.is_empty() {
            None
        } else {
            let count = small_entries.len();
            let raw = serde_json::to_vec(&BorrowedSmallEntries(&small_entries))
                .map_err(|_| "property serialization failed")?;
            Some((PackedValue::new(raw), count))
        };
        Ok(Self {
            shape,
            typed,
            overflow: OverflowProperties::from_parts(small, large_blobs),
        })
    }

    pub fn new_with_shared(
        map: &Map<String, Value>,
        resolver: Option<&SharedPayloadResolver<'_>>,
    ) -> Result<Self, String> {
        Self::validate_map(map)?;
        Self::new_validated_with_shared(map, resolver)
    }

    pub(crate) fn filter_retained(&self, keep: impl Fn(&str) -> bool) -> Result<Self, String> {
        let mut next_typed_keys: Vec<Arc<str>> = Vec::new();
        let mut next_typed_buf: Vec<u8> = Vec::new();
        if let Some(shape) = &self.shape {
            let bytes = self.typed.as_slice();
            let mut offset = 0usize;
            for key in shape.keys.iter() {
                let len = encoded_item_len(&bytes[offset..]);
                if keep(key) {
                    next_typed_keys.push(Arc::clone(key));
                    next_typed_buf.extend_from_slice(&bytes[offset..offset + len]);
                }
                offset += len;
            }
        }
        let overflow = if let Some(ov) = &self.overflow {
            let small = if let Some((pv, _)) = &ov.small {
                let mut map = match pv.value() {
                    Value::Object(m) => m,
                    _ => unreachable!("internally encoded property map"),
                };
                map.retain(|k, _| keep(k));
                if map.is_empty() {
                    None
                } else {
                    let n = map.len();
                    let raw =
                        serde_json::to_vec(&map).map_err(|_| "property serialization failed")?;
                    Some((PackedValue::new(raw), n))
                }
            } else {
                None
            };
            let large: Vec<(Arc<str>, Arc<PackedValue>)> = ov
                .large
                .iter()
                .filter(|(k, _)| keep(k))
                .cloned()
                .collect();
            OverflowProperties::from_parts(small, large)
        } else {
            None
        };
        Ok(Self {
            shape: intern_property_shape_arcs(next_typed_keys),
            typed: TypedBytes::from_vec(next_typed_buf),
            overflow,
        })
    }

    fn small_map(&self) -> Map<String, Value> {
        match self.overflow.as_ref().and_then(|ov| ov.small.as_ref()) {
            Some((pv, _)) => match packed_value(pv) {
                Value::Object(map) => map,
                _ => unreachable!("internally encoded property map"),
            },
            None => Map::new(),
        }
    }

    pub fn unpack(&self) -> Map<String, Value> {
        let mut map = self.small_map();
        if let Some(shape) = &self.shape {
            let bytes = self.typed.as_slice();
            let mut offset = 0usize;
            for key in shape.keys.iter() {
                let len = encoded_item_len(&bytes[offset..]);
                let value = decode_typed_value(&bytes[offset..offset + len]);
                map.insert(key.as_ref().to_owned(), value);
                offset += len;
            }
        }
        if let Some(ov) = &self.overflow {
            for (name, value) in ov.large.iter() {
                map.insert(name.as_ref().to_owned(), packed_value(value));
            }
        }
        map
    }

    #[inline]
    pub(crate) fn is_empty(&self) -> bool {
        self.shape.is_none() && self.overflow.is_none()
    }

    #[inline]
    fn typed_slice(&self, key: &str) -> Option<&[u8]> {
        let shape = self.shape.as_ref()?;
        let idx = shape.index_of(key)?;
        let bytes = self.typed.as_slice();
        let range = typed_item_range(bytes, idx);
        Some(&bytes[range])
    }

    pub(crate) fn contains_key(&self, key: &str) -> bool {
        if let Some(shape) = &self.shape {
            if shape.index_of(key).is_some() {
                return true;
            }
        }
        let Some(ov) = &self.overflow else {
            return false;
        };
        if ov.large.iter().any(|(name, _)| name.as_ref() == key) {
            return true;
        }
        ov.small
            .as_ref()
            .is_some_and(|(pv, _)| select_packed_path(pv, &[key]).is_some())
    }

    pub fn get(&self, key: &str) -> Option<Value> {
        if let Some(slice) = self.typed_slice(key) {
            return Some(decode_typed_value(slice));
        }
        self.get_overflow_path(key, &[])
    }

    pub fn get_bool(&self, key: &str) -> Option<bool> {
        if let Some(slice) = self.typed_slice(key) {
            return decode_typed_bool(slice);
        }
        self.overflow.as_ref()?;
        self.get_overflow_path(key, &[])?.as_bool()
    }

    pub fn get_i64(&self, key: &str) -> Option<i64> {
        if let Some(slice) = self.typed_slice(key) {
            return decode_typed_i64(slice);
        }
        self.overflow.as_ref()?;
        self.get_overflow_path(key, &[])?.as_i64()
    }

    pub fn get_f64(&self, key: &str) -> Option<f64> {
        if let Some(slice) = self.typed_slice(key) {
            return decode_typed_f64(slice);
        }
        self.overflow.as_ref()?;
        self.get_overflow_path(key, &[])?.as_f64()
    }

    /// Borrow a string property directly from inline/typed or uncompressed
    /// in-memory shared/overflow storage with zero heap allocations. Returns
    /// `None` if the key is absent, non-string, or requires formatting /
    /// decompression (see `get_cow_str`).
    pub fn get_str(&self, key: &str) -> Option<&str> {
        if let Some(slice) = self.typed_slice(key) {
            return decode_typed_str(slice);
        }
        let ov = self.overflow.as_ref()?;
        let (_, value) = ov.large.iter().find(|(name, _)| name.as_ref() == key)?;
        match &value.storage {
            ValueStorage::SharedText(payload) => match payload.raw() {
                Cow::Borrowed(bytes) => std::str::from_utf8(bytes).ok(),
                Cow::Owned(_) => None,
            },
            ValueStorage::Raw(stored) => match stored.read() {
                Cow::Borrowed(bytes)
                    if bytes.len() >= 2 && bytes[0] == b'"' && bytes[bytes.len() - 1] == b'"' =>
                {
                    let inner = &bytes[1..bytes.len() - 1];
                    if !inner.contains(&b'\\') && !inner.contains(&b'"') {
                        std::str::from_utf8(inner).ok()
                    } else {
                        None
                    }
                }
                _ => None,
            },
            ValueStorage::Compressed(_) | ValueStorage::SharedHex(_) => None,
        }
    }

    /// Zero-`serde_json::Value` string accessor across all packed variants:
    /// borrows in-place when uncompressed in memory, and decodes synthesized
    /// (`rbxassetid://`) or compressed/escaped strings into `Cow::Owned`.
    pub fn get_cow_str(&self, key: &str) -> Option<Cow<'_, str>> {
        if let Some(slice) = self.typed_slice(key) {
            return decode_typed_cow_str(slice);
        }
        if let Some(borrowed) = self.get_str(key) {
            return Some(Cow::Borrowed(borrowed));
        }
        let ov = self.overflow.as_ref()?;
        if let Some((_, value)) = ov.large.iter().find(|(name, _)| name.as_ref() == key) {
            return match &value.storage {
                ValueStorage::SharedText(payload) => {
                    let raw = payload.raw();
                    Some(Cow::Owned(
                        String::from_utf8(raw.into_owned())
                            .expect("shared text payload was matched to valid UTF-8"),
                    ))
                }
                ValueStorage::SharedHex(_) => None,
                ValueStorage::Raw(_) | ValueStorage::Compressed(_) => match packed_value(value) {
                    Value::String(s) => Some(Cow::Owned(s)),
                    _ => None,
                },
            };
        }
        match self.get_overflow_path(key, &[])? {
            Value::String(s) => Some(Cow::Owned(s)),
            _ => None,
        }
    }

    pub fn get_vec2(&self, key: &str) -> Option<[f64; 2]> {
        if let Some(slice) = self.typed_slice(key) {
            return decode_typed_vec2(slice);
        }
        self.overflow.as_ref()?;
        json_vec2(&self.get_overflow_path(key, &[])?)
    }

    pub fn get_vec3(&self, key: &str) -> Option<[f64; 3]> {
        if let Some(slice) = self.typed_slice(key) {
            return decode_typed_vec3(slice);
        }
        self.overflow.as_ref()?;
        json_vec3(&self.get_overflow_path(key, &[])?)
    }

    pub fn get_color3(&self, key: &str) -> Option<[f64; 3]> {
        if let Some(slice) = self.typed_slice(key) {
            return decode_typed_color3(slice);
        }
        self.overflow.as_ref()?;
        json_color3(&self.get_overflow_path(key, &[])?)
    }

    pub fn get_cframe(&self, key: &str) -> Option<([f64; 3], Option<[f64; 9]>)> {
        if let Some(slice) = self.typed_slice(key) {
            return decode_typed_cframe(slice);
        }
        self.overflow.as_ref()?;
        json_cframe(&self.get_overflow_path(key, &[])?)
    }

    pub(crate) fn get_path_u64(&self, section: &str, key: &str) -> Option<u64> {
        if let Some(slice) = self.typed_slice(section) {
            if slice[0] == TAG_FLAT_META_MAP {
                return lookup_flat_meta_u64(slice, key);
            }
            return None;
        }
        self.overflow.as_ref()?;
        self.get_overflow_path(section, &[key])?.as_u64()
    }

    pub(crate) fn matches_canonical_json(&self, canonical: &[u8]) -> bool {
        struct ExactMatchWriter<'a> {
            expected: &'a [u8],
            pos: usize,
            mismatch: bool,
        }
        impl io::Write for ExactMatchWriter<'_> {
            fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
                let end = self.pos.saturating_add(bytes.len());
                if end > self.expected.len() || &self.expected[self.pos..end] != bytes {
                    self.mismatch = true;
                    return Err(io::Error::new(io::ErrorKind::Other, "json mismatch"));
                }
                self.pos = end;
                Ok(bytes.len())
            }
            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }
        struct TypedOnlyView<'a>(&'a PackedProperties);
        struct TypedItemView<'a>(&'a [u8]);
        struct FlatMetaMapView<'a>(&'a [u8]);
        struct FlatMetaValView<'a>(&'a [u8]);

        impl Serialize for FlatMetaValView<'_> {
            fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
                let b = self.0;
                match b[0] {
                    0 => serializer.serialize_none(),
                    1 => serializer.serialize_str(COMMON_STRINGS[usize::from(b[1])]),
                    2 => serializer.serialize_u64(u64::from(b[1])),
                    3 => serializer.serialize_u64(u64::from(u16::from_le_bytes([b[1], b[2]]))),
                    4 => serializer.serialize_u64(u64::from(u32::from_le_bytes(
                        b[1..5].try_into().unwrap(),
                    ))),
                    5 => serializer.serialize_u64(u64::from_le_bytes(b[1..9].try_into().unwrap())),
                    other => unreachable!("unknown flat metadata value tag {other}"),
                }
            }
        }

        impl Serialize for FlatMetaMapView<'_> {
            fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
                let b = self.0;
                let count = usize::from(b[3]);
                let mut pos = 4usize;
                let mut map = serializer.serialize_map(Some(count))?;
                for _ in 0..count {
                    let (k, k_len) = decode_inline_str(&b[pos..]);
                    pos += k_len;
                    let v_len = flat_meta_val_len(b[pos]);
                    map.serialize_entry(k, &FlatMetaValView(&b[pos..pos + v_len]))?;
                    pos += v_len;
                }
                map.end()
            }
        }

        impl Serialize for TypedItemView<'_> {
            fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
                let bytes = self.0;
                match bytes[0] {
                    TAG_NULL => serializer.serialize_none(),
                    TAG_FALSE => serializer.serialize_bool(false),
                    TAG_TRUE => serializer.serialize_bool(true),
                    TAG_EMPTY_ARRAY => {
                        use serde::ser::SerializeSeq;
                        serializer.serialize_seq(Some(0))?.end()
                    }
                    TAG_EMPTY_OBJECT => serializer.serialize_map(Some(0))?.end(),
                    TAG_U64_ZERO => serializer.serialize_u64(0),
                    TAG_U64_ONE => serializer.serialize_u64(1),
                    TAG_U8 => serializer.serialize_u64(u64::from(bytes[1])),
                    TAG_U16 => {
                        serializer.serialize_u64(u64::from(u16::from_le_bytes([bytes[1], bytes[2]])))
                    }
                    TAG_U32 => serializer.serialize_u64(u64::from(u32::from_le_bytes(
                        bytes[1..5].try_into().unwrap(),
                    ))),
                    TAG_U64 => serializer
                        .serialize_u64(u64::from_le_bytes(bytes[1..9].try_into().unwrap())),
                    TAG_NEG_I8 => serializer.serialize_i64(i64::from(bytes[1] as i8)),
                    TAG_NEG_I16 => {
                        serializer.serialize_i64(i64::from(i16::from_le_bytes([bytes[1], bytes[2]])))
                    }
                    TAG_NEG_I32 => serializer.serialize_i64(i64::from(i32::from_le_bytes(
                        bytes[1..5].try_into().unwrap(),
                    ))),
                    TAG_NEG_I64 => serializer
                        .serialize_i64(i64::from_le_bytes(bytes[1..9].try_into().unwrap())),
                    TAG_F64_POS_ZERO => serializer.serialize_f64(0.0),
                    TAG_F64_ONE => serializer.serialize_f64(1.0),
                    TAG_F32_EXACT => {
                        let bits = u32::from_le_bytes(bytes[1..5].try_into().unwrap());
                        serializer.serialize_f64(f64::from(f32::from_bits(bits)))
                    }
                    TAG_F64 => {
                        let bits = u64::from_le_bytes(bytes[1..9].try_into().unwrap());
                        serializer.serialize_f64(f64::from_bits(bits))
                    }
                    TAG_EMPTY_STR => serializer.serialize_str(""),
                    TAG_COMMON_STR => {
                        serializer.serialize_str(COMMON_STRINGS[usize::from(bytes[1])])
                    }
                    TAG_STR_U8 => {
                        let len = usize::from(bytes[1]);
                        let s = std::str::from_utf8(&bytes[2..2 + len])
                            .expect("internally encoded UTF-8");
                        serializer.serialize_str(s)
                    }
                    TAG_FLAT_META_MAP => FlatMetaMapView(bytes).serialize(serializer),
                    _ => decode_typed_value(bytes).serialize(serializer),
                }
            }
        }

        impl Serialize for TypedOnlyView<'_> {
            fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
                let Some(shape) = &self.0.shape else {
                    return serializer.serialize_map(Some(0))?.end();
                };
                let bytes = self.0.typed.as_slice();
                let mut offset = 0usize;
                let mut map = serializer.serialize_map(Some(shape.keys.len()))?;
                for key in shape.keys.iter() {
                    let len = encoded_item_len(&bytes[offset..]);
                    map.serialize_entry(key.as_ref(), &TypedItemView(&bytes[offset..offset + len]))?;
                    offset += len;
                }
                map.end()
            }
        }

        if self.is_empty() {
            return canonical == b"{}";
        }
        let mut writer = ExactMatchWriter {
            expected: canonical,
            pos: 0,
            mismatch: false,
        };
        let ok = if self.overflow.is_none() {
            serde_json::to_writer(&mut writer, &TypedOnlyView(self)).is_ok()
        } else {
            serde_json::to_writer(&mut writer, &self.unpack()).is_ok()
        };
        ok && !writer.mismatch && writer.pos == canonical.len()
    }

    pub fn get_path(&self, path: &[&str]) -> Option<Value> {
        let (key, rest) = path.split_first()?;
        if let Some(shape) = &self.shape {
            if let Some(idx) = shape.index_of(key) {
                let bytes = self.typed.as_slice();
                let range = typed_item_range(bytes, idx);
                let slice = &bytes[range];
                if rest.len() == 1 && slice[0] == TAG_FLAT_META_MAP {
                    return lookup_flat_meta_map(slice, rest[0]);
                }
                let materialized = decode_typed_value(slice);
                if rest.is_empty() {
                    return Some(materialized);
                }
                let mut selected = &materialized;
                for segment in rest {
                    selected = selected.as_object()?.get(*segment)?;
                }
                return Some(selected.clone());
            }
        }
        self.get_overflow_path(key, rest)
    }

    fn get_overflow_path(&self, key: &str, rest: &[&str]) -> Option<Value> {
        let ov = self.overflow.as_ref()?;
        if let Some((_, value)) = ov.large.iter().find(|(name, _)| name.as_ref() == key) {
            return if rest.is_empty() {
                Some(packed_value(value))
            } else if value.shared_payload().is_some() {
                let materialized = value.value();
                let mut selected = &materialized;
                for segment in rest {
                    selected = selected.as_object()?.get(*segment)?;
                }
                Some(selected.clone())
            } else {
                select_packed_path(value, rest)
            };
        }
        let (small_pv, _) = ov.small.as_ref()?;
        if rest.is_empty() {
            select_packed_path(small_pv, &[key])
        } else {
            let mut full_path = Vec::with_capacity(1 + rest.len());
            full_path.push(key);
            full_path.extend_from_slice(rest);
            select_packed_path(small_pv, &full_path)
        }
    }

    pub fn for_each_shared_payload(&self, mut visit: impl FnMut(&Arc<SharedPayload>)) {
        if let Some(ov) = &self.overflow {
            for (_, value) in ov.large.iter() {
                if let Some(payload) = value.shared_payload() {
                    visit(payload);
                }
            }
        }
    }

    #[cfg(test)]
    pub fn set(&mut self, key: &str, value: Value) -> Result<(), String> {
        self.set_with_shared(key, value, None)
    }

    pub fn set_with_shared(
        &mut self,
        key: &str,
        value: Value,
        resolver: Option<&SharedPayloadResolver<'_>>,
    ) -> Result<(), String> {
        self.set_cow_with_shared(key, Cow::Owned(value), resolver)
    }

    pub(crate) fn set_ref_with_shared(
        &mut self,
        key: &str,
        value: &Value,
        resolver: Option<&SharedPayloadResolver<'_>>,
    ) -> Result<(), String> {
        self.set_cow_with_shared(key, Cow::Borrowed(value), resolver)
    }

    fn remove_typed_key(&mut self, key: &str) -> bool {
        let Some(shape) = &self.shape else {
            return false;
        };
        let Some(idx) = shape.index_of(key) else {
            return false;
        };
        let old_bytes = self.typed.as_slice();
        let range = typed_item_range(old_bytes, idx);
        let mut next_bytes = Vec::with_capacity(old_bytes.len() - range.len());
        next_bytes.extend_from_slice(&old_bytes[..range.start]);
        next_bytes.extend_from_slice(&old_bytes[range.end..]);
        let mut next_keys = Vec::with_capacity(shape.keys.len() - 1);
        next_keys.extend(shape.keys[..idx].iter().cloned());
        next_keys.extend(shape.keys[idx + 1..].iter().cloned());
        self.shape = intern_property_shape_arcs(next_keys);
        self.typed = TypedBytes::from_vec(next_bytes);
        true
    }

    fn upsert_typed_encoded(&mut self, key: &str, item_bytes: &[u8]) {
        if let Some(shape) = &self.shape {
            let old_bytes = self.typed.as_slice();
            match shape
                .keys
                .binary_search_by(|probe| probe.as_ref().cmp(key))
            {
                Ok(idx) => {
                    // Hot path: existing typed property updated with new typed value.
                    // Shape Arc stays untouched; splice only the updated item bytes.
                    let range = typed_item_range(old_bytes, idx);
                    let mut next_bytes =
                        Vec::with_capacity(old_bytes.len() - range.len() + item_bytes.len());
                    next_bytes.extend_from_slice(&old_bytes[..range.start]);
                    next_bytes.extend_from_slice(item_bytes);
                    next_bytes.extend_from_slice(&old_bytes[range.end..]);
                    self.typed = TypedBytes::from_vec(next_bytes);
                    return;
                }
                Err(insert_idx) => {
                    let mut split_offset = 0usize;
                    for _ in 0..insert_idx {
                        split_offset += encoded_item_len(&old_bytes[split_offset..]);
                    }
                    let mut next_bytes = Vec::with_capacity(old_bytes.len() + item_bytes.len());
                    next_bytes.extend_from_slice(&old_bytes[..split_offset]);
                    next_bytes.extend_from_slice(item_bytes);
                    next_bytes.extend_from_slice(&old_bytes[split_offset..]);
                    let mut next_keys = Vec::with_capacity(shape.keys.len() + 1);
                    next_keys.extend(shape.keys[..insert_idx].iter().cloned());
                    next_keys.push(intern_property_key(key));
                    next_keys.extend(shape.keys[insert_idx..].iter().cloned());
                    self.shape = intern_property_shape_arcs(next_keys);
                    self.typed = TypedBytes::from_vec(next_bytes);
                    return;
                }
            }
        }
        self.shape = intern_property_shape_strs(&[key]);
        self.typed = TypedBytes::from_vec(item_bytes.to_vec());
    }

    fn apply_entry(
        &mut self,
        key: &str,
        large_value: Option<Arc<PackedValue>>,
        non_large_value: Option<Cow<'_, Value>>,
    ) -> Result<(), String> {
        if let Some(large_pv) = large_value {
            self.remove_typed_key(key);
            let mut small = self.small_map();
            small.remove(key);
            let mut blobs: Vec<(Arc<str>, Arc<PackedValue>)> = self
                .overflow
                .as_ref()
                .map(|ov| {
                    ov.large
                        .iter()
                        .filter(|(k, _)| k.as_ref() != key)
                        .cloned()
                        .collect()
                })
                .unwrap_or_default();
            blobs.push((intern_property_key(key), large_pv));
            let encoded_small = if small.is_empty() {
                None
            } else {
                let n = small.len();
                Some((
                    PackedValue::new(
                        serde_json::to_vec(&small)
                            .map_err(|_| "property serialization failed")?,
                    ),
                    n,
                ))
            };
            self.overflow = OverflowProperties::from_parts(encoded_small, blobs);
            return Ok(());
        }

        let val = non_large_value.expect("non-large value present");
        let mut item_buf = Vec::with_capacity(24);
        if encode_typed_entry(key, val.as_ref(), &mut item_buf) {
            // Fast path: when overflow is absent (99%+ of nodes), update typed directly.
            if let Some(ov) = self.overflow.clone() {
                let in_large = ov.large.iter().any(|(k, _)| k.as_ref() == key);
                let mut small = if ov.small.is_some() {
                    self.small_map()
                } else {
                    Map::new()
                };
                let in_small = small.remove(key).is_some();
                if in_large || in_small {
                    let blobs: Vec<(Arc<str>, Arc<PackedValue>)> = ov
                        .large
                        .iter()
                        .filter(|(k, _)| k.as_ref() != key)
                        .cloned()
                        .collect();
                    let encoded_small = if small.is_empty() {
                        None
                    } else {
                        let n = small.len();
                        Some((
                            PackedValue::new(
                                serde_json::to_vec(&small)
                                    .map_err(|_| "property serialization failed")?,
                            ),
                            n,
                        ))
                    };
                    self.overflow = OverflowProperties::from_parts(encoded_small, blobs);
                }
            }
            self.upsert_typed_encoded(key, &item_buf);
        } else {
            self.remove_typed_key(key);
            let mut small = self.small_map();
            small.insert(key.to_owned(), val.into_owned());
            let n = small.len();
            let encoded_small = Some((
                PackedValue::new(
                    serde_json::to_vec(&small).map_err(|_| "property serialization failed")?,
                ),
                n,
            ));
            let blobs: Vec<(Arc<str>, Arc<PackedValue>)> = self
                .overflow
                .as_ref()
                .map(|ov| {
                    ov.large
                        .iter()
                        .filter(|(k, _)| k.as_ref() != key)
                        .cloned()
                        .collect()
                })
                .unwrap_or_default();
            self.overflow = OverflowProperties::from_parts(encoded_small, blobs);
        }
        Ok(())
    }

    pub(crate) fn set_shared_payload(
        &mut self,
        key: &str,
        payload: Arc<SharedPayload>,
        force_bytes: bool,
    ) -> Result<(), String> {
        let (large_value, small_value) = shared_property_value(payload, force_bytes)?;
        self.apply_entry(key, large_value, small_value.map(Cow::Owned))
    }

    /// Apply a group of direct shared values with at most one overflow rebuild.
    /// Duplicate keys use last-write wins.
    pub(crate) fn set_shared_payloads(
        &mut self,
        values: impl IntoIterator<Item = SharedPropertyValue>,
    ) -> Result<(), String> {
        let mut latest = HashMap::<Arc<str>, (Arc<SharedPayload>, bool)>::new();
        for value in values {
            latest.insert(value.key, (value.payload, value.force_bytes));
        }
        if latest.is_empty() {
            return Ok(());
        }
        if latest.len() == 1 {
            let (key, (payload, force_bytes)) = latest.into_iter().next().unwrap();
            return self.set_shared_payload(&key, payload, force_bytes);
        }

        let mut small = self.small_map();
        let mut blobs: Vec<(Arc<str>, Arc<PackedValue>)> = self
            .overflow
            .as_ref()
            .map(|ov| {
                ov.large
                    .iter()
                    .filter(|(name, _)| !latest.contains_key(name.as_ref()))
                    .cloned()
                    .collect()
            })
            .unwrap_or_default();

        for (key, (payload, force_bytes)) in latest {
            small.remove(key.as_ref());
            let (large_value, small_value) = shared_property_value(payload, force_bytes)?;
            if let Some(value) = large_value {
                self.remove_typed_key(&key);
                blobs.push((key, value));
            } else if let Some(value) = small_value {
                let mut item_buf = Vec::with_capacity(24);
                if encode_typed_entry(&key, &value, &mut item_buf) {
                    self.upsert_typed_encoded(&key, &item_buf);
                } else {
                    self.remove_typed_key(&key);
                    small.insert(key.as_ref().to_owned(), value);
                }
            }
        }
        let encoded_small = if small.is_empty() {
            None
        } else {
            let n = small.len();
            Some((
                PackedValue::new(
                    serde_json::to_vec(&small).map_err(|_| "property serialization failed")?,
                ),
                n,
            ))
        };
        self.overflow = OverflowProperties::from_parts(encoded_small, blobs);
        Ok(())
    }

    fn set_cow_with_shared<'a>(
        &mut self,
        key: &str,
        value: Cow<'a, Value>,
        resolver: Option<&SharedPayloadResolver<'_>>,
    ) -> Result<(), String> {
        check(value.as_ref(), 0)?;
        if large(value.as_ref()) {
            let packed = pack_large_value(value.as_ref(), resolver)?;
            self.apply_entry(key, Some(packed), None)
        } else {
            self.apply_entry(key, None, Some(value))
        }
    }

    pub fn len(&self) -> usize {
        self.shape.as_ref().map_or(0, |s| s.keys.len())
            + self.overflow.as_ref().map_or(0, |ov| ov.len())
    }

    pub fn stored_bytes(&self) -> usize {
        // Shared large values are conservatively counted for each reference.
        std::mem::size_of::<Self>()
            + self.typed.heap_bytes()
            + self.overflow.as_ref().map_or(0, |ov| {
                std::mem::size_of::<OverflowProperties>()
                    + ov.small
                        .as_ref()
                        .and_then(|(pv, _)| pv.bytes())
                        .map_or(0, StoredBytes::len)
                    + ov.large
                        .iter()
                        .map(|(k, b)| {
                            k.len()
                                + b.shared_payload().map_or_else(
                                    || b.bytes().map_or(0, StoredBytes::len),
                                    |p| p.stored_bytes(),
                                )
                                + std::mem::size_of::<PackedValue>()
                        })
                        .sum::<usize>()
            })
    }

    #[cfg(test)]
    fn expanded_bytes(&self) -> usize {
        json_encoded_len(&Value::Object(self.unpack())).unwrap_or(0)
    }

    #[cfg(test)]
    fn small_backing(&self) -> Option<&PackedValue> {
        self.overflow
            .as_ref()
            .and_then(|ov| ov.small.as_ref().map(|(pv, _)| pv))
    }

    #[cfg(test)]
    fn large_entries(&self) -> Option<&[(Arc<str>, Arc<PackedValue>)]> {
        self.overflow
            .as_ref()
            .and_then(|ov| (!ov.large.is_empty()).then_some(ov.large.as_ref()))
    }

    #[cfg(test)]
    fn non_large_map(&self) -> Map<String, Value> {
        let mut map = self.small_map();
        if let Some(shape) = &self.shape {
            let bytes = self.typed.as_slice();
            let mut offset = 0usize;
            for key in shape.keys.iter() {
                let len = encoded_item_len(&bytes[offset..]);
                map.insert(
                    key.as_ref().to_owned(),
                    decode_typed_value(&bytes[offset..offset + len]),
                );
                offset += len;
            }
        }
        map
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn nested_property_map(tag: usize) -> Map<String, Value> {
        let mut map = Map::new();
        map.insert("tag".into(), json!(tag));
        for index in 0..32 {
            map.insert(
                format!("field_{index}"),
                json!({"nested":{"type":"Material","name":"Plastic","value":256}}),
            );
        }
        map
    }

    #[test]
    fn repeated_nested_reads_reuse_exact_compressed_block() {
        clear_decoded_path_cache();
        let packed = PackedProperties::new(&nested_property_map(7)).unwrap();
        assert!(matches!(
            &packed.small_backing().unwrap().storage,
            ValueStorage::Compressed(_)
        ));

        for key in ["field_1", "field_2", "field_3", "field_1"] {
            assert_eq!(
                packed.get_path(&[key, "nested", "name"]),
                Some(json!("Plastic"))
            );
        }
        DECODED_PATH_CACHE.with(|cache| {
            let cache = cache.borrow();
            assert_eq!(cache.misses, 1);
            assert_eq!(cache.hits, 3);
        });
    }

    #[test]
    fn changed_property_content_cannot_hit_stale_decoded_data() {
        clear_decoded_path_cache();
        let old = PackedProperties::new(&nested_property_map(7)).unwrap();
        let mut replacement = nested_property_map(8);
        replacement.insert(
            "field_1".into(),
            json!({"nested":{"type":"Material","name":"Wood","value":512}}),
        );
        let replacement = PackedProperties::new(&replacement).unwrap();

        assert_eq!(
            old.get_path(&["field_1", "nested", "name"]),
            Some(json!("Plastic"))
        );
        assert_eq!(
            replacement.get_path(&["field_1", "nested", "name"]),
            Some(json!("Wood"))
        );
        assert_eq!(
            old.get_path(&["field_2", "nested", "name"]),
            Some(json!("Plastic"))
        );
        DECODED_PATH_CACHE.with(|cache| {
            let cache = cache.borrow();
            assert_eq!(cache.misses, 2);
            assert_eq!(cache.hits, 1);
        });
    }

    #[test]
    fn decoded_path_cache_does_not_retain_property_owners() {
        clear_decoded_path_cache();
        let packed = Arc::new(PackedProperties::new(&nested_property_map(7)).unwrap());
        let owner = Arc::downgrade(&packed);
        assert_eq!(
            packed.get_path(&["field_1", "nested", "name"]),
            Some(json!("Plastic"))
        );
        drop(packed);
        assert!(owner.upgrade().is_none());
        assert!(decoded_path_cache_state().1 > 0);
    }

    #[test]
    fn decoded_path_cache_obeys_byte_and_entry_limits() {
        clear_decoded_path_cache();
        for tag in 0..512 {
            let packed = PackedProperties::new(&nested_property_map(tag)).unwrap();
            assert_eq!(
                packed.get_path(&["field_1", "nested", "value"]),
                Some(json!(256))
            );
        }
        let (bytes, entries, _) = decoded_path_cache_state();
        assert!(bytes <= DECODED_PATH_CACHE_BYTES);
        assert!(entries <= DECODED_PATH_CACHE_ENTRIES);
    }

    #[test]
    #[ignore = "manual microbenchmark for representative repeated graph property reads"]
    fn bench_repeated_graph_property_reads_cached_vs_decompress_each_time() {
        use std::time::Instant;

        clear_decoded_path_cache();
        let graph = (0..512)
            .map(|tag| PackedProperties::new(&nested_property_map(tag)).unwrap())
            .collect::<Vec<_>>();
        let reads = [
            ("field_1", "nested", "name"),
            ("field_2", "nested", "value"),
            ("field_3", "nested", "type"),
            ("field_4", "nested", "name"),
        ];
        assert_eq!(
            graph[0].get_path(&["field_1", "nested", "name"]),
            Some(json!("Plastic"))
        );
        let start = Instant::now();
        for _ in 0..100 {
            for properties in &graph {
                for (key, nested, field) in reads.iter().copied() {
                    std::hint::black_box(properties.get_path(&[key, nested, field]));
                }
            }
        }
        let cached = start.elapsed();

        clear_decoded_path_cache();
        let start = Instant::now();
        for _ in 0..100 {
            for properties in &graph {
                for (key, nested, field) in reads.iter().copied() {
                    std::hint::black_box(select_path(
                        &properties.small_backing().unwrap().raw(),
                        &[key, nested, field],
                    ));
                }
            }
        }
        let uncached = start.elapsed();
        eprintln!(
            "512-node graph property reads: cached={cached:?}, decompressed each read={uncached:?}"
        );
    }

    #[test]
    fn round_trip_and_copy_on_write_preserve_received_values() {
        let source = json!({"bytes":{"$bytes_hex":"00ff".repeat(4096)},"null":null,
            "float":1.2345678901234567,"large":u64::MAX,"negative":i64::MIN,"array":[true,{},[],"é"]});
        let first = PackedProperties::new(source.as_object().unwrap()).unwrap();
        assert!(first.stored_bytes() < first.expanded_bytes() / 2);
        let shared = first.clone();
        assert!(shared
            .small_backing()
            .unwrap()
            .bytes()
            .unwrap()
            .shares_backing(first.small_backing().unwrap().bytes().unwrap()));
        assert_eq!(Value::Object(first.unpack()), source);
        let mut changed = shared.unpack();
        changed.insert("float".into(), json!(99));
        let changed = PackedProperties::new(&changed).unwrap();
        assert_eq!(first.get("float"), Some(json!(1.2345678901234567)));
        assert_eq!(changed.get("float"), Some(json!(99)));
        assert_eq!(first.get("null"), Some(Value::Null));
        assert_eq!(first.get("absent"), None);
    }

    #[test]
    fn borrowed_pack_preserves_large_scalar_null_and_source_values() {
        let source = json!({
            "number": 17,
            "text": "small",
            "explicit_null": null,
            "large_text": "x".repeat(512),
            "large_nested": {"payload": "y".repeat(300), "flag": true}
        });
        let source_map = source.as_object().unwrap();
        let expected_small = Map::from_iter([
            ("explicit_null".to_owned(), Value::Null),
            ("number".to_owned(), json!(17)),
            ("text".to_owned(), json!("small")),
        ]);
        let packed = PackedProperties::new(source_map).unwrap();

        assert!(packed.small_backing().is_none());
        assert_eq!(packed.non_large_map(), expected_small);
        assert_eq!(Value::Object(packed.unpack()), source);
        assert_eq!(source_map["large_text"], source["large_text"]);
        assert_eq!(source_map["large_nested"], source["large_nested"]);
    }

    #[test]
    fn direct_shared_payload_set_preserves_threshold_json_and_copy_on_write() {
        use crate::shared_payload::SharedPayload;

        let mut properties = PackedProperties::new(&Map::new()).unwrap();
        let original =
            SharedPayload::from_raw("a large shared text value ".repeat(32).into_bytes());
        let old = properties.clone();
        properties
            .set_shared_payload("Text", Arc::clone(&original), false)
            .unwrap();
        let packed = properties.large_entries().unwrap();
        let text_value = packed
            .iter()
            .find(|(key, _)| key.as_ref() == "Text")
            .unwrap();
        assert!(Arc::ptr_eq(
            text_value.1.shared_payload().unwrap(),
            &original
        ));
        assert_eq!(
            properties.get("Text"),
            Some(json!("a large shared text value ".repeat(32)))
        );
        assert_eq!(old.get("Text"), None);

        let binary_bytes = (0..256)
            .map(|value| (value ^ 0x5a) as u8)
            .collect::<Vec<_>>();
        let binary = SharedPayload::from_raw(binary_bytes.clone());
        let mut binary_hex = String::with_capacity(binary_bytes.len() * 2);
        for byte in &binary_bytes {
            binary_hex.push_str(&format!("{byte:02x}"));
        }
        properties
            .set_shared_payload("Blob", Arc::clone(&binary), false)
            .unwrap();
        let blob = properties
            .large_entries()
            .unwrap()
            .iter()
            .find(|(key, _)| key.as_ref() == "Blob")
            .unwrap();
        assert!(Arc::ptr_eq(blob.1.shared_payload().unwrap(), &binary));
        assert_eq!(
            properties.get("Blob"),
            Some(json!({"$bytes_hex":binary_hex}))
        );

        let short = SharedPayload::from_raw(b"tiny".to_vec());
        properties
            .set_shared_payload("Short", Arc::clone(&short), false)
            .unwrap();
        assert_eq!(properties.get("Short"), Some(json!("tiny")));
        assert!(!properties
            .large_entries()
            .unwrap()
            .iter()
            .any(|(key, _)| key.as_ref() == "Short"));
    }

    #[test]
    fn batched_shared_values_match_sequential_thresholds_duplicates_and_arcs() {
        use crate::shared_payload::SharedPayload;

        let known_small = SharedPayload::from_raw(b"k".repeat(255));
        let known_large = SharedPayload::from_raw(b"l".repeat(256));
        let forced_small = SharedPayload::from_raw(b"f".repeat(127));
        let forced_large = SharedPayload::from_raw(b"g".repeat(128));
        let first_duplicate = SharedPayload::from_raw(b"old".repeat(100));
        let last_duplicate = SharedPayload::from_raw(b"new".repeat(100));
        let assignments = vec![
            SharedPropertyValue {
                key: intern_property_key("known_small"),
                payload: Arc::clone(&known_small),
                force_bytes: false,
            },
            SharedPropertyValue {
                key: intern_property_key("known_large"),
                payload: Arc::clone(&known_large),
                force_bytes: false,
            },
            SharedPropertyValue {
                key: intern_property_key("forced_small"),
                payload: Arc::clone(&forced_small),
                force_bytes: true,
            },
            SharedPropertyValue {
                key: intern_property_key("forced_large"),
                payload: Arc::clone(&forced_large),
                force_bytes: true,
            },
            SharedPropertyValue {
                key: intern_property_key("duplicate"),
                payload: Arc::clone(&first_duplicate),
                force_bytes: false,
            },
            SharedPropertyValue {
                key: intern_property_key("duplicate"),
                payload: Arc::clone(&last_duplicate),
                force_bytes: false,
            },
        ];
        let mut batched = PackedProperties::new(&Map::new()).unwrap();
        batched.set_shared_payloads(assignments.clone()).unwrap();
        let mut sequential = PackedProperties::new(&Map::new()).unwrap();
        for assignment in assignments {
            sequential
                .set_shared_payload(&assignment.key, assignment.payload, assignment.force_bytes)
                .unwrap();
        }
        assert_eq!(batched.unpack(), sequential.unpack());
        assert_eq!(batched.len(), sequential.len());
        assert_eq!(batched.get("known_small"), Some(json!("k".repeat(255))));
        assert_eq!(batched.get("known_large"), Some(json!("l".repeat(256))));
        assert_eq!(
            batched.get("forced_small"),
            Some(json!({"$bytes_hex":"66".repeat(127)}))
        );
        assert_eq!(
            batched.get("forced_large"),
            Some(json!({"$bytes_hex":"67".repeat(128)}))
        );
        assert_eq!(batched.get("duplicate"), Some(json!("new".repeat(100))));

        let shared = batched.large_entries().unwrap();
        assert!(Arc::ptr_eq(
            shared
                .iter()
                .find(|(key, _)| key.as_ref() == "known_large")
                .unwrap()
                .1
                .shared_payload()
                .unwrap(),
            &known_large
        ));
        assert!(Arc::ptr_eq(
            shared
                .iter()
                .find(|(key, _)| key.as_ref() == "forced_large")
                .unwrap()
                .1
                .shared_payload()
                .unwrap(),
            &forced_large
        ));
        assert!(Arc::ptr_eq(
            shared
                .iter()
                .find(|(key, _)| key.as_ref() == "duplicate")
                .unwrap()
                .1
                .shared_payload()
                .unwrap(),
            &last_duplicate
        ));
        assert!(!shared
            .iter()
            .any(|(key, _)| key.as_ref() == "known_small" || key.as_ref() == "forced_small"));
    }

    #[test]
    fn batched_shared_replacements_preserve_partition_counts_and_arcs() {
        use crate::shared_payload::SharedPayload;

        let initial = Map::from_iter([
            ("existing_small".to_owned(), json!("initial")),
            ("existing_large".to_owned(), json!("i".repeat(320))),
        ]);
        let mut batched = PackedProperties::new(&initial).unwrap();
        let mut sequential = PackedProperties::new(&initial).unwrap();
        assert_eq!(batched.len(), 2);

        let replace_small_with_large = SharedPayload::from_raw(b"A".repeat(320));
        let replace_large_with_small = SharedPayload::from_raw(b"short".to_vec());
        let new_large = SharedPayload::from_raw(b"B".repeat(300));
        let duplicate_first = SharedPayload::from_raw(b"discarded".repeat(40));
        let duplicate_last = SharedPayload::from_raw(b"C".repeat(300));
        let new_small = SharedPayload::from_raw(b"tiny".to_vec());
        let assignments = vec![
            SharedPropertyValue {
                key: intern_property_key("existing_small"),
                payload: Arc::clone(&replace_small_with_large),
                force_bytes: false,
            },
            SharedPropertyValue {
                key: intern_property_key("existing_large"),
                payload: Arc::clone(&replace_large_with_small),
                force_bytes: false,
            },
            SharedPropertyValue {
                key: intern_property_key("new_large"),
                payload: Arc::clone(&new_large),
                force_bytes: false,
            },
            SharedPropertyValue {
                key: intern_property_key("duplicate"),
                payload: Arc::clone(&duplicate_first),
                force_bytes: false,
            },
            SharedPropertyValue {
                key: intern_property_key("new_small"),
                payload: Arc::clone(&new_small),
                force_bytes: false,
            },
            SharedPropertyValue {
                key: intern_property_key("duplicate"),
                payload: Arc::clone(&duplicate_last),
                force_bytes: false,
            },
        ];

        batched.set_shared_payloads(assignments.clone()).unwrap();
        for assignment in assignments {
            sequential
                .set_shared_payload(&assignment.key, assignment.payload, assignment.force_bytes)
                .unwrap();
        }

        assert_eq!(batched.unpack(), sequential.unpack());
        assert_eq!(batched.len(), sequential.len());
        assert_eq!(batched.len(), 5);
        assert_eq!(batched.get("existing_small"), Some(json!("A".repeat(320))));
        assert_eq!(batched.get("existing_large"), Some(json!("short")));
        assert_eq!(batched.get("new_large"), Some(json!("B".repeat(300))));
        assert_eq!(batched.get("new_small"), Some(json!("tiny")));
        assert_eq!(batched.get("duplicate"), Some(json!("C".repeat(300))));

        let shared = batched.large_entries().unwrap();
        for (key, expected) in [
            ("existing_small", &replace_small_with_large),
            ("new_large", &new_large),
            ("duplicate", &duplicate_last),
        ] {
            let value = shared.iter().find(|(name, _)| name.as_ref() == key).unwrap();
            assert!(Arc::ptr_eq(value.1.shared_payload().unwrap(), expected));
        }
        assert!(!shared
            .iter()
            .any(|(key, _)| key.as_ref() == "existing_large" || key.as_ref() == "new_small"));
    }

    #[test]
    fn single_shared_replacements_keep_len_across_storage_partition_changes() {
        use crate::shared_payload::SharedPayload;

        let mut properties =
            PackedProperties::new(&Map::from_iter([("value".to_owned(), json!("initial"))]))
                .unwrap();
        assert_eq!(properties.len(), 1);

        let large = SharedPayload::from_raw(b"l".repeat(300));
        properties
            .set_shared_payload("value", Arc::clone(&large), false)
            .unwrap();
        assert_eq!(properties.len(), 1);
        assert!(properties.large_entries().is_some_and(|values| {
            values.iter().any(|(key, value)| {
                key.as_ref() == "value"
                    && value
                        .shared_payload()
                        .is_some_and(|payload| Arc::ptr_eq(payload, &large))
            })
        }));

        let small = SharedPayload::from_raw(b"short".to_vec());
        properties
            .set_shared_payload("value", Arc::clone(&small), false)
            .unwrap();
        assert_eq!(properties.len(), 1);
        assert!(properties
            .large_entries()
            .is_none_or(|values| values.iter().all(|(key, _)| key.as_ref() != "value")));
        assert_eq!(properties.get("value"), Some(json!("short")));

        let forced_large = SharedPayload::from_raw(b"x".repeat(128));
        properties
            .set_shared_payload("value", Arc::clone(&forced_large), true)
            .unwrap();
        assert_eq!(properties.len(), 1);
        assert_eq!(
            properties.get("value"),
            Some(json!({"$bytes_hex":"78".repeat(128)}))
        );
        let forced_small = SharedPayload::from_raw(b"y".repeat(127));
        properties
            .set_shared_payload("value", forced_small, true)
            .unwrap();
        assert_eq!(properties.len(), 1);
        assert_eq!(
            properties.get("value"),
            Some(json!({"$bytes_hex":"79".repeat(127)}))
        );
        assert!(properties
            .large_entries()
            .is_none_or(|values| values.iter().all(|(key, _)| key.as_ref() != "value")));
    }

    #[test]
    fn selective_lookup_handles_compressed_and_uncompressed_nested_values() {
        let small_source = json!({
            "escaped\\\"key": {"child": null, "precise": 1.2345678901234567},
            "wrong": 4,
            "outer": {"large": "z".repeat(512), "target": null}
        });
        let uncompressed = PackedProperties::new(small_source.as_object().unwrap()).unwrap();
        assert_eq!(
            uncompressed.get_path(&["escaped\\\"key", "child"]),
            Some(Value::Null)
        );
        assert_eq!(
            uncompressed.get_path(&["escaped\\\"key", "precise"]),
            Some(json!(1.2345678901234567))
        );
        assert_eq!(
            uncompressed.get_path(&["outer", "target"]),
            Some(Value::Null)
        );
        assert_eq!(uncompressed.get_path(&["outer", "missing"]), None);
        assert_eq!(uncompressed.get_path(&["wrong", "child"]), None);

        let mut compressed_source = Map::new();
        compressed_source.insert("focus".into(), json!(123));
        for index in 0..128 {
            compressed_source.insert(format!("unused_{index:03}"), json!({"text":"repeat"}));
        }
        let mut compressed = PackedProperties::new(&compressed_source).unwrap();
        assert!(matches!(
            compressed.small_backing().unwrap().storage,
            ValueStorage::Compressed(_)
        ));
        assert_eq!(compressed.get("focus"), Some(json!(123)));
        let old = compressed.clone();
        compressed.set("focus", json!(456)).unwrap();
        assert_eq!(old.get("focus"), Some(json!(123)));
        assert_eq!(compressed.get("focus"), Some(json!(456)));
    }

    #[test]
    fn shared_hex_payloads_reuse_exact_arc_and_preserve_json_and_cow() {
        let raw = (0..130)
            .flat_map(|index| [index as u8, 0, 0xab, 0xff])
            .collect::<Vec<_>>();
        let shared = SharedPayload::from_raw(raw.clone());
        let hex = encode_lower_hex(&raw);
        let value = json!({"$bytes_hex":hex});
        let source = Map::from_iter([("payload".to_owned(), value.clone())]);
        let resolver = |bytes: &[u8]| shared.matches_exact(bytes).then(|| Arc::clone(&shared));
        let packed = PackedProperties::new_with_shared(&source, Some(&resolver)).unwrap();

        let mut retained = Vec::new();
        packed.for_each_shared_payload(|payload| retained.push(Arc::clone(payload)));
        assert_eq!(retained.len(), 1);
        assert!(Arc::ptr_eq(&retained[0], &shared));
        assert_eq!(packed.get("payload"), Some(value.clone()));
        assert_eq!(
            packed.get_path(&["payload", "$bytes_hex"]),
            Some(json!(hex))
        );
        assert_eq!(
            Value::Object(packed.unpack()),
            Value::Object(source.clone())
        );

        let text = "shared utf8 payload ".repeat(256);
        let text_payload = SharedPayload::from_raw(text.as_bytes().to_vec());
        let text_resolver = |bytes: &[u8]| {
            text_payload
                .matches_exact(bytes)
                .then(|| Arc::clone(&text_payload))
        };
        let text_source = Map::from_iter([("text".to_owned(), Value::String(text.clone()))]);
        let text_packed =
            PackedProperties::new_with_shared(&text_source, Some(&text_resolver)).unwrap();
        assert_eq!(text_packed.get("text"), Some(Value::String(text.clone())));
        let mut text_arcs = Vec::new();
        text_packed.for_each_shared_payload(|payload| text_arcs.push(Arc::clone(payload)));
        assert_eq!(text_arcs.len(), 1);
        assert!(Arc::ptr_eq(&text_arcs[0], &text_payload));

        let miss = |_bytes: &[u8]| None;
        let unmatched = PackedProperties::new_with_shared(&source, Some(&miss)).unwrap();
        assert_eq!(unmatched.get("payload"), Some(value.clone()));
        let other = SharedPayload::from_raw(vec![1u8; raw.len()]);
        let mismatch = |_bytes: &[u8]| Some(Arc::clone(&other));
        let unverified = PackedProperties::new_with_shared(&source, Some(&mismatch)).unwrap();
        assert_eq!(unverified.get("payload"), Some(value.clone()));
        for fallback in [&unmatched, &unverified] {
            let mut refs = 0;
            fallback.for_each_shared_payload(|_| refs += 1);
            assert_eq!(refs, 0);
        }

        let uppercase = json!({"$bytes_hex":hex.to_ascii_uppercase()});
        let noncanonical = Map::from_iter([("payload".to_owned(), uppercase.clone())]);
        let upper = PackedProperties::new_with_shared(&noncanonical, Some(&resolver)).unwrap();
        assert_eq!(upper.get("payload"), Some(uppercase));
        let mut refs = 0;
        upper.for_each_shared_payload(|_| refs += 1);
        assert_eq!(refs, 0);

        let mut mixed_hex = hex.clone();
        let alpha = mixed_hex
            .find(|character: char| character.is_ascii_lowercase())
            .unwrap();
        let uppercase_digit = mixed_hex[alpha..alpha + 1].to_ascii_uppercase();
        mixed_hex.replace_range(alpha..alpha + 1, &uppercase_digit);
        let mixed = json!({"$bytes_hex":mixed_hex});
        let mixed_source = Map::from_iter([("payload".to_owned(), mixed.clone())]);
        let mixed_case = PackedProperties::new_with_shared(&mixed_source, Some(&resolver)).unwrap();
        assert_eq!(mixed_case.get("payload"), Some(mixed));
        let mut refs = 0;
        mixed_case.for_each_shared_payload(|_| refs += 1);
        assert_eq!(refs, 0);

        let mut changed = packed.clone();
        changed.set("payload", json!("small")).unwrap();
        assert_eq!(packed.get("payload"), Some(value.clone()));
        assert_eq!(changed.get("payload"), Some(json!("small")));
        let mut changed_refs = 0;
        changed.for_each_shared_payload(|_| changed_refs += 1);
        assert_eq!(changed_refs, 0);
        changed
            .set_with_shared("payload", value.clone(), Some(&resolver))
            .unwrap();
        let mut changed_refs = Vec::new();
        changed.for_each_shared_payload(|payload| changed_refs.push(Arc::clone(payload)));
        assert_eq!(changed_refs.len(), 1);
        assert!(Arc::ptr_eq(&changed_refs[0], &shared));
        let mut old_refs = Vec::new();
        packed.for_each_shared_payload(|payload| old_refs.push(Arc::clone(payload)));
        assert_eq!(old_refs.len(), 1);
        assert!(Arc::ptr_eq(&old_refs[0], &shared));
    }

    #[test]
    fn shared_text_encoded_length_counts_unicode_and_json_escaping_without_a_buffer() {
        let samples = [
            r#"unicode: café 🦊 / "quoted" \ newline"#.repeat(96),
            "é".repeat(300),
            "\0\u{0001}\r\n\t\"\\".repeat(80),
        ];
        for text in samples {
            let value = Value::String(text.clone());
            let expected_encoded = serde_json::to_vec(&value).unwrap();
            assert_eq!(json_encoded_len(&value).unwrap(), expected_encoded.len());

            let payload = SharedPayload::from_raw(text.as_bytes().to_vec());
            let resolver =
                |bytes: &[u8]| payload.matches_exact(bytes).then(|| Arc::clone(&payload));
            let properties = Map::from_iter([("text".to_owned(), value.clone())]);
            let packed = PackedProperties::new_with_shared(&properties, Some(&resolver)).unwrap();
            let mut retained = Vec::new();
            packed.for_each_shared_payload(|entry| retained.push(Arc::clone(entry)));
            assert_eq!(retained.len(), 1);
            assert!(Arc::ptr_eq(&retained[0], &payload));
            assert_eq!(packed.get("text"), Some(value));
            let packed_value = packed.large_entries().unwrap()[0].1.as_ref();
            assert_eq!(packed_value.expanded, expected_encoded.len());
        }
    }

    #[test]
    fn borrowed_shared_set_keeps_text_and_binary_without_owning_input_values() {
        let text = "borrowed shared text ".repeat(64);
        let text_payload = SharedPayload::from_raw(text.as_bytes().to_vec());
        let raw = (0..256).map(|i| (i ^ (i >> 3)) as u8).collect::<Vec<_>>();
        let binary_payload = SharedPayload::from_raw(raw.clone());
        let resolver = |bytes: &[u8]| {
            if text_payload.matches_exact(bytes) {
                Some(Arc::clone(&text_payload))
            } else if binary_payload.matches_exact(bytes) {
                Some(Arc::clone(&binary_payload))
            } else {
                None
            }
        };
        let mut properties = PackedProperties::new(&Map::new()).unwrap();
        let mut text_input = Value::String(text.clone());
        properties
            .set_ref_with_shared("text", &text_input, Some(&resolver))
            .unwrap();
        text_input = Value::String("mutated after borrow".into());
        drop(text_input);
        assert_eq!(properties.get("text"), Some(Value::String(text.clone())));

        let hex = encode_lower_hex(&raw);
        let mut binary_input = serde_json::json!({"$bytes_hex":hex});
        let expected_binary = binary_input.clone();
        properties
            .set_ref_with_shared("binary", &binary_input, Some(&resolver))
            .unwrap();
        binary_input["$bytes_hex"] = Value::String("00".into());
        drop(binary_input);
        assert_eq!(properties.get("binary"), Some(expected_binary));
        let mut retained = Vec::new();
        properties.for_each_shared_payload(|payload| retained.push(Arc::clone(payload)));
        assert_eq!(retained.len(), 2);
        assert!(retained
            .iter()
            .any(|value| Arc::ptr_eq(value, &text_payload)));
        assert!(retained
            .iter()
            .any(|value| Arc::ptr_eq(value, &binary_payload)));
    }

    #[test]
    fn deep_values_fail_before_publishing_a_record() {
        let mut deep = Value::Null;
        for _ in 0..100 {
            deep = Value::Array(vec![deep]);
        }
        let map = Map::from_iter([("deep".into(), deep)]);
        assert!(PackedProperties::new(&map).is_err());
    }

    #[test]
    fn repeated_large_fields_share_storage_without_sharing_mutations() {
        let source = json!({"payload":{"$bytes_hex":"01ff".repeat(1024)},"x":1});
        let first = PackedProperties::new(source.as_object().unwrap()).unwrap();
        let mut other = PackedProperties::new(source.as_object().unwrap()).unwrap();
        assert!(Arc::ptr_eq(
            &first.large_entries().unwrap()[0].1,
            &other.large_entries().unwrap()[0].1
        ));
        other.set("x", json!(2)).unwrap();
        assert!(Arc::ptr_eq(
            &first.large_entries().unwrap()[0].1,
            &other.large_entries().unwrap()[0].1
        ));
        other.set("payload", Value::Null).unwrap();
        assert_eq!(first.get("payload"), Some(source["payload"].clone()));
        assert_eq!(other.get("payload"), Some(Value::Null));
        assert_eq!(first.get("x"), Some(json!(1)));
        assert_eq!(other.get("x"), Some(json!(2)));
    }

    #[test]
    fn compact_typed_roblox_shapes_roundtrip_bit_for_bit_and_cut_ram() {
        clear_decoded_path_cache();
        let entries: &[(&str, Value)] = &[
            ("Anchored", json!(false)),
            ("CanCollide", json!(true)),
            ("ExplicitNull", Value::Null),
            ("EmptyObj", json!({})),
            ("EmptyArr", json!([])),
            ("PosZero", json!(0.0)),
            ("NegZero", json!(-0.0)),
            ("OneFloat", json!(1.0)),
            ("ExactF32", json!(0.125)),
            ("PreciseF64", json!(1.2345678901234567)),
            ("NegInt", json!(-42)),
            ("PosInt", json!(194)),
            ("Asset", json!("rbxassetid://18472635192")),
            ("LeadingZeroAsset", json!("rbxassetid://0123")),
            ("Class", json!("MeshPart")),
            ("CustomStr", json!("Spawn_Alpha_01")),
            ("Vec3Zero", json!({"$vector3": [0.0, 0.0, 0.0]})),
            ("Vec3Mixed", json!({"$vector3": [1.25, -2, -0.0]})),
            ("Vec3F64", json!({"$vector3": [0.1234567890123456, -99.9876543210987, 3.0]})),
            ("Vec2Zero", json!({"$vector2": [0.0, 0.0]})),
            ("Vec2Mixed", json!({"$vector2": [0.5, -10]})),
            ("Color3U8", json!({"$color3": [163.0 / 255.0, 162.0 / 255.0, 165.0 / 255.0]})),
            ("Color3Float", json!({"$color3": [0.25, 0.5, 0.75]})),
            ("Color3NegZero", json!({"$color3": [-0.0, 1.0, 0.0]})),
            ("UDim", json!({"$udim": [0.5, -16]})),
            ("UDim2NestedZero", json!({"$udim2": [{"$udim": [0.0, 0]}, {"$udim": [0.0, 0]}]})),
            ("UDim2Nested", json!({"$udim2": [{"$udim": [0.25, 12]}, {"$udim": [1.0, -24]}]})),
            ("UDim2Flat", json!({"$udim2": [0.0, 100, 0.5, -50]})),
            ("BrickColor16", json!({"$brickcolor": 194})),
            ("BrickColor32", json!({"$brickcolor": 100_000})),
            ("EnumId", json!({"$enum": 256})),
            ("EnumNamedCommon", json!({"$enum": {"type": "Material", "name": "Plastic", "value": 256}})),
            ("EnumNamedCustom", json!({"$enum": {"type": "CustomEnum", "name": "VariantB", "value": 17}})),
            ("RefScope1", json!({"$ref": "1:4096"})),
            ("RefOtherScope", json!({"$ref": "7:99"})),
            ("RefNamed", json!({"$ref": "scope:player-1"})),
            ("RefLeadingZero", json!({"$ref": "01:02"})),
            ("RawCfZero", json!({"position": [0.0, 0.0, 0.0], "rotation_id": 2, "packed_rotation": null})),
            ("RawCfAxis", json!({"position": [12.5, -4.0, 100], "rotation_id": 5, "packed_rotation": null})),
            ("RawCfQuat", json!({"position": [1.0, 2.0, 3.0], "rotation_id": 0, "packed_rotation": "0123456789ab"})),
            ("RawCf2", json!({"position": [4.0, 5.0, 6.0], "rotation_id": 2})),
            ("OptCfAxis", json!({"position": [7.0, 8.0, 9.0], "rotation": 2})),
            ("OptCfQuat", json!({"position": [7.0, 8.0, 9.0], "rotation": "fedcba987654"})),
            ("CfRotId", json!({"$cframe": {"position": [5000, 0, -10], "rotation_id": 2}})),
            ("CfRotIdNull", json!({"$cframe": {"position": [1.5, 2.5, 3.5], "rotation_id": 7, "packed_rotation": null}})),
            ("CfRotIdQuat", json!({"$cframe": {"position": [1.5, 2.5, 3.5], "rotation_id": 0, "packed_rotation": "aabbccddeeff"}})),
            ("CfNormIdent", json!({"$cframe": {
                "packed_rotation": null,
                "position": [10.0, 20.0, 30.0],
                "rotation": [1.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 1.0],
                "rotation_id": 2,
                "rotation_mapping": "native_745_identity",
                "rotation_selector": 2
            }})),
            ("CfMatIdentFloat", json!({"$cframe": {"position": [1.0, 2.0, 3.0], "rotation": [1.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 1.0]}})),
        ];
        let more_entries: &[(&str, Value)] = &[
            ("CfMatIdentInt", json!({"$cframe": {"position": [1, 2, 3], "rotation": [1, 0, 0, 0, 1, 0, 0, 0, 1]}})),
            ("CfMatFull", json!({"$cframe": {"position": [10.5, -20.25, 30.0], "rotation": [0.0, -1.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0, 1.0]}})),
            ("BytesEmpty", json!({"$bytes_hex": ""})),
            ("BytesSmall", json!({"$bytes_hex": "deadbeef00ff"})),
            ("NumberRange", json!({"$number_range": [0.0, 10.5]})),
            ("RectArr", json!({"$rect": [[0.0, 0.0], [100.0, 50.0]]})),
            ("RectVec2", json!({"$rect": [{"$vector2": [1.0, 2.0]}, {"$vector2": [3.0, 4.0]}]})),
            ("Faces", json!({"$faces": 63})),
            ("DateTime", json!({"$datetime": 1_700_000_000_000_i64})),
            ("NanVal", json!({"$number": "nan"})),
            ("InfVal", json!({"$number": "inf"})),
        ];
        let mut source_map = Map::new();
        for (k, v) in entries.iter().chain(more_entries.iter()) {
            source_map.insert((*k).to_owned(), v.clone());
        }
        source_map.insert("NegInfVal".to_owned(), json!({"$number": "-inf"}));
        let source = Value::Object(source_map.clone());
        let packed = PackedProperties::new(&source_map).unwrap();

        // Every single Roblox property shape above must pack into typed storage
        // with zero JSON/overflow fallback and zero path-cache decompressions.
        assert!(packed.overflow.is_none());
        assert_eq!(packed.len(), source_map.len());
        let unpacked = Value::Object(packed.unpack());
        assert_eq!(unpacked, source);
        assert_eq!(
            serde_json::to_vec(&unpacked).unwrap(),
            serde_json::to_vec(&source).unwrap(),
            "canonical JSON bytes including -0.0 vs +0.0 and int vs float must match bit-for-bit"
        );

        for (key, expected) in &source_map {
            let got = packed.get(key).unwrap();
            assert_eq!(&got, expected, "mismatch on key {key}");
            assert_eq!(
                serde_json::to_vec(&got).unwrap(),
                serde_json::to_vec(expected).unwrap(),
                "wire JSON mismatch on key {key}"
            );
        }
        assert_eq!(
            packed.get_path(&["EnumNamedCommon", "$enum", "name"]),
            Some(json!("Plastic"))
        );
        assert_eq!(
            packed.get_path(&["CfMatFull", "$cframe", "position"]),
            Some(json!([10.5, -20.25, 30.0]))
        );
        assert_eq!(decoded_path_cache_state().1, 0);

        let raw_json_bytes = serde_json::to_vec(&source_map).unwrap().len();
        assert!(
            packed.stored_bytes() * 3 < raw_json_bytes,
            "typed storage ({} bytes) should be >3x smaller than JSON ({raw_json_bytes} bytes)",
            packed.stored_bytes()
        );
    }

    #[test]
    fn small_replicated_parts_stay_inline_and_share_interned_property_shapes() {
        let make_part = |x: f32| {
            json!({
                "Anchored": true,
                "CFrame": {"$cframe": {"position": [x, 10.0, -5.0], "rotation_id": 2}},
                "Color3uint8": {"$color3": [163.0 / 255.0, 162.0 / 255.0, 165.0 / 255.0]},
                "Transparency": 0.0
            })
        };
        let p1 = PackedProperties::new(make_part(1.0).as_object().unwrap()).unwrap();
        let p2 = PackedProperties::new(make_part(2.0).as_object().unwrap()).unwrap();
        let p3_same = PackedProperties::new(make_part(1.0).as_object().unwrap()).unwrap();

        // 4 properties (1B + 15B + 4B + 1B = 21B <= 22B): zero heap allocations!
        assert!(matches!(p1.typed, TypedBytes::Inline { .. }));
        assert_eq!(p1.stored_bytes(), std::mem::size_of::<PackedProperties>());
        assert!(Arc::ptr_eq(
            p1.shape.as_ref().unwrap(),
            p2.shape.as_ref().unwrap()
        ));

        // Update CFrame in place: shape Arc remains shared, COW keeps p1 intact.
        let mut mutated = p3_same.clone();
        mutated
            .set(
                "CFrame",
                json!({"$cframe": {"position": [99.0, 0.0, 0.0], "rotation_id": 2}}),
            )
            .unwrap();
        assert!(Arc::ptr_eq(
            p1.shape.as_ref().unwrap(),
            mutated.shape.as_ref().unwrap()
        ));
        assert_eq!(
            p3_same.get_path(&["CFrame", "$cframe", "position"]),
            Some(json!([1.0, 10.0, -5.0]))
        );
        assert_eq!(
            mutated.get_path(&["CFrame", "$cframe", "position"]),
            Some(json!([99.0, 0.0, 0.0]))
        );

        // Distinct shapes and large-value entries still share identical key Arc<str>s.
        let other_shape = PackedProperties::new(
            json!({
                "CFrame": {"$cframe": {"position": [0.0, 0.0, 0.0], "rotation_id": 2}},
                "Size": {"$vector3": [2.0, 2.0, 2.0]},
                "Source": "s".repeat(300)
            })
            .as_object()
            .unwrap(),
        )
        .unwrap();
        let other_large = PackedProperties::new(
            json!({"Source": "t".repeat(300)}).as_object().unwrap(),
        )
        .unwrap();
        let p1_cf_key = p1
            .shape
            .as_ref()
            .unwrap()
            .keys
            .iter()
            .find(|k| k.as_ref() == "CFrame")
            .unwrap();
        let other_cf_key = other_shape
            .shape
            .as_ref()
            .unwrap()
            .keys
            .iter()
            .find(|k| k.as_ref() == "CFrame")
            .unwrap();
        assert!(Arc::ptr_eq(p1_cf_key, other_cf_key));
        assert!(Arc::ptr_eq(
            &other_shape.large_entries().unwrap()[0].0,
            &other_large.large_entries().unwrap()[0].0
        ));
    }

    #[test]
    fn wave6_wire_value_tags_preserve_exact_lengths_inline_layout_and_ieee_bits() {
        assert_eq!(std::mem::size_of::<PackedProperties>(), 40);

        // Verify exact encoded item byte lengths and inline TypedBytes residency (<= 22 B).
        let inline_cases: &[(&str, Value, usize)] = &[
            ("Faces", json!({"$faces": 0b10_1101u8}), 2),
            ("Axes", json!({"$axes": 0b101u8}), 2),
            ("Vec2i16", json!({"$vector2int16": [-32768, 32767]}), 5),
            ("Vec3i16", json!({"$vector3int16": [0, -1, 16384]}), 7),
            (
                "Region3i16Wire",
                json!({
                    "$region3int16": [
                        {"$vector3int16": [-100, 0, 50]},
                        {"$vector3int16": [100, 250, 32767]}
                    ]
                }),
                13,
            ),
            (
                "Region3i16Arr",
                json!({"$region3int16": [[-10, -20, -30], [10, 20, 30]]}),
                13,
            ),
            (
                "UniqueId",
                json!({"$unique_id": {"index": 42u32, "time": 1_700_000_000u32, "random": u64::MAX}}),
                17,
            ),
        ];
        for (key, value, expected_len) in inline_cases {
            let map = Map::from_iter([((*key).to_owned(), value.clone())]);
            let packed = PackedProperties::new(&map).unwrap();
            assert!(packed.overflow.is_none(), "{key} fell back to overflow");
            assert!(
                matches!(packed.typed, TypedBytes::Inline { len, .. } if usize::from(len) == *expected_len),
                "{key} expected inline {expected_len} bytes, got {:?}",
                packed.typed
            );
            assert_eq!(packed.stored_bytes(), 40, "{key} must allocate 0 heap bytes");
            let got = packed.get(key).unwrap();
            assert_eq!(&got, value, "{key} value roundtrip mismatch");
            assert_eq!(
                serde_json::to_vec(&got).unwrap(),
                serde_json::to_vec(value).unwrap(),
                "{key} canonical JSON bytes mismatch"
            );
        }

        // Verify 25-byte $ray (and $region3) with -0.0, +0.0, and tagged NaN / +-Inf bit exactness.
        let ray_f32 = json!({
            "$ray": [
                {"$vector3": [-0.0, 0.0, 1.25]},
                {"$vector3": [{"$number": "nan"}, {"$number": "inf"}, {"$number": "-inf"}]}
            ]
        });
        let ray_map = Map::from_iter([("Ray".to_owned(), ray_f32.clone())]);
        let packed_ray = PackedProperties::new(&ray_map).unwrap();
        assert!(packed_ray.overflow.is_none());
        assert_eq!(packed_ray.typed.as_slice().len(), 25);
        let unpacked_ray = packed_ray.get("Ray").unwrap();
        assert_eq!(
            serde_json::to_vec(&unpacked_ray).unwrap(),
            serde_json::to_vec(&ray_f32).unwrap(),
            "$ray must preserve -0.0 vs +0.0 and NaN/Inf tags bit-for-bit"
        );

        // Also check mixed int/float and host array variants for $ray and $region3.
        let multi = json!({
            "RayInt": {"$ray": [{"$vector3": [0, 0, 0]}, {"$vector3": [0, 0, -1]}]},
            "RayArr": {"$ray": [[1.5, -2.5, 3.0], [0.0, 1.0, -0.0]]},
            "Region3Wire": {"$region3": [{"$vector3": [-4.0, -0.0, 1.5]}, {"$vector3": [4.0, 8.0, 12.25]}]},
            "Region3Arr": {"$region3": [[-1, 2, 3], [4, 6, 8]]},
        });
        let multi_map = multi.as_object().unwrap();
        let packed_multi = PackedProperties::new(multi_map).unwrap();
        assert!(packed_multi.overflow.is_none());
        let unpacked_multi = Value::Object(packed_multi.unpack());
        assert_eq!(
            serde_json::to_vec(&unpacked_multi).unwrap(),
            serde_json::to_vec(&multi).unwrap()
        );
        assert_eq!(
            packed_ray.get_path(&["Ray", "$ray"]),
            ray_f32.get("$ray").cloned()
        );
    }

    fn f64_bits_opt(v: Option<f64>) -> Option<u64> {
        v.map(f64::to_bits)
    }

    fn vec2_bits_opt(v: Option<[f64; 2]>) -> Option<[u64; 2]> {
        v.map(|a| a.map(f64::to_bits))
    }

    fn vec3_bits_opt(v: Option<[f64; 3]>) -> Option<[u64; 3]> {
        v.map(|a| a.map(f64::to_bits))
    }

    fn cframe_bits_opt(
        v: Option<([f64; 3], Option<[f64; 9]>)>,
    ) -> Option<([u64; 3], Option<[u64; 9]>)> {
        v.map(|(p, r)| (p.map(f64::to_bits), r.map(|m| m.map(f64::to_bits))))
    }

    fn assert_typed_getters_bit_exact_parity(packed: &PackedProperties, keys: &[&str]) {
        for &key in keys {
            let expected = packed.get(key);
            assert_eq!(
                packed.contains_key(key),
                expected.is_some(),
                "contains_key mismatch on {key}"
            );
            assert_eq!(
                packed.get_bool(key),
                expected.as_ref().and_then(Value::as_bool),
                "get_bool mismatch on {key}"
            );
            assert_eq!(
                packed.get_i64(key),
                expected.as_ref().and_then(Value::as_i64),
                "get_i64 mismatch on {key}"
            );
            assert_eq!(
                f64_bits_opt(packed.get_f64(key)),
                f64_bits_opt(expected.as_ref().and_then(Value::as_f64)),
                "get_f64 bit mismatch on {key}"
            );
            assert_eq!(
                packed.get_cow_str(key).as_deref(),
                expected.as_ref().and_then(Value::as_str),
                "get_cow_str mismatch on {key}"
            );
            if let Some(borrowed) = packed.get_str(key) {
                assert_eq!(
                    Some(borrowed),
                    expected.as_ref().and_then(Value::as_str),
                    "get_str mismatch on {key}"
                );
            }
            assert_eq!(
                vec2_bits_opt(packed.get_vec2(key)),
                vec2_bits_opt(expected.as_ref().and_then(json_vec2)),
                "get_vec2 bit mismatch on {key}"
            );
            assert_eq!(
                vec3_bits_opt(packed.get_vec3(key)),
                vec3_bits_opt(expected.as_ref().and_then(json_vec3)),
                "get_vec3 bit mismatch on {key}"
            );
            assert_eq!(
                vec3_bits_opt(packed.get_color3(key)),
                vec3_bits_opt(expected.as_ref().and_then(json_color3)),
                "get_color3 bit mismatch on {key}"
            );
            assert_eq!(
                cframe_bits_opt(packed.get_cframe(key)),
                cframe_bits_opt(expected.as_ref().and_then(json_cframe)),
                "get_cframe bit mismatch on {key}"
            );
        }
    }

    #[test]
    fn direct_typed_accessors_match_get_bit_for_bit_across_all_packed_and_overflow_variants() {
        clear_decoded_path_cache();
        let px = 1234.5678901234567_f64;
        let py = -98.76543210987654_f64;
        let pz = 0.3333333333333333_f64;

        // 1. >16 typed keys including shared 8-byte prefixes ("Assembly*"), NUL bytes,
        // -0.0/+0.0, u64::MAX, i64::MIN, and all new f64-position CFrame tags.
        let part_a: &[(&str, Value)] = &[
            ("Anchored", json!(true)),
            ("CanCollide", json!(false)),
            ("NullProp", Value::Null),
            ("ZeroU64", json!(0u64)),
            ("OneU64", json!(1u64)),
            ("ByteU8", json!(250u64)),
            ("WordU16", json!(60_000u64)),
            ("WordU32", json!(3_000_000_000u64)),
            ("MaxI64AsU64", json!(i64::MAX as u64)),
            ("HugeU64", json!(u64::MAX)),
            ("NegI8", json!(-42i64)),
            ("NegI16", json!(-20_000i64)),
            ("NegI32", json!(-1_500_000_000i64)),
            ("MinI64", json!(i64::MIN)),
            ("PosZeroF64", json!(0.0_f64)),
            ("NegZeroF64", json!(-0.0_f64)),
            ("OneF64", json!(1.0_f64)),
            ("ExactF32", json!(-0.125_f64)),
            ("PreciseF64", json!(1.2345678901234567_f64)),
            ("NanObj", json!({"$number": "nan"})),
            ("EmptyStr", json!("")),
            ("CommonStr", json!("SmoothPlastic")),
            ("InlineStr", json!("CustomWall_42")),
            ("AssetStr", json!("rbxassetid://18472635192")),
            ("abc", json!(10)),
            ("abc\u{0000}", json!(20)),
            ("abc\u{0000}x", json!(30)),
        ];
        let part_b: &[(&str, Value)] = &[
            ("AssemblyAngularVelocity", json!({"$vector3": [0.0, -0.0, 1.5]})),
            ("AssemblyCenterOfMass", json!({"$vector3": [px, py, pz]})),
            ("AssemblyLinearVelocity", json!({"$vector3": [0.0, 0.0, 0.0]})),
            ("AssemblyMass", json!(42.5)),
            ("Vec2Zero", json!({"$vector2": [0.0, 0.0]})),
            ("Vec2Comp", json!({"$vector2": [-0.0, -12]})),
            ("Vec2F64", json!({"$vector2": [px, py]})),
            ("ColorU8", json!({"$color3": [153.0 / 255.0, 0.0, 1.0]})),
            ("ColorComp", json!({"$color3": [-0.0, 0.25, 2]})),
            ("ColorF64", json!({"$color3": [0.1234567890123456, 0.6, 0.9876543210987654]})),
            ("RawCfZero", json!({"position": [0.0, 0.0, 0.0], "rotation_id": 2, "packed_rotation": null})),
            ("RawCfQuat", json!({"position": [1.0, -2.0, 3.0], "rotation_id": 0, "packed_rotation": "0123456789ab"})),
            ("OptCfAxis", json!({"position": [4.0, 5.0, 6.0], "rotation": 2})),
            ("CfBenchIdentInt", json!({"$cframe": {"position": [px, py, pz], "rotation": [1, 0, 0, 0, 1, 0, 0, 0, 1]}})),
            ("CfF64IdentFloat", json!({"$cframe": {"position": [px, -0.0, pz], "rotation": [1.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 1.0]}})),
            ("CfF64RotId", json!({"$cframe": {"position": [px, py, pz], "rotation_id": 2}})),
            ("CfF64RotIdNull", json!({"$cframe": {"position": [px, py, pz], "rotation_id": 5, "packed_rotation": null}})),
            ("CfF64RotIdQuat", json!({"$cframe": {"position": [px, py, pz], "rotation_id": 0, "packed_rotation": "aabbccddeeff"}})),
            ("CfF64NormIdent", json!({"$cframe": {
                "packed_rotation": null,
                "position": [px, py, pz],
                "rotation": [1.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 1.0],
                "rotation_id": 2,
                "rotation_mapping": "native_745_identity",
                "rotation_selector": 2
            }})),
            ("CfF64PosCompRot", json!({"$cframe": {"position": [px, py, pz], "rotation": [0.0, -1.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0, 1.0]}})),
            ("CfMatFull", json!({"$cframe": {"position": [10.5, -20.25, 30.0], "rotation": [0.0, -1.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0, 1.0]}})),
            ("CfMatF64", json!({"$cframe": {"position": [px, py, pz], "rotation": [px, 0.0, 0.0, 0.0, py, 0.0, 0.0, 0.0, pz]}})),
            ("property_revisions", json!({"Anchored": 1u64, "CFrame": 70_000u64, "Position": 5_000_000_000u64})),
        ];
        let mut typed_map = Map::new();
        for (k, v) in part_a.iter().chain(part_b.iter()) {
            typed_map.insert((*k).to_owned(), v.clone());
        }
        let typed_doc = Value::Object(typed_map.clone());
        let packed = PackedProperties::new(&typed_map).unwrap();

        // All entries above (including memory_bench f64 CFrames) pack with zero overflow!
        assert!(packed.overflow.is_none(), "expected zero overflow, got {:?}", packed.overflow);
        assert_eq!(Value::Object(packed.unpack()), typed_doc);
        assert_eq!(
            serde_json::to_vec(&packed.unpack()).unwrap(),
            serde_json::to_vec(&typed_doc).unwrap()
        );

        let mut check_keys: Vec<&str> = typed_map.keys().map(String::as_str).collect();
        check_keys.extend_from_slice(&["Absent", "Assembly", "AssemblyZ", "abc\u{0000}z", ""]);
        assert_typed_getters_bit_exact_parity(&packed, &check_keys);
        assert_eq!(packed.get_str("EmptyStr"), Some(""));
        assert_eq!(packed.get_str("CommonStr"), Some("SmoothPlastic"));
        assert_eq!(packed.get_str("InlineStr"), Some("CustomWall_42"));
        assert_eq!(packed.get_str("AssetStr"), None);
        assert_eq!(
            packed.get_cow_str("AssetStr").as_deref(),
            Some("rbxassetid://18472635192")
        );
        assert_eq!(packed.get_path_u64("property_revisions", "Anchored"), Some(1));
        assert_eq!(packed.get_path_u64("property_revisions", "CFrame"), Some(70_000));
        assert_eq!(
            packed.get_path_u64("property_revisions", "Position"),
            Some(5_000_000_000)
        );
        assert_eq!(packed.get_path_u64("property_revisions", "Missing"), None);
        assert_eq!(decoded_path_cache_state().1, 0);

        // 2. Overflow variants: mixed int+f64 vectors/CFrames, compressed small map,
        // large raw/escaped/compressed strings, and SharedPayload text & binary.
        let mut overflow_map = Map::new();
        overflow_map.insert("MixedVec2".into(), json!({"$vector2": [px, 0]}));
        overflow_map.insert("MixedVec3".into(), json!({"$vector3": [px, 0, -5]}));
        overflow_map.insert("MixedColor3".into(), json!({"$color3": [px, 0, 1]}));
        overflow_map.insert(
            "MixedCfRot".into(),
            json!({"$cframe": {"position": [px, 0, pz], "rotation": [1.0, 0, 0.0, 0, px, 0, 0, 0, 1.0]}}),
        );
        overflow_map.insert(
            "ReplicationPVWithVel".into(),
            json!({"position": [px, py, pz], "rotation_id": 2, "velocity_mode": "compact", "packed_velocities": [0, 0]}),
        );
        overflow_map.insert(
            "BadCfRotLen".into(),
            json!({"$cframe": {"position": [1.0, 2.0, 3.0], "rotation": [1.0, 2.0]}}),
        );
        overflow_map.insert(
            "EscapedLargeStr".into(),
            Value::String("line1\n\"quoted\"\\".repeat(30)),
        );
        overflow_map.insert(
            "CompressedLargeStr".into(),
            Value::String("compressible_ascii_token_".repeat(40)),
        );
        for idx in 0..24 {
            overflow_map.insert(format!("pad_{idx:02}"), json!({"nested": [1, 2, idx]}));
        }
        let mut packed_ov = PackedProperties::new(&overflow_map).unwrap();
        let raw_shared_bytes = (0..260)
            .map(|i| b'A' + ((i * 7 + 3) % 26) as u8)
            .collect::<Vec<_>>();
        let raw_shared_str = String::from_utf8(raw_shared_bytes.clone()).unwrap();
        let shared_uncompressed = SharedPayload::from_raw(raw_shared_bytes);
        let shared_compressed = SharedPayload::from_raw("shared_zstd_".repeat(80).into_bytes());
        let shared_binary = SharedPayload::from_raw(vec![0xff; 200]);
        packed_ov
            .set_shared_payload("SharedRawStr", shared_uncompressed, false)
            .unwrap();
        packed_ov
            .set_shared_payload("SharedZstdStr", shared_compressed, false)
            .unwrap();
        packed_ov
            .set_shared_payload("SharedHexBlob", shared_binary, true)
            .unwrap();

        let ov_keys: Vec<String> = packed_ov.unpack().keys().cloned().collect();
        let mut ov_key_refs: Vec<&str> = ov_keys.iter().map(String::as_str).collect();
        ov_key_refs.push("MissingOverflowKey");
        assert_typed_getters_bit_exact_parity(&packed_ov, &ov_key_refs);
        let _ = raw_shared_str;
    }
}
