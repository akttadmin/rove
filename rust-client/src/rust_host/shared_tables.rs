//! Session and actor-pool SharedTable storage.
//!
//! Lua userdata is only a lightweight handle. Values and table identity live in
//! Arc/Mutex records shared by every VM attached to the same registry, and no
//! lock is held while invoking a Luau callback.

use mlua::{
    AnyUserData, Function, Lua, MetaMethod, MultiValue, Table, UserData, UserDataFields,
    UserDataMethods, Value, Variadic, Vector,
};
use serde_json::{json, Value as Json};
use std::{
    borrow::Borrow,
    cmp::Ordering,
    collections::{BTreeMap, HashMap},
    io::{self, Write},
    sync::{
        atomic::{AtomicUsize, Ordering as AtomicOrdering},
        Arc, Mutex, MutexGuard,
    },
};

const MAX_OBJECTS: usize = 65_536;
const MAX_ENTRIES: usize = 65_536;
const MAX_STRING_BYTES: usize = 1024 * 1024;
const MAX_POOL_BYTES: usize = 64 * 1024 * 1024;
const DATA_OVERHEAD: usize = 256;
const MAX_NESTING: usize = 64;

type SharedRef = Arc<SharedData>;

#[derive(Clone, Debug, Eq)]
enum Key {
    Numeric(u32),
    Text(Arc<[u8]>),
}
#[derive(Clone, Copy)]
enum KeyRef<'a> {
    Numeric(u32),
    Text(&'a [u8]),
}
impl KeyRef<'_> {
    fn cmp_other(self, other: KeyRef<'_>) -> Ordering {
        match (self, other) {
            (KeyRef::Text(a), KeyRef::Text(b)) => a.cmp(b),
            (KeyRef::Numeric(a), KeyRef::Numeric(b)) => a.cmp(&b),
            (KeyRef::Text(_), KeyRef::Numeric(_)) => Ordering::Less,
            (KeyRef::Numeric(_), KeyRef::Text(_)) => Ordering::Greater,
        }
    }
    fn into_owned(self) -> Key {
        match self {
            KeyRef::Numeric(n) => Key::Numeric(n),
            KeyRef::Text(b) => Key::Text(Arc::from(b)),
        }
    }
}
trait KeyLookup {
    fn as_key_ref(&self) -> KeyRef<'_>;
}
impl KeyLookup for Key {
    fn as_key_ref(&self) -> KeyRef<'_> {
        match self {
            Self::Numeric(n) => KeyRef::Numeric(*n),
            Self::Text(s) => KeyRef::Text(s),
        }
    }
}
impl KeyLookup for KeyRef<'_> {
    fn as_key_ref(&self) -> KeyRef<'_> {
        *self
    }
}
impl<'a> Borrow<dyn KeyLookup + 'a> for Key {
    fn borrow(&self) -> &(dyn KeyLookup + 'a) {
        self
    }
}
impl PartialEq for dyn KeyLookup + '_ {
    fn eq(&self, other: &Self) -> bool {
        self.as_key_ref().cmp_other(other.as_key_ref()) == Ordering::Equal
    }
}
impl Eq for dyn KeyLookup + '_ {}
impl PartialOrd for dyn KeyLookup + '_ {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}
impl Ord for dyn KeyLookup + '_ {
    fn cmp(&self, other: &Self) -> Ordering {
        self.as_key_ref().cmp_other(other.as_key_ref())
    }
}
impl PartialEq for Key {
    fn eq(&self, other: &Self) -> bool {
        self.as_key_ref().cmp_other(other.as_key_ref()) == Ordering::Equal
    }
}
impl PartialOrd for Key {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}
impl Ord for Key {
    fn cmp(&self, other: &Self) -> Ordering {
        self.as_key_ref().cmp_other(other.as_key_ref())
    }
}

#[derive(Clone)]
enum Stored {
    Boolean(bool),
    Number(f64),
    String(Arc<[u8]>),
    Vector([f32; 3]),
    Json(Arc<Json>),
    Table(SharedRef),
}
pub struct SharedData {
    id: u64,
    inner: Mutex<TableData>,
}
struct TableData {
    entries: BTreeMap<Key, Stored>,
    frozen: bool,
    revision: u64,
    accounted: usize,
}
struct RegistryInner {
    next_id: u64,
    objects: HashMap<u64, SharedRef>,
    names: HashMap<Box<[u8]>, SharedRef>,
    used_bytes: usize,
    names_bytes: usize,
}
impl Drop for RegistryInner {
    fn drop(&mut self) {
        for data in self.objects.values() {
            if let Ok(mut inner) = data.inner.lock() {
                inner.entries.clear();
                inner.accounted = 0;
            }
        }
    }
}

/// Share this value between the root Luau VM and its actor VMs.
#[derive(Clone)]
pub struct SharedTableRegistry {
    inner: Arc<Mutex<RegistryInner>>,
}
/// Strong handle to one shared object, suitable for trusted host bindings.
pub type SharedTableRef = Arc<SharedData>;

impl Default for SharedTableRegistry {
    fn default() -> Self {
        Self {
            inner: Arc::new(Mutex::new(RegistryInner {
                next_id: 1,
                objects: HashMap::new(),
                names: HashMap::new(),
                used_bytes: 0,
                names_bytes: 0,
            })),
        }
    }
}
impl SharedTableRegistry {
    pub fn create(&self) -> mlua::Result<SharedTableRef> {
        self.create_inner().map_err(err)
    }
    fn create_inner(&self) -> Result<SharedRef, String> {
        let mut p = self.lock_pool()?;
        if p.objects.len() >= MAX_OBJECTS {
            return Err("SharedTable session object limit exceeded".into());
        }
        if p.used_bytes > MAX_POOL_BYTES - DATA_OVERHEAD {
            return Err("SharedTable session memory limit exceeded".into());
        }
        let id = p.next_id;
        p.next_id = p
            .next_id
            .checked_add(1)
            .ok_or("SharedTable session id exhausted")?;
        if id == 0 {
            return Err("SharedTable session id exhausted".into());
        }
        let data = Arc::new(SharedData {
            id,
            inner: Mutex::new(TableData {
                entries: BTreeMap::new(),
                frozen: false,
                revision: 0,
                accounted: 0,
            }),
        });
        p.used_bytes += DATA_OVERHEAD;
        p.objects.insert(id, data.clone());
        Ok(data)
    }
    pub fn find(&self, id: u64) -> Option<SharedTableRef> {
        self.inner.lock().ok()?.objects.get(&id).cloned()
    }
    pub fn contains(&self, data: &SharedTableRef) -> bool {
        self.find(data.id)
            .is_some_and(|found| Arc::ptr_eq(&found, data))
    }
    pub fn get_registered(&self, name: &str) -> mlua::Result<SharedTableRef> {
        self.get_registered_bytes(name.as_bytes())
    }
    fn get_registered_bytes(&self, name: &[u8]) -> mlua::Result<SharedTableRef> {
        if name.len() > MAX_STRING_BYTES {
            return Err(err("SharedTableRegistry name limit exceeded"));
        }
        let mut p = self.lock_pool().map_err(err)?;
        if let Some(found) = p.names.get(name) {
            return Ok(found.clone());
        }
        if p.objects.len() >= MAX_OBJECTS {
            return Err(err("SharedTable session object limit exceeded"));
        }
        let cost = std::mem::size_of::<String>() + name.len() + 32;
        if p.used_bytes > MAX_POOL_BYTES - DATA_OVERHEAD - cost {
            return Err(err("SharedTable session memory limit exceeded"));
        }
        let id = p.next_id;
        p.next_id = p
            .next_id
            .checked_add(1)
            .ok_or_else(|| err("SharedTable session id exhausted"))?;
        if id == 0 {
            return Err(err("SharedTable session id exhausted"));
        }
        let data = Arc::new(SharedData {
            id,
            inner: Mutex::new(TableData {
                entries: BTreeMap::new(),
                frozen: false,
                revision: 0,
                accounted: 0,
            }),
        });
        p.used_bytes += DATA_OVERHEAD + cost;
        p.names_bytes += cost;
        p.objects.insert(id, data.clone());
        p.names.insert(Box::from(name), data.clone());
        Ok(data)
    }
    pub fn set_registered(&self, name: &str, data: Option<&SharedTableRef>) -> mlua::Result<()> {
        self.set_registered_bytes(name.as_bytes(), data)
    }
    fn set_registered_bytes(&self, name: &[u8], data: Option<&SharedRef>) -> mlua::Result<()> {
        if name.len() > MAX_STRING_BYTES {
            return Err(err("SharedTableRegistry name limit exceeded"));
        }
        let mut p = self.lock_pool().map_err(err)?;
        let old = p.names.get(name).cloned();
        if let Some(value) = data {
            if !p
                .objects
                .get(&value.id)
                .is_some_and(|v| Arc::ptr_eq(v, value))
            {
                return Err(err("SharedTable belongs to a different session pool"));
            }
        }
        let old_cost = if old.is_some() {
            std::mem::size_of::<String>() + name.len() + 32
        } else {
            0
        };
        let new_cost = if data.is_some() {
            std::mem::size_of::<String>() + name.len() + 32
        } else {
            0
        };
        if p.used_bytes - old_cost > MAX_POOL_BYTES - new_cost {
            return Err(err("SharedTable session memory limit exceeded"));
        }
        p.used_bytes = p.used_bytes - old_cost + new_cost;
        p.names_bytes = p.names_bytes - old_cost + new_cost;
        match data {
            Some(value) => {
                p.names.insert(Box::from(name), value.clone());
            }
            None => {
                p.names.remove(name);
            }
        }
        Ok(())
    }
    fn lock_pool(&self) -> Result<MutexGuard<'_, RegistryInner>, String> {
        self.inner
            .lock()
            .map_err(|_| "SharedTable registry lock poisoned".to_owned())
    }
    fn adjust_memory(&self, add: usize, release: usize) -> mlua::Result<()> {
        let mut p = self.lock_pool().map_err(err)?;
        if release > p.used_bytes {
            return Err(err("SharedTable session memory accounting error"));
        }
        let next = p.used_bytes - release;
        if add > MAX_POOL_BYTES - next {
            return Err(err("SharedTable session memory limit exceeded"));
        }
        p.used_bytes = next + add;
        Ok(())
    }
}

#[derive(Clone)]
struct SharedTableHandle {
    data: SharedRef,
    registry: SharedTableRegistry,
}
#[derive(Clone)]
struct SharedTableMethods {
    clear: Function,
    clone: Function,
    clone_and_freeze: Function,
    increment: Function,
    is_frozen: Function,
    size: Function,
    update: Function,
}
impl SharedTableMethods {
    fn get(&self, name: &[u8]) -> Option<Value> {
        let f = match name {
            b"clear" => &self.clear,
            b"clone" => &self.clone,
            b"cloneAndFreeze" => &self.clone_and_freeze,
            b"increment" => &self.increment,
            b"isFrozen" => &self.is_frozen,
            b"size" => &self.size,
            b"update" => &self.update,
            _ => return None,
        };
        Some(Value::Function(f.clone()))
    }
}
struct JsonByteCounter(usize);
impl Write for JsonByteCounter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0 = self.0.saturating_add(buf.len());
        Ok(buf.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}
fn json_encoded_len(v: &Json) -> usize {
    let mut counter = JsonByteCounter(0);
    if serde_json::to_writer(&mut counter, v).is_ok() {
        counter.0
    } else {
        usize::MAX / 2
    }
}
fn err(s: impl Into<String>) -> mlua::Error {
    mlua::Error::RuntimeError(s.into())
}
fn lock(data: &SharedData) -> mlua::Result<std::sync::MutexGuard<'_, TableData>> {
    data.inner
        .lock()
        .map_err(|_| err("SharedTable lock poisoned"))
}
fn memory(key: &Key, value: &Stored) -> usize {
    let key_bytes = match key {
        Key::Numeric(_) => 0,
        Key::Text(s) => s.len(),
    };
    let value_bytes = match value {
        Stored::String(s) => std::mem::size_of::<Stored>() + s.len(),
        Stored::Json(v) => std::mem::size_of::<Stored>() + json_encoded_len(v),
        _ => std::mem::size_of::<Stored>(),
    };
    std::mem::size_of::<Key>() + 32 + key_bytes + value_bytes
}
fn mutable(data: &TableData) -> mlua::Result<()> {
    if data.frozen {
        Err(err("attempt to modify a frozen SharedTable"))
    } else {
        Ok(())
    }
}
fn set_locked(
    registry: &SharedTableRegistry,
    data: &mut TableData,
    key: Key,
    value: Option<Stored>,
) -> mlua::Result<()> {
    let before = data.entries.get(&key).map(|v| memory(&key, v)).unwrap_or(0);
    let after = value.as_ref().map(|v| memory(&key, v)).unwrap_or(0);
    if value.is_some() && !data.entries.contains_key(&key) && data.entries.len() >= MAX_ENTRIES {
        return Err(err("SharedTable entry limit exceeded"));
    }
    registry.adjust_memory(after, before)?;
    if let Some(v) = value {
        data.entries.insert(key, v);
    } else {
        data.entries.remove(&key);
    }
    data.accounted = data.accounted.saturating_sub(before).saturating_add(after);
    data.revision = data.revision.wrapping_add(1);
    Ok(())
}
fn parse_key(v: &Value) -> mlua::Result<Key> {
    match v {
        Value::String(s) => {
            let b = s.as_bytes();
            if b.len() > MAX_STRING_BYTES {
                return Err(err("SharedTable key string limit exceeded"));
            }
            Ok(Key::Text(Arc::from(&*b)))
        }
        Value::Integer(n) if *n >= 0 && *n <= u32::MAX as i64 => Ok(Key::Numeric(*n as u32)),
        Value::Number(n) if n.is_finite() && *n >= 0. && *n < 4_294_967_296. && n.fract() == 0. => {
            Ok(Key::Numeric(*n as u32))
        }
        _ => Err(err("SharedTable keys must be strings or uint32 integers")),
    }
}
fn key_value(lua: &Lua, k: &Key) -> mlua::Result<Value> {
    Ok(match k {
        Key::Numeric(n) => Value::Number(*n as f64),
        Key::Text(s) => Value::String(lua.create_string(&**s)?),
    })
}
fn push_value(lua: &Lua, registry: &SharedTableRegistry, v: &Stored) -> mlua::Result<Value> {
    match v {
        Stored::Boolean(v) => Ok(Value::Boolean(*v)),
        Stored::Number(v) => Ok(Value::Number(*v)),
        Stored::String(v) => Ok(Value::String(lua.create_string(&**v)?)),
        Stored::Vector(v) => Ok(Value::Vector(Vector::new(v[0], v[1], v[2]))),
        Stored::Json(j) => super::values::from_json(lua, j),
        Stored::Table(data) => Ok(Value::UserData(lua.create_userdata(SharedTableHandle {
            data: data.clone(),
            registry: registry.clone(),
        })?)),
    }
}

fn encode_atomic(
    lua: &Lua,
    registry: &SharedTableRegistry,
    value: &Value,
    seen: Option<&mut HashMap<usize, SharedRef>>,
    depth: usize,
) -> mlua::Result<Stored> {
    if depth > MAX_NESTING {
        return Err(err("SharedTable nested value limit exceeded"));
    }
    match value {
        Value::Boolean(v) => Ok(Stored::Boolean(*v)),
        Value::Integer(v) => Ok(Stored::Number(*v as f64)),
        Value::Number(v) => Ok(Stored::Number(*v)),
        Value::String(v) => {
            let b = v.as_bytes();
            if b.len() > MAX_STRING_BYTES {
                return Err(err("SharedTable string limit exceeded"));
            }
            Ok(Stored::String(Arc::from(&*b)))
        }
        Value::Vector(v) => Ok(Stored::Vector([v.x(), v.y(), v.z()])),
        Value::UserData(ud) => {
            if let Ok(h) = ud.borrow::<SharedTableHandle>() {
                if !registry.contains(&h.data) {
                    return Err(err("SharedTable belongs to a different session pool"));
                }
                return Ok(Stored::Table(h.data.clone()));
            }
            if super::world::instance_id(value).is_some() {
                return Err(err("Instances cannot be stored in a SharedTable"));
            }
            let j = super::values::to_json(lua, value)?;
            let key = j
                .as_object()
                .and_then(|o| (o.len() == 1).then(|| o.keys().next().cloned()).flatten())
                .ok_or_else(|| {
                    err("userdata is not an allowed serializable SharedTable datatype")
                })?;
            if !allowed_codec(&key) {
                return Err(err(
                    "userdata is not an allowed serializable SharedTable datatype",
                ));
            }
            Ok(Stored::Json(Arc::new(j)))
        }
        Value::Table(t) => {
            let Some(seen) = seen else {
                return Err(err(
                    "plain tables are supported only in SharedTable.new(table)",
                ));
            };
            let id = t.to_pointer() as usize;
            if let Some(existing) = seen.get(&id) {
                return Ok(Stored::Table(existing.clone()));
            }
            let data = registry.create()?;
            seen.insert(id, data.clone());
            fill_from_table(lua, registry, &data, t, seen, depth + 1)?;
            Ok(Stored::Table(data))
        }
        _ => Err(err("unsupported SharedTable value type")),
    }
}
fn allowed_codec(key: &str) -> bool {
    matches!(
        key,
        "$enum"
            | "$cframe"
            | "$catalog_search_params"
            | "$path_waypoint"
            | "$font"
            | "$axes"
            | "$faces"
            | "$vector2int16"
            | "$vector3int16"
            | "$region3int16"
            | "$ray"
            | "$color3"
            | "$vector2"
            | "$udim"
            | "$udim2"
            | "$number_range"
            | "$rect"
            | "$brickcolor"
            | "$datetime"
            | "$number_keypoint"
            | "$number_sequence"
            | "$color_keypoint"
            | "$color_sequence"
            | "$physical_properties"
            | "$rotation_curve_key"
            | "$security_capabilities"
            | "$content"
    )
}
fn fill_from_table(
    lua: &Lua,
    registry: &SharedTableRegistry,
    data: &SharedRef,
    t: &Table,
    seen: &mut HashMap<usize, SharedRef>,
    depth: usize,
) -> mlua::Result<()> {
    if depth > MAX_NESTING {
        return Err(err("SharedTable nested value limit exceeded"));
    }
    for pair in t.clone().pairs::<Value, Value>() {
        let (k, v) = pair?;
        let key = parse_key(&k).map_err(|_| err("invalid SharedTable table key"))?;
        let stored = encode_atomic(lua, registry, &v, Some(seen), depth)?;
        let mut inner = lock(data)?;
        mutable(&inner)?;
        set_locked(registry, &mut inner, key, Some(stored))?;
    }
    Ok(())
}
fn capture_table(lua: &Lua, registry: &SharedTableRegistry, t: &Table) -> mlua::Result<SharedRef> {
    let data = registry.create()?;
    let mut seen = HashMap::new();
    seen.insert(t.to_pointer() as usize, data.clone());
    fill_from_table(lua, registry, &data, t, &mut seen, 0)?;
    Ok(data)
}
fn wrapper_value(
    lua: &Lua,
    registry: &SharedTableRegistry,
    data: SharedRef,
) -> mlua::Result<Value> {
    if !registry.contains(&data) {
        return Err(err("SharedTable belongs to a different session pool"));
    }
    Ok(Value::UserData(lua.create_userdata(SharedTableHandle {
        data,
        registry: registry.clone(),
    })?))
}

impl UserData for SharedTableHandle {
    fn add_fields<F: UserDataFields<Self>>(f: &mut F) {
        f.add_meta_field("__type", "SharedTable");
    }
    fn add_methods<M: UserDataMethods<Self>>(m: &mut M) {
        m.add_meta_method(MetaMethod::Index, |lua, this, key: Value| {
            match &key {
                Value::String(s) => {
                    let b = s.as_bytes();
                    if b.len() > MAX_STRING_BYTES {
                        return Err(err("SharedTable key string limit exceeded"));
                    }
                    let kr = KeyRef::Text(&b);
                    let value = {
                        lock(&this.data)?
                            .entries
                            .get(&kr as &dyn KeyLookup)
                            .cloned()
                    };
                    if let Some(v) = value {
                        return push_value(lua, &this.registry, &v);
                    }
                    if let Some(methods) = lua.app_data_ref::<SharedTableMethods>() {
                        if let Some(method) = methods.get(&b) {
                            return Ok(method);
                        }
                    }
                    Ok(Value::Nil)
                }
                _ => {
                    let k = parse_key(&key)?;
                    let kr = k.as_key_ref();
                    let value = {
                        lock(&this.data)?
                            .entries
                            .get(&kr as &dyn KeyLookup)
                            .cloned()
                    };
                    match value {
                        Some(v) => push_value(lua, &this.registry, &v),
                        None => Ok(Value::Nil),
                    }
                }
            }
        });
        m.add_meta_method(
            MetaMethod::NewIndex,
            |lua, this, (key, value): (Value, Value)| {
                if matches!(value, Value::Nil) {
                    return match &key {
                        Value::String(s) => {
                            let b = s.as_bytes();
                            if b.len() > MAX_STRING_BYTES {
                                return Err(err("SharedTable key string limit exceeded"));
                            }
                            let kr = KeyRef::Text(&b);
                            let mut inner = lock(&this.data)?;
                            mutable(&inner)?;
                            if inner.entries.contains_key(&kr as &dyn KeyLookup) {
                                set_locked(&this.registry, &mut inner, kr.into_owned(), None)
                            } else {
                                inner.revision = inner.revision.wrapping_add(1);
                                Ok(())
                            }
                        }
                        _ => {
                            let key = parse_key(&key)?;
                            let mut inner = lock(&this.data)?;
                            mutable(&inner)?;
                            set_locked(&this.registry, &mut inner, key, None)
                        }
                    };
                }
                let key = parse_key(&key)?;
                let stored = Some(encode_atomic(lua, &this.registry, &value, None, 0)?);
                let mut inner = lock(&this.data)?;
                mutable(&inner)?;
                set_locked(&this.registry, &mut inner, key, stored)
            },
        );
        m.add_meta_method(MetaMethod::Eq, |_, a, b: AnyUserData| {
            Ok(b.borrow::<SharedTableHandle>()
                .map(|b| Arc::ptr_eq(&a.data, &b.data))
                .unwrap_or(false))
        });
        m.add_meta_method(MetaMethod::Len, |_, this, ()| {
            Ok(lock(&this.data)?.entries.len())
        });
        m.add_meta_method(MetaMethod::Iter, |lua, this, ()| {
            let snapshot: Vec<(Key, Stored)> = {
                lock(&this.data)?
                    .entries
                    .iter()
                    .map(|(k, v)| (k.clone(), v.clone()))
                    .collect()
            };
            let registry = this.registry.clone();
            let pos = AtomicUsize::new(0);
            let iter = lua.create_function(move |lua, _: MultiValue| {
                let idx = pos.fetch_add(1, AtomicOrdering::Relaxed);
                let Some((k, v)) = snapshot.get(idx) else {
                    return Ok((Value::Nil, Value::Nil));
                };
                Ok((key_value(lua, k)?, push_value(lua, &registry, v)?))
            })?;
            Ok((iter, Value::Nil, Value::Nil))
        });
    }
}
fn checked_handle(value: &Value, registry: &SharedTableRegistry) -> mlua::Result<SharedRef> {
    let Value::UserData(ud) = value else {
        return Err(err("SharedTable expected"));
    };
    let h = ud
        .borrow::<SharedTableHandle>()
        .map_err(|_| err("SharedTable expected"))?;
    if !registry.contains(&h.data) {
        return Err(err("SharedTable belongs to a different session pool"));
    }
    Ok(h.data.clone())
}
fn parse_optional_bool(v: Option<&Value>) -> mlua::Result<bool> {
    match v {
        None | Some(Value::Nil) => Ok(false),
        Some(Value::Boolean(b)) => Ok(*b),
        _ => Err(err("boolean expected")),
    }
}
fn do_clear(registry: &SharedTableRegistry, data: &SharedRef) -> mlua::Result<()> {
    let mut inner = lock(data)?;
    mutable(&inner)?;
    let release = inner.accounted;
    registry.adjust_memory(0, release)?;
    inner.accounted = 0;
    inner.entries.clear();
    inner.revision = inner.revision.wrapping_add(1);
    Ok(())
}
fn do_increment(data: &SharedRef, key: Key, delta: f64) -> mlua::Result<f64> {
    let mut inner = lock(data)?;
    mutable(&inner)?;
    let Some(Stored::Number(current)) = inner.entries.get_mut(&key) else {
        return Err(err("increment key must exist and contain a number"));
    };
    let original = *current;
    *current = original + delta;
    inner.revision = inner.revision.wrapping_add(1);
    Ok(original)
}
fn do_update(
    lua: &Lua,
    registry: &SharedTableRegistry,
    data: &SharedRef,
    key: Key,
    callback: &Function,
) -> mlua::Result<()> {
    let kr = key.as_key_ref();
    for _ in 0..64 {
        let (old, rev) = {
            let inner = lock(data)?;
            mutable(&inner)?;
            (
                inner.entries.get(&kr as &dyn KeyLookup).cloned(),
                inner.revision,
            )
        };
        let old = match old {
            Some(v) => push_value(lua, registry, &v)?,
            None => Value::Nil,
        };
        let next: Value = callback.call(old)?;
        let stored = if matches!(next, Value::Nil) {
            None
        } else {
            Some(encode_atomic(lua, registry, &next, None, 0)?)
        };
        let mut inner = lock(data)?;
        mutable(&inner)?;
        if inner.revision != rev {
            continue;
        }
        set_locked(registry, &mut inner, key, stored)?;
        return Ok(());
    }
    Err(err("concurrent SharedTable update retry limit exceeded"))
}
fn clone_data(
    registry: &SharedTableRegistry,
    source: &SharedRef,
    deep: bool,
    frozen: bool,
    seen: &mut HashMap<u64, SharedRef>,
    depth: usize,
) -> mlua::Result<SharedRef> {
    if depth > MAX_NESTING {
        return Err(err("SharedTable clone nesting limit exceeded"));
    }
    if deep {
        if let Some(found) = seen.get(&source.id) {
            return Ok(found.clone());
        }
    }
    let dest = registry.create()?;
    if deep {
        seen.insert(source.id, dest.clone());
    }
    let values = lock(source)?.entries.clone();
    if values.len() > MAX_ENTRIES {
        return Err(err("SharedTable entry limit exceeded"));
    }
    let mut cloned_entries = BTreeMap::new();
    let mut total_bytes = 0usize;
    for (k, v) in values {
        let v = match v {
            Stored::Table(child) if deep => {
                Stored::Table(clone_data(registry, &child, true, frozen, seen, depth + 1)?)
            }
            x => x,
        };
        total_bytes = total_bytes.saturating_add(memory(&k, &v));
        cloned_entries.insert(k, v);
    }
    registry.adjust_memory(total_bytes, 0)?;
    {
        let mut d = lock(&dest)?;
        d.entries = cloned_entries;
        d.accounted = total_bytes;
        d.frozen = frozen;
    }
    Ok(dest)
}

fn decode_table(lua: &Lua, j: &Json) -> mlua::Result<Value> {
    if j.as_object().is_none_or(|o| o.len() != 1) {
        return Err(err("invalid $shared_table_ref"));
    }
    let id = j
        .get("$shared_table_ref")
        .and_then(Json::as_u64)
        .ok_or_else(|| err("invalid $shared_table_ref"))?;
    let registry = lua
        .app_data_ref::<SharedTableRegistry>()
        .ok_or_else(|| err("SharedTable session registry is missing"))?
        .clone();
    let data = registry
        .find(id)
        .ok_or_else(|| err("SharedTable reference is outside this session pool"))?;
    wrapper_value(lua, &registry, data)
}
fn encode_table(u: &AnyUserData) -> mlua::Result<Option<Json>> {
    let Ok(h) = u.borrow::<SharedTableHandle>() else {
        return Ok(None);
    };
    if !h.registry.contains(&h.data) {
        return Err(err("SharedTable belongs to a different session pool"));
    }
    Ok(Some(json!({"$shared_table_ref":h.data.id})))
}

pub fn install(
    lua: &Lua,
    ctx: &super::world::WorldRef,
    registry: SharedTableRegistry,
) -> mlua::Result<()> {
    lua.set_app_data(registry.clone());
    let lib = lua.create_table()?;
    lib.set(
        "new",
        lua.create_function({
            let registry = registry.clone();
            move |lua, args: Variadic<Value>| {
                let data = match args.as_slice() {
                    [] | [Value::Nil] => registry.create()?,
                    [Value::Table(t)] => capture_table(lua, &registry, t)?,
                    _ => return Err(err("SharedTable.new expects an optional table")),
                };
                wrapper_value(lua, &registry, data)
            }
        })?,
    )?;
    let clear_fn = lua.create_function({
        let registry = registry.clone();
        move |_, args: Variadic<Value>| {
            if args.len() != 1 {
                return Err(err("SharedTable.clear expects 1 argument"));
            }
            let data = checked_handle(&args[0], &registry)?;
            do_clear(&registry, &data)
        }
    })?;
    let size_fn = lua.create_function({
        let registry = registry.clone();
        move |_, args: Variadic<Value>| {
            if args.len() != 1 {
                return Err(err("SharedTable.size expects 1 argument"));
            }
            let data = checked_handle(&args[0], &registry)?;
            let len = lock(&data)?.entries.len();
            Ok(len)
        }
    })?;
    let is_frozen_fn = lua.create_function({
        let registry = registry.clone();
        move |_, args: Variadic<Value>| {
            if args.len() != 1 {
                return Err(err("SharedTable.isFrozen expects 1 argument"));
            }
            let data = checked_handle(&args[0], &registry)?;
            let frozen = lock(&data)?.frozen;
            Ok(frozen)
        }
    })?;
    let increment_fn = lua.create_function({
        let registry = registry.clone();
        move |_, args: Variadic<Value>| {
            if args.len() != 3 {
                return Err(err("SharedTable.increment expects 3 arguments"));
            }
            let data = checked_handle(&args[0], &registry)?;
            let key = parse_key(&args[1])?;
            let delta = match &args[2] {
                Value::Number(n) => *n,
                Value::Integer(n) => *n as f64,
                _ => return Err(err("number expected")),
            };
            do_increment(&data, key, delta)
        }
    })?;
    let update_fn = lua.create_function({
        let registry = registry.clone();
        move |lua, args: Variadic<Value>| {
            if args.len() != 3 {
                return Err(err("SharedTable.update expects 3 arguments"));
            }
            let data = checked_handle(&args[0], &registry)?;
            let key = parse_key(&args[1])?;
            let Value::Function(callback) = &args[2] else {
                return Err(err("function expected"));
            };
            do_update(lua, &registry, &data, key, callback)
        }
    })?;
    let clone_fn = lua.create_function({
        let registry = registry.clone();
        move |lua, args: Variadic<Value>| {
            if args.is_empty() || args.len() > 2 {
                return Err(err("SharedTable.clone expects 1 or 2 arguments"));
            }
            let data = checked_handle(&args[0], &registry)?;
            let deep = parse_optional_bool(args.get(1))?;
            let cloned = clone_data(&registry, &data, deep, false, &mut HashMap::new(), 0)?;
            wrapper_value(lua, &registry, cloned)
        }
    })?;
    let clone_and_freeze_fn = lua.create_function({
        let registry = registry.clone();
        move |lua, args: Variadic<Value>| {
            if args.is_empty() || args.len() > 2 {
                return Err(err("SharedTable.cloneAndFreeze expects 1 or 2 arguments"));
            }
            let data = checked_handle(&args[0], &registry)?;
            let deep = parse_optional_bool(args.get(1))?;
            let cloned = clone_data(&registry, &data, deep, true, &mut HashMap::new(), 0)?;
            wrapper_value(lua, &registry, cloned)
        }
    })?;
    lua.set_app_data(SharedTableMethods {
        clear: clear_fn.clone(),
        clone: clone_fn.clone(),
        clone_and_freeze: clone_and_freeze_fn.clone(),
        increment: increment_fn.clone(),
        is_frozen: is_frozen_fn.clone(),
        size: size_fn.clone(),
        update: update_fn.clone(),
    });
    lib.set("clear", clear_fn)?;
    lib.set("clone", clone_fn)?;
    lib.set("cloneAndFreeze", clone_and_freeze_fn)?;
    lib.set("increment", increment_fn)?;
    lib.set("isFrozen", is_frozen_fn)?;
    lib.set("size", size_fn)?;
    lib.set("update", update_fn)?;
    lib.set_readonly(true);
    lua.globals().set("SharedTable", lib)?;
    super::values::register_codec(
        lua,
        super::values::Codec {
            key: "$shared_table_ref",
            type_name: "SharedTable",
            decode: decode_table,
            encode: encode_table,
        },
    )?;
    super::world::register_method(ctx, "SharedTableRegistry", "GetSharedTable", registry_get);
    super::world::register_method(ctx, "SharedTableRegistry", "SetSharedTable", registry_set);
    Ok(())
}
fn registry_from_lua(lua: &Lua) -> mlua::Result<SharedTableRegistry> {
    lua.app_data_ref::<SharedTableRegistry>()
        .map(|r| r.clone())
        .ok_or_else(|| err("SharedTable session registry is missing"))
}
fn registry_get(
    lua: &Lua,
    ctx: &super::world::WorldRef,
    id: &str,
    args: MultiValue,
) -> mlua::Result<MultiValue> {
    ensure_service(ctx, id)?;
    let args: Vec<Value> = args.into_iter().collect();
    let Some(Value::String(name)) = args.first() else {
        return Err(err("GetSharedTable expects a string name"));
    };
    let name = name.as_bytes().to_vec();
    let pool = registry_from_lua(lua)?;
    let data = pool.get_registered_bytes(&name)?;
    let mut out = MultiValue::new();
    out.push_back(wrapper_value(lua, &pool, data)?);
    Ok(out)
}
fn registry_set(
    lua: &Lua,
    ctx: &super::world::WorldRef,
    id: &str,
    args: MultiValue,
) -> mlua::Result<MultiValue> {
    ensure_service(ctx, id)?;
    let args: Vec<Value> = args.into_iter().collect();
    let Some(Value::String(name)) = args.first() else {
        return Err(err("SetSharedTable expects a string name"));
    };
    let name = name.as_bytes().to_vec();
    let value = args.get(1).cloned().unwrap_or(Value::Nil);
    let pool = registry_from_lua(lua)?;
    let data = if matches!(value, Value::Nil) {
        None
    } else if let Value::UserData(u) = value {
        let h = u
            .borrow::<SharedTableHandle>()
            .map_err(|_| err("SetSharedTable expects a SharedTable"))?;
        if !pool.contains(&h.data) {
            return Err(err("SharedTable belongs to a different session pool"));
        }
        Some(h.data.clone())
    } else {
        return Err(err("SetSharedTable expects a SharedTable or nil"));
    };
    pool.set_registered_bytes(&name, data.as_ref())?;
    Ok(MultiValue::new())
}
fn ensure_service(ctx: &super::world::WorldRef, id: &str) -> mlua::Result<()> {
    let w = std::cell::RefCell::borrow(&**ctx);
    let class_name = w
        .nodes
        .class_name(id)
        .ok_or_else(|| err("SharedTableRegistry is not in this world"))?;
    if class_name != "SharedTableRegistry" {
        return Err(err(
            "SharedTableRegistry method requires SharedTableRegistry",
        ));
    }
    Ok(())
}

pub fn from_userdata(
    value: &Value,
    registry: &SharedTableRegistry,
) -> mlua::Result<SharedTableRef> {
    let Value::UserData(ud) = value else {
        return Err(err("SharedTable expected"));
    };
    let h = ud.borrow::<SharedTableHandle>()?;
    if !registry.contains(&h.data) {
        return Err(err("SharedTable belongs to a different session pool"));
    }
    Ok(h.data.clone())
}
pub fn userdata(
    lua: &Lua,
    data: SharedTableRef,
    registry: &SharedTableRegistry,
) -> mlua::Result<Value> {
    wrapper_value(lua, registry, data)
}
pub fn capture_reference(
    value: &Value,
    registry: &SharedTableRegistry,
) -> mlua::Result<Option<Json>> {
    if let Value::UserData(ud) = value {
        if let Ok(h) = ud.borrow::<SharedTableHandle>() {
            if !registry.contains(&h.data) {
                return Err(err("SharedTable belongs to a different session pool"));
            }
            return Ok(Some(json!({"$shared_table_ref":h.data.id})));
        }
    }
    Ok(None)
}
pub fn push_reference(
    lua: &Lua,
    j: &Json,
    registry: &SharedTableRegistry,
) -> mlua::Result<Option<Value>> {
    if j.get("$shared_table_ref").is_some() && j.as_object().is_none_or(|o| o.len() != 1) {
        return Err(err("invalid $shared_table_ref"));
    }
    let Some(id) = j.get("$shared_table_ref").and_then(Json::as_u64) else {
        return Ok(None);
    };
    let data = registry
        .find(id)
        .ok_or_else(|| err("SharedTable reference is outside this session pool"))?;
    Ok(Some(wrapper_value(lua, registry, data)?))
}

#[cfg(test)]
#[path = "shared_tables_tests.rs"]
mod tests;
