//! make the small startup document the official luau vm needs.
//! copy the received world without guessing missing fields.
//! session metadata has to come from the owner, otherwise leave it out.
use crate::schema::Schema;
use crate::world::{ReadOnlyField, ReadOnlyNode, WorldView};
use serde_json::{Map, Value};
use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::sync::Arc;

const MAX_NODES: usize = 20_000;
/// The received store's own limit (`world::MAX_NODES`).
const MAX_STREAMED_NODES: usize = 400_000;

/// Known session-owned facts that are not present in a network schema/world.
/// `None` means unknown and causes the field to be omitted from the VM input.
#[derive(Clone, Copy, Debug, Default)]
pub struct RuntimeSnapshotMetadata<'a> {
    pub job_id: Option<&'a str>,
    pub local_player: Option<&'a str>,
    pub initial_replication_complete: Option<bool>,
    pub class_parents: Option<&'a Value>,
    pub defaults: Option<&'a Value>,
    pub default_origins: Option<&'a Value>,
    pub script_sources: Option<&'a Value>,
    pub builtin_player_scripts: Option<&'a Value>,
    pub chat_enabled: Option<bool>,
    pub session_stats: Option<&'a Value>,
    pub input_capabilities: Option<&'a Value>,
    pub viewport: Option<&'a Value>,
    pub display: Option<&'a Value>,
    pub client_service_state: Option<&'a Value>,
}

/// Facts a network schema/world packet cannot establish on its own.
pub const UNSUPPORTED_DERIVATIONS: &[&str] = &[
    "class inheritance: the network schema has no superclass links",
    "class constructor defaults: they are not present in ordinary instance properties",
    "player identity: a replicated Player does not identify which account is local",
    "script source catalogs: source bytes are not part of the replication world snapshot",
    "script integrity/authentication values: this module does not generate them",
];

/// Assemble an engine-compatible snapshot from received data and known metadata.
///
/// The data snapshot must have a version-1 envelope and a node array. Nodes are
/// preserved byte-for-value at the JSON level, including omitted fields,
/// explicit nulls, origins, revisions, attributes, and tags. The two
/// transport-only `top_container_flags` are consumed to derive service IDs.
pub fn build_runtime_snapshot(
    schema: &Schema,
    data_snapshot: &Value,
    metadata: &RuntimeSnapshotMetadata<'_>,
) -> Result<Value, String> {
    let source = data_snapshot
        .as_object()
        .ok_or("world snapshot must be an object")?;
    if source.get("version").and_then(Value::as_u64) != Some(1) {
        return Err("unsupported or missing world snapshot version".into());
    }
    let source_nodes = source
        .get("nodes")
        .and_then(Value::as_array)
        .ok_or("world snapshot nodes must be an array")?;
    if source_nodes.len() > MAX_NODES {
        return Err("world snapshot exceeds 20000 nodes".into());
    }
    validate_sequence(source)?;
    let mut builder =
        NodeBuilder::new(schema, source_nodes.len(), source_nodes.len(), metadata.local_player)?;
    let mut seen_ids = HashSet::with_capacity(source_nodes.len());
    for source_node in source_nodes {
        builder.push_borrowed_id(source_node, &mut seen_ids)?;
    }
    drop(seen_ids);
    builder.finish(schema, source, metadata, true)
}

/// Streaming variant for a live received world: nodes are produced from the
/// view one at a time and `reduce` runs on each finished VM node before the
/// next is materialized. A caller that shares property sections with the VM
/// through a projected view drops them here, so startup never holds the
/// whole world as JSON. The node limit is the received store's own limit.
/// `type_catalogs` false omits `class_events`/`class_property_types`, which
/// only the legacy C++ host reads.
pub fn build_runtime_snapshot_from_view(
    schema: &Schema,
    view: &WorldView,
    metadata: &RuntimeSnapshotMetadata<'_>,
    type_catalogs: bool,
    mut reduce: impl FnMut(&mut Value) -> Result<(), String>,
) -> Result<Value, String> {
    let header = view.snapshot_header();
    if header.get("version").and_then(Value::as_u64) != Some(1) {
        return Err("unsupported or missing world snapshot version".into());
    }
    validate_sequence(&header)?;
    let count = view.node_count();
    if count > MAX_STREAMED_NODES {
        return Err("world snapshot exceeds 400000 nodes".into());
    }
    let mut builder = NodeBuilder::new(schema, count, count, metadata.local_player)?;
    view.for_each_snapshot_node(|node| {
        builder.push(node, &mut |finished, _| {
            reduce(finished)?;
            Ok(true)
        })
    })?;
    builder.finish(schema, &header, metadata, type_catalogs)
}

/// `build_runtime_snapshot_from_view`, where `select` also learns whether the
/// node is a top container (service root) and returns false to leave the node
/// out of `nodes`. A left-out node is still validated and still names its
/// service, so a caller whose VM reads nodes from a projected view can keep
/// only the service headers that runtime-delta binding needs.
pub fn build_runtime_snapshot_from_view_selecting(
    schema: &Schema,
    view: &WorldView,
    metadata: &RuntimeSnapshotMetadata<'_>,
    type_catalogs: bool,
    mut select: impl FnMut(&mut Value, bool) -> Result<bool, String>,
) -> Result<Value, String> {
    let header = view.snapshot_header();
    if header.get("version").and_then(Value::as_u64) != Some(1) {
        return Err("unsupported or missing world snapshot version".into());
    }
    validate_sequence(&header)?;
    let count = view.node_count();
    if count > MAX_STREAMED_NODES {
        return Err("world snapshot exceeds 400000 nodes".into());
    }
    // Selective callers (e.g. `shared_startup_snapshot`) typically retain only
    // root/service bootstrap nodes (~15-32 entries) out of tens of thousands.
    let initial_nodes_capacity = count.min(64);
    let mut builder =
        NodeBuilder::new_selecting(schema, count, initial_nodes_capacity, metadata.local_player)?;
    let mut first_error: Option<String> = None;
    view.for_each_node(|ro_node| {
        if first_error.is_some() {
            return;
        }
        if let Err(err) = builder.push_read_only_selecting(&ro_node, &mut select) {
            first_error = Some(err);
        }
    });
    if let Some(err) = first_error {
        return Err(err);
    }
    builder.shrink_excess_nodes();
    builder.finish(schema, &header, metadata, type_catalogs)
}

fn validate_sequence(source: &Map<String, Value>) -> Result<(), String> {
    if let Some(sequence) = source.get("sequence") {
        if !sequence.is_u64() {
            return Err("world snapshot sequence must be an unsigned integer".into());
        }
    }
    Ok(())
}

pub(crate) trait PropertyTypeLookup {
    fn get_type(&self, key: &str) -> Option<u8>;
}

impl PropertyTypeLookup for HashMap<String, u8> {
    #[inline]
    fn get_type(&self, key: &str) -> Option<u8> {
        self.get(key).copied()
    }
}

impl PropertyTypeLookup for HashMap<&str, u8> {
    #[inline]
    fn get_type(&self, key: &str) -> Option<u8> {
        self.get(key).copied()
    }
}

#[inline]
pub(crate) fn single_entry_object(key: &str, value: Value) -> Value {
    let mut map = Map::with_capacity(1);
    map.insert(key.to_owned(), value);
    Value::Object(map)
}

#[inline]
fn wrap_vector3(components: Value) -> Value {
    single_entry_object("$vector3", components)
}

#[inline]
pub(crate) fn may_need_cframe_wrap(value: &Value) -> bool {
    match value.as_object() {
        Some(object) => {
            !(object.len() == 1 && object.keys().next().is_some_and(|k| k.starts_with('$')))
        }
        None => false,
    }
}

#[inline]
pub(crate) const fn is_tagged_wire_type(type_id: u8) -> bool {
    matches!(
        type_id,
        1 | 4 | 5 | 6 | 15 | 23 | 24 | 25 | 26 | 40 | 50 | 53
    )
}

const KNOWN_NODE_METADATA_KEYS: &[&str] = &[
    "attributes",
    "attributes_known",
    "attributes_origin",
    "tags",
    "collection_tags",
    "collection_tags_known",
    "collection_tags_origin",
    "received_creation_complete",
    "constructor_defaults_known",
    "destroyed",
    "integrity",
];

fn make_probe_node() -> Value {
    let mut map = Map::new();
    map.insert("id".to_owned(), Value::String(String::with_capacity(32)));
    map.insert(
        "class_name".to_owned(),
        Value::String(String::with_capacity(32)),
    );
    map.insert("name".to_owned(), Value::String(String::with_capacity(32)));
    map.insert("properties".to_owned(), Value::Object(Map::new()));
    map.insert("origins".to_owned(), Value::Object(Map::new()));
    map.insert("property_revisions".to_owned(), Value::Object(Map::new()));
    Value::Object(map)
}

#[inline]
fn set_probe_string_field(map: &mut Map<String, Value>, key: &str, text: &str) {
    if let Some(Value::String(existing)) = map.get_mut(key) {
        existing.clear();
        existing.push_str(text);
    } else {
        map.insert(key.to_owned(), Value::String(text.to_owned()));
    }
}

fn prepare_probe_node(
    probe: &mut Value,
    id: &str,
    class_name: &str,
    name: &str,
    parent: ReadOnlyField<&str>,
    has_properties: bool,
) {
    if !probe.is_object() {
        *probe = make_probe_node();
    }
    let map = probe.as_object_mut().expect("probe object");
    // Strip any extra keys left behind if a prior `select` mutated the probe before returning false.
    if map.len() > 7 {
        map.retain(|k, _| {
            matches!(
                k.as_str(),
                "id" | "class_name" | "name" | "parent" | "properties" | "origins" | "property_revisions"
            )
        });
    }
    set_probe_string_field(map, "id", id);
    set_probe_string_field(map, "class_name", class_name);
    set_probe_string_field(map, "name", name);
    match parent {
        ReadOnlyField::Missing => {
            map.remove("parent");
        }
        ReadOnlyField::Null => {
            map.insert("parent".to_owned(), Value::Null);
        }
        ReadOnlyField::Value(parent_id) => {
            set_probe_string_field(map, "parent", parent_id);
        }
    }
    if has_properties {
        match map.get_mut("properties") {
            Some(Value::Object(m)) => m.clear(),
            _ => {
                map.insert("properties".to_owned(), Value::Object(Map::new()));
            }
        }
    } else {
        map.remove("properties");
    }
    for sentinel in ["origins", "property_revisions"] {
        match map.get_mut(sentinel) {
            Some(Value::Object(m)) => m.clear(),
            _ => {
                map.insert(sentinel.to_owned(), Value::Object(Map::new()));
            }
        }
    }
}

/// Per-node state shared by both builders. It owns only IDs and the output,
/// never the source document.
struct NodeBuilder<'a> {
    class_ids: HashMap<&'a str, usize>,
    class_property_types: Vec<HashMap<&'a str, u8>>,
    class_transform_flags: Vec<u8>,
    class_tagged_props: Vec<Vec<&'a str>>,
    seen_nodes: HashSet<Box<str>>,
    seen_shared_nodes: HashSet<Arc<str>>,
    local_player: Option<&'a str>,
    local_player_class: Option<String>,
    services: Map<String, Value>,
    nodes: Vec<Value>,
    scratch_probe: Value,
}

pub(crate) const CLASS_HAS_CFRAME: u8 = 1 << 0;
pub(crate) const CLASS_HAS_PV: u8 = 1 << 1;
pub(crate) const CLASS_HAS_LOWER_SIZE: u8 = 1 << 2;

pub(crate) fn class_transform_flags_for_map(types: &HashMap<String, u8>) -> u8 {
    let mut flags = 0u8;
    for (name, &type_id) in types {
        if matches!(type_id, 26 | 27 | 50 | 51 | 57) {
            flags |= CLASS_HAS_CFRAME;
        }
        if type_id == 57 && name == "ReplicationPV" {
            flags |= CLASS_HAS_PV;
        }
        if type_id == 22 && name == "size" {
            flags |= CLASS_HAS_LOWER_SIZE;
        }
    }
    flags
}

impl<'a> NodeBuilder<'a> {
    fn new(
        schema: &'a Schema,
        seen_capacity: usize,
        nodes_capacity: usize,
        local_player: Option<&'a str>,
    ) -> Result<Self, String> {
        Self::new_inner(schema, seen_capacity, nodes_capacity, local_player, false)
    }

    fn new_selecting(
        schema: &'a Schema,
        seen_capacity: usize,
        nodes_capacity: usize,
        local_player: Option<&'a str>,
    ) -> Result<Self, String> {
        Self::new_inner(schema, seen_capacity, nodes_capacity, local_player, true)
    }

    fn new_inner(
        schema: &'a Schema,
        seen_capacity: usize,
        nodes_capacity: usize,
        local_player: Option<&'a str>,
        use_shared_ids: bool,
    ) -> Result<Self, String> {
        let mut class_ids = HashMap::with_capacity(schema.classes.len());
        for (index, class) in schema.classes.iter().enumerate() {
            if class.id != index || class_ids.insert(class.name.as_str(), class.id).is_some() {
                return Err("schema class identifiers or names are ambiguous".into());
            }
        }
        validate_schema_tables(schema)?;

        let mut class_property_types = Vec::with_capacity(schema.classes.len());
        let mut class_transform_flags = Vec::with_capacity(schema.classes.len());
        let mut class_tagged_props = Vec::with_capacity(schema.classes.len());
        for class in &schema.classes {
            let prop_count = class.properties.len() + class.isr_properties.len();
            let mut fields = HashMap::with_capacity(prop_count);
            let mut flags = 0u8;
            let mut tagged = Vec::new();
            for property_id in class
                .properties
                .iter()
                .copied()
                .chain(class.isr_properties.iter().map(|&id| id as usize))
            {
                let property = &schema.properties[property_id];
                let name = property.name.as_str();
                let type_id = property.type_id;
                if matches!(type_id, 26 | 27 | 50 | 51 | 57) {
                    flags |= CLASS_HAS_CFRAME;
                }
                if type_id == 57 && name == "ReplicationPV" {
                    flags |= CLASS_HAS_PV;
                }
                if type_id == 22 && name == "size" {
                    flags |= CLASS_HAS_LOWER_SIZE;
                }
                if is_tagged_wire_type(type_id) {
                    tagged.push(name);
                }
                fields.insert(name, type_id);
            }
            class_property_types.push(fields);
            class_transform_flags.push(flags);
            class_tagged_props.push(tagged);
        }
        Ok(Self {
            class_ids,
            class_property_types,
            class_transform_flags,
            class_tagged_props,
            seen_nodes: HashSet::new(),
            seen_shared_nodes: if use_shared_ids {
                HashSet::with_capacity(seen_capacity)
            } else {
                HashSet::new()
            },
            local_player,
            local_player_class: None,
            services: Map::new(),
            nodes: Vec::with_capacity(nodes_capacity),
            scratch_probe: if use_shared_ids {
                make_probe_node()
            } else {
                Value::Null
            },
        })
    }

    fn shrink_excess_nodes(&mut self) {
        if self.nodes.capacity() > 64 && self.nodes.capacity() > self.nodes.len().saturating_mul(2)
        {
            self.nodes.shrink_to_fit();
        }
    }

    fn register_top_container_flags(
        &mut self,
        flags: &Value,
        class_id: Option<usize>,
        class_name: &str,
        id: &str,
    ) -> Result<(), String> {
        let pair = flags
            .as_array()
            .filter(|values| values.len() == 2)
            .ok_or("top-container flags must be a pair of booleans")?;
        if !pair.iter().all(Value::is_boolean) {
            return Err("top-container flags must be a pair of booleans".into());
        }
        if class_id.is_none() {
            return Err("top container class is absent from the network schema".into());
        }
        if self
            .services
            .insert(class_name.to_owned(), Value::String(id.to_owned()))
            .is_some()
        {
            return Err("multiple top containers have the same service class".into());
        }
        Ok(())
    }

    fn push_borrowed_id(
        &mut self,
        source_node: &'a Value,
        seen_ids: &mut HashSet<&'a str>,
    ) -> Result<(), String> {
        let object = source_node.as_object().ok_or("world node must be an object")?;
        let id = object
            .get("id")
            .and_then(Value::as_str)
            .filter(|id| !id.is_empty())
            .ok_or("world node id must be a non-empty string")?;
        let class_name = object
            .get("class_name")
            .and_then(Value::as_str)
            .filter(|name| !name.is_empty())
            .ok_or("world node class_name must be a non-empty string")?;
        if id.len() > 256 || class_name.len() > 256 {
            return Err("world node id or class_name exceeds 256 bytes".into());
        }
        if !seen_ids.insert(id) {
            return Err("world snapshot contains duplicate node IDs".into());
        }
        self.push_validated_node(source_node.clone(), id, class_name, &mut |_, _| Ok(true))
    }

    fn push(
        &mut self,
        node: Value,
        reduce: &mut dyn FnMut(&mut Value, bool) -> Result<bool, String>,
    ) -> Result<(), String> {
        let (id_ok, class_ok) = {
            let object = node.as_object().ok_or("world node must be an object")?;
            let id = object
                .get("id")
                .and_then(Value::as_str)
                .filter(|id| !id.is_empty())
                .ok_or("world node id must be a non-empty string")?;
            let class_name = object
                .get("class_name")
                .and_then(Value::as_str)
                .filter(|name| !name.is_empty())
                .ok_or("world node class_name must be a non-empty string")?;
            if id.len() > 256 || class_name.len() > 256 {
                return Err("world node id or class_name exceeds 256 bytes".into());
            }
            if self.seen_nodes.contains(id) {
                return Err("world snapshot contains duplicate node IDs".into());
            }
            self.seen_nodes.insert(id.into());
            (id.to_owned(), class_name.to_owned())
        };
        self.push_validated_node(node, &id_ok, &class_ok, reduce)
    }

    fn push_validated_node(
        &mut self,
        mut node: Value,
        id: &str,
        class_name: &str,
        reduce: &mut dyn FnMut(&mut Value, bool) -> Result<bool, String>,
    ) -> Result<(), String> {
        let (class_id, name_to_insert, has_top_container_flags) = {
            let object = node.as_object().ok_or("world node must be an object")?;
            let properties = match object.get("properties") {
                None => None,
                Some(Value::Object(properties)) => Some(properties),
                Some(_) => {
                    return Err("world node properties must be an object when present".into())
                }
            };
            if object
                .get("parent")
                .is_some_and(|parent| !parent.is_null() && !parent.is_string())
            {
                return Err("world node parent must be a string or null".into());
            }
            for field in ["origins", "attributes", "property_revisions"] {
                if object.get(field).is_some_and(|value| !value.is_object()) {
                    return Err(format!("world node {field} must be an object when present"));
                }
            }
            let name_to_insert = match object.get("name") {
                Some(Value::String(name)) => {
                    if name.len() > 256 {
                        return Err("world node name exceeds 256 bytes".into());
                    }
                    None
                }
                Some(_) => return Err("world node name must be a string when present".into()),
                None => {
                    let derived = match properties.and_then(|fields| fields.get("Name")) {
                        None => class_name.to_owned(),
                        Some(Value::String(name)) => name.clone(),
                        Some(Value::Object(encoded))
                            if encoded.len() == 1 && encoded.contains_key("$bytes_hex") =>
                        {
                            let hex = encoded["$bytes_hex"]
                                .as_str()
                                .ok_or("encoded Name bytes must be hexadecimal text")?;
                            decode_name_hex(hex)?
                        }
                        Some(_) => {
                            return Err("world Name property must be a string when present".into())
                        }
                    };
                    if derived.len() > 256 {
                        return Err("world node name exceeds 256 bytes".into());
                    }
                    Some(derived)
                }
            };
            if self.local_player == Some(id) {
                self.local_player_class = Some(class_name.to_owned());
            }

            let class_id = self.class_ids.get(class_name).copied();
            let has_flags = if let Some(flags) = object.get("top_container_flags") {
                let flags_cloned = flags.clone();
                self.register_top_container_flags(&flags_cloned, class_id, class_name, id)?;
                true
            } else {
                false
            };
            (class_id, name_to_insert, has_flags)
        };

        let prop_types = class_id.map(|cid| &self.class_property_types[cid]);
        let class_flags = class_id
            .map(|cid| self.class_transform_flags[cid])
            .unwrap_or(CLASS_HAS_CFRAME | CLASS_HAS_PV | CLASS_HAS_LOWER_SIZE);
        normalize_node_values_with_flags(&mut node, prop_types, class_flags)?;
        // This is transport metadata used above, not an Instance field or
        // property. Keep the parsed WorldStore intact while producing the VM
        // representation expected by the existing native host.
        if has_top_container_flags || name_to_insert.is_some() {
            if let Some(object) = node.as_object_mut() {
                if has_top_container_flags {
                    object.remove("top_container_flags");
                }
                if let Some(name) = name_to_insert {
                    object.insert("name".into(), Value::String(name));
                }
            }
        }
        if reduce(&mut node, has_top_container_flags)? {
            self.nodes.push(node);
        }
        Ok(())
    }

    /// Evaluate `select` against a lightweight reusable header first, validating
    /// `ro_node` directly on its packed representation so non-selected nodes
    /// never unpack property/metadata maps or construct normalized JSON trees.
    fn push_read_only_selecting(
        &mut self,
        ro_node: &ReadOnlyNode,
        select: &mut dyn FnMut(&mut Value, bool) -> Result<bool, String>,
    ) -> Result<(), String> {
        let id = ro_node.id();
        let class_name = ro_node.class_name();
        if id.is_empty() {
            return Err("world node id must be a non-empty string".into());
        }
        if class_name.is_empty() {
            return Err("world node class_name must be a non-empty string".into());
        }
        if id.len() > 256 || class_name.len() > 256 {
            return Err("world node id or class_name exceeds 256 bytes".into());
        }
        if !self.seen_shared_nodes.insert(ro_node.shared_id()) {
            return Err("world snapshot contains duplicate node IDs".into());
        }

        let (has_properties, prop_count) = match ro_node.properties_len() {
            ReadOnlyField::Missing => (false, 0usize),
            ReadOnlyField::Null => {
                return Err("world node properties must be an object when present".into());
            }
            ReadOnlyField::Value(len) => (true, len),
        };
        for field in ["origins", "attributes", "property_revisions"] {
            match ro_node.metadata_section(field) {
                ReadOnlyField::Missing | ReadOnlyField::Value(Value::Object(_)) => {}
                ReadOnlyField::Null | ReadOnlyField::Value(_) => {
                    return Err(format!("world node {field} must be an object when present"));
                }
            }
        }

        let resolved_name: Cow<'_, str> = match ro_node.name() {
            ReadOnlyField::Value(name) => {
                if name.len() > 256 {
                    return Err("world node name exceeds 256 bytes".into());
                }
                Cow::Borrowed(name)
            }
            ReadOnlyField::Null => {
                return Err("world node name must be a string when present".into());
            }
            ReadOnlyField::Missing => {
                let derived = if prop_count == 0 {
                    Cow::Borrowed(class_name)
                } else {
                    match ro_node.property("Name") {
                        None => Cow::Borrowed(class_name),
                        Some(Value::String(name)) => Cow::Owned(name),
                        Some(Value::Object(encoded))
                            if encoded.len() == 1 && encoded.contains_key("$bytes_hex") =>
                        {
                            let hex = encoded["$bytes_hex"]
                                .as_str()
                                .ok_or("encoded Name bytes must be hexadecimal text")?;
                            Cow::Owned(decode_name_hex(hex)?)
                        }
                        Some(_) => {
                            return Err("world Name property must be a string when present".into());
                        }
                    }
                };
                if derived.len() > 256 {
                    return Err("world node name exceeds 256 bytes".into());
                }
                derived
            }
        };

        if self.local_player == Some(id) {
            self.local_player_class = Some(class_name.to_owned());
        }
        let class_id = self.class_ids.get(class_name).copied();
        let has_top_container_flags = if let Some(flags) = ro_node.record_field("top_container_flags")
        {
            self.register_top_container_flags(&flags, class_id, class_name, id)?;
            true
        } else {
            false
        };

        if prop_count > 0 {
            let tagged_slice = class_id.map(|cid| self.class_tagged_props[cid].as_slice());
            validate_read_only_node_values(ro_node, tagged_slice, None)?;
        }

        let parent_field = ro_node.parent();
        prepare_probe_node(
            &mut self.scratch_probe,
            id,
            class_name,
            &resolved_name,
            parent_field.clone(),
            has_properties,
        );
        let selected = select(&mut self.scratch_probe, has_top_container_flags)?;
        if !selected {
            return Ok(());
        }

        let Some(probe_obj) = self.scratch_probe.as_object() else {
            let taken = std::mem::replace(&mut self.scratch_probe, make_probe_node());
            self.nodes.push(taken);
            return Ok(());
        };
        let keep_props = has_properties && probe_obj.contains_key("properties");
        let keep_origins = probe_obj.contains_key("origins");
        let keep_revs = probe_obj.contains_key("property_revisions");

        // Fast path for `shared_startup_snapshot`: `select` stripped all three
        // heavy property/provenance sections, so only the compact header and
        // non-stripped metadata fields are needed.
        if !keep_props && !keep_origins && !keep_revs {
            let mut taken = std::mem::replace(&mut self.scratch_probe, make_probe_node());
            let obj = taken.as_object_mut().expect("probe object");
            for &key in KNOWN_NODE_METADATA_KEYS {
                if !obj.contains_key(key) {
                    if let Some(val) = ro_node.record_field(key) {
                        obj.insert(key.to_owned(), val);
                    }
                }
            }
            self.nodes.push(taken);
            return Ok(());
        }

        // Full materialization for only the selected node(s).
        let mut full_map = Map::new();
        full_map.insert("id".to_owned(), Value::String(id.to_owned()));
        full_map.insert(
            "class_name".to_owned(),
            Value::String(class_name.to_owned()),
        );
        full_map.insert(
            "name".to_owned(),
            Value::String(resolved_name.into_owned()),
        );
        match parent_field {
            ReadOnlyField::Missing => {}
            ReadOnlyField::Null => {
                full_map.insert("parent".to_owned(), Value::Null);
            }
            ReadOnlyField::Value(parent_id) => {
                full_map.insert("parent".to_owned(), Value::String(parent_id.to_owned()));
            }
        }
        if let ReadOnlyField::Value(props) = ro_node.properties() {
            full_map.insert("properties".to_owned(), Value::Object(props));
        }
        for section in ["origins", "property_revisions"] {
            if let ReadOnlyField::Value(val) = ro_node.metadata_section(section) {
                full_map.insert(section.to_owned(), val);
            }
        }
        for &key in KNOWN_NODE_METADATA_KEYS {
            if let Some(val) = ro_node.record_field(key) {
                full_map.insert(key.to_owned(), val);
            }
        }
        let mut full_node = Value::Object(full_map);
        let prop_types = class_id.map(|cid| &self.class_property_types[cid]);
        let class_flags = class_id
            .map(|cid| self.class_transform_flags[cid])
            .unwrap_or(CLASS_HAS_CFRAME | CLASS_HAS_PV | CLASS_HAS_LOWER_SIZE);
        normalize_node_values_with_flags(&mut full_node, prop_types, class_flags)?;

        // Reconcile any edits `select` performed on `scratch_probe`.
        if let (Some(full_obj), Some(probe_obj)) =
            (full_node.as_object_mut(), self.scratch_probe.as_object())
        {
            if !keep_props {
                full_obj.remove("properties");
            } else if let Some(p) = probe_obj.get("properties") {
                if !p.as_object().is_some_and(Map::is_empty) {
                    full_obj.insert("properties".to_owned(), p.clone());
                }
            }
            if !keep_origins {
                full_obj.remove("origins");
            } else if let Some(o) = probe_obj.get("origins") {
                if !o.as_object().is_some_and(Map::is_empty) {
                    full_obj.insert("origins".to_owned(), o.clone());
                }
            }
            if !keep_revs {
                full_obj.remove("property_revisions");
            } else if let Some(r) = probe_obj.get("property_revisions") {
                if !r.as_object().is_some_and(Map::is_empty) {
                    full_obj.insert("property_revisions".to_owned(), r.clone());
                }
            }
            if !probe_obj.contains_key("parent") {
                full_obj.remove("parent");
            }
            for (k, v) in probe_obj {
                if matches!(
                    k.as_str(),
                    "properties" | "origins" | "property_revisions"
                ) {
                    continue;
                }
                if full_obj.get(k) != Some(v) {
                    full_obj.insert(k.clone(), v.clone());
                }
            }
        }
        self.nodes.push(full_node);
        Ok(())
    }

    fn finish(
        self,
        schema: &Schema,
        source: &Map<String, Value>,
        metadata: &RuntimeSnapshotMetadata<'_>,
        type_catalogs: bool,
    ) -> Result<Value, String> {
        let Self {
            nodes,
            services,
            local_player_class,
            class_ids,
            class_property_types,
            class_transform_flags,
            class_tagged_props,
            seen_nodes,
            seen_shared_nodes,
            scratch_probe,
            ..
        } = self;
        // Release builder lookup tables before allocating output catalogs.
        drop((
            class_ids,
            class_property_types,
            class_transform_flags,
            class_tagged_props,
            seen_nodes,
            seen_shared_nodes,
            scratch_probe,
        ));
        if let Some(local_player) = metadata.local_player {
            if local_player.is_empty() {
                return Err("local_player must be a non-empty instance ID".into());
            }
            if local_player_class.is_some_and(|class_name| class_name != "Player") {
                return Err("local_player references a non-Player instance".into());
            }
        }
        let mut output = Map::with_capacity(24);
        output.insert("version".into(), Value::from(1));
        if crate::lightweight::enabled() {
            output.insert("lightweight_assets".into(), Value::Bool(true));
        }
        if let Some(sequence) = source.get("sequence") {
            output.insert("sequence".into(), sequence.clone());
        }
        output.insert("nodes".into(), Value::Array(nodes));
        output.insert("services".into(), Value::Object(services));

        insert_optional_string(&mut output, "job_id", metadata.job_id)?;
        insert_optional_string(&mut output, "local_player", metadata.local_player)?;
        if let Some(value) = metadata.initial_replication_complete {
            output.insert("initial_replication_complete".into(), Value::Bool(value));
        }
        if let Some(value) = metadata.chat_enabled {
            output.insert("chat_enabled".into(), Value::Bool(value));
        }
        insert_optional_object(&mut output, "class_parents", metadata.class_parents)?;
        insert_optional_object(&mut output, "defaults", metadata.defaults)?;
        insert_optional_object(&mut output, "default_origins", metadata.default_origins)?;
        insert_optional_object(&mut output, "script_sources", metadata.script_sources)?;
        insert_optional_array(
            &mut output,
            "builtin_player_scripts",
            metadata.builtin_player_scripts,
        )?;
        insert_optional_object(&mut output, "session_stats", metadata.session_stats)?;
        insert_optional_object(
            &mut output,
            "input_capabilities",
            metadata.input_capabilities,
        )?;
        insert_optional_object(&mut output, "viewport", metadata.viewport)?;
        insert_optional_object(&mut output, "display", metadata.display)?;
        insert_optional_object(
            &mut output,
            "client_service_state",
            metadata.client_service_state,
        )?;

        let mut class_events = type_catalogs.then(|| Map::with_capacity(schema.classes.len()));
        let mut class_event_signatures = Map::with_capacity(schema.classes.len());
        let mut class_property_types =
            type_catalogs.then(|| Map::with_capacity(schema.classes.len()));
        for class in &schema.classes {
            let mut event_signatures = Map::with_capacity(class.events.len());
            for event_id in &class.events {
                let event = &schema.events[*event_id];
                let args = event
                    .arguments
                    .iter()
                    .map(|argument| Value::from(argument.type_id))
                    .collect();
                event_signatures.insert(event.name.clone(), Value::Array(args));
            }
            class_event_signatures.insert(class.name.clone(), Value::Object(event_signatures));

            if let (Some(events_out), Some(props_out)) =
                (&mut class_events, &mut class_property_types)
            {
                let event_names = class
                    .events
                    .iter()
                    .map(|event_id| Value::String(schema.events[*event_id].name.clone()))
                    .collect();
                let mut property_types =
                    Map::with_capacity(class.properties.len() + class.isr_properties.len());
                for property_id in class
                    .properties
                    .iter()
                    .copied()
                    .chain(class.isr_properties.iter().map(|&id| id as usize))
                {
                    let property = &schema.properties[property_id];
                    property_types.insert(property.name.clone(), Value::from(property.type_id));
                }
                events_out.insert(class.name.clone(), Value::Array(event_names));
                props_out.insert(class.name.clone(), Value::Object(property_types));
            }
        }
        if let Some(class_events) = class_events {
            output.insert("class_events".into(), Value::Object(class_events));
        }
        output.insert(
            "class_event_signatures".into(),
            Value::Object(class_event_signatures),
        );
        if let Some(class_property_types) = class_property_types {
            output.insert(
                "class_property_types".into(),
                Value::Object(class_property_types),
            );
        }
        Ok(Value::Object(output))
    }
}

fn hex_nibble(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

pub fn decode_name_hex(hex: &str) -> Result<String, String> {
    if hex.len() % 2 != 0 {
        return Err("encoded Name bytes are invalid hexadecimal text".into());
    }
    let mut bytes = Vec::with_capacity(hex.len() / 2);
    for pair in hex.as_bytes().chunks_exact(2) {
        let (Some(high), Some(low)) = (hex_nibble(pair[0]), hex_nibble(pair[1])) else {
            return Err("encoded Name bytes are invalid hexadecimal text".into());
        };
        bytes.push((high << 4) | low);
    }
    Ok(match String::from_utf8(bytes) {
        Ok(text) => text,
        Err(error) => String::from_utf8_lossy(error.as_bytes()).into_owned(),
    })
}

pub fn normalize_node_values(
    node: &mut Value,
    property_types: Option<&HashMap<String, u8>>,
) -> Result<(), String> {
    normalize_node_values_with_flags(
        node,
        property_types,
        CLASS_HAS_CFRAME | CLASS_HAS_PV | CLASS_HAS_LOWER_SIZE,
    )
}

pub(crate) fn normalize_node_values_with_flags<T: PropertyTypeLookup>(
    node: &mut Value,
    property_types: Option<&T>,
    class_flags: u8,
) -> Result<(), String> {
    let (has_cframe_key, has_pv_key, has_size_lower, has_size_upper) = {
        let Some(properties) = node.get_mut("properties").and_then(Value::as_object_mut) else {
            return Ok(());
        };
        if properties.is_empty() {
            return Ok(());
        }
        let check_cframe = property_types.is_some() && (class_flags & CLASS_HAS_CFRAME != 0);
        let mut has_cframe_key = false;
        let mut has_pv_key = false;
        let mut has_size_lower = false;
        let mut has_size_upper = false;
        for (name, value) in properties.iter_mut() {
            validate_tagged_property_value(name, value)?;
            match name.as_str() {
                "CFrame" => has_cframe_key = true,
                "ReplicationPV" => has_pv_key = true,
                "size" => has_size_lower = true,
                "Size" => has_size_upper = true,
                _ => {}
            }
            if check_cframe && may_need_cframe_wrap(value) {
                if let Some(type_id @ (26 | 27 | 50 | 51 | 57)) =
                    property_types.and_then(|types| types.get_type(name))
                {
                    normalize_cframe_in_place(value, type_id);
                }
            }
        }
        (has_cframe_key, has_pv_key, has_size_lower, has_size_upper)
    };

    if has_pv_key {
        let properties = node.get("properties").and_then(Value::as_object).unwrap();
        if let Some(pv) = properties.get("ReplicationPV") {
            for key in ["AssemblyLinearVelocity", "AssemblyAngularVelocity"] {
                received_velocity(pv, key)?;
            }
        }
    }

    let derived_size = if has_size_lower
        && !has_size_upper
        && (class_flags & CLASS_HAS_LOWER_SIZE != 0)
        && property_types.and_then(|types| types.get_type("size")) == Some(22)
    {
        node.get("properties")
            .and_then(Value::as_object)
            .and_then(|p| p.get("size"))
            .cloned()
    } else {
        None
    };
    if let Some(size) = derived_size {
        node["properties"]["Size"] = size;
        set_node_metadata(
            node,
            "origins",
            "Size",
            Value::String("derived_received".into()),
        )?;
        let revision = node
            .get("property_revisions")
            .and_then(|v| v.get("size"))
            .cloned()
            .unwrap_or_else(|| Value::from(0));
        set_node_metadata(node, "property_revisions", "Size", revision)?;
    }

    if !has_cframe_key && !has_pv_key {
        return Ok(());
    }

    let frame_name = {
        let properties = node.get("properties").and_then(Value::as_object).unwrap();
        let cframe = has_cframe_key
            .then(|| properties.get("CFrame"))
            .flatten()
            .filter(|frame| frame_position(frame).is_some());
        let replication_pv = has_pv_key
            .then(|| properties.get("ReplicationPV"))
            .flatten()
            .filter(|frame| frame_position(frame).is_some());
        match (cframe, replication_pv) {
            (Some(_), Some(_)) => {
                let cframe_revision = node_revision(node, "CFrame")?;
                let replication_revision = node_revision(node, "ReplicationPV")?;
                Some(if replication_revision > cframe_revision {
                    "ReplicationPV"
                } else {
                    "CFrame"
                })
            }
            (Some(_), None) => Some("CFrame"),
            (None, Some(_)) => Some("ReplicationPV"),
            (None, None) => None,
        }
    };
    if let Some(frame_name) = frame_name {
        let (derived_cframe, derived_position, revision) = {
            let properties = node.get("properties").and_then(Value::as_object).unwrap();
            let frame = &properties[frame_name];
            let pos_ref = frame_position(frame).ok_or("received CFrame position is malformed")?;
            validate_vector3(pos_ref, "received CFrame position")?;
            let revision = node_revision(node, frame_name)?;
            let update_position = !properties.contains_key("Position")
                || node_revision(node, "Position")? <= revision;
            let derived_position = update_position.then(|| wrap_vector3(pos_ref.clone()));
            let derived_cframe = (frame_name == "ReplicationPV").then(|| {
                let type_id = property_types
                    .and_then(|types| types.get_type(frame_name))
                    .unwrap_or(57);
                normalize_cframe(frame, type_id)
            });
            (derived_cframe, derived_position, revision)
        };
        if let Some(cframe) = derived_cframe {
            node["properties"]["CFrame"] = cframe;
            set_node_metadata(
                node,
                "origins",
                "CFrame",
                Value::String("derived_received".into()),
            )?;
            set_node_metadata(node, "property_revisions", "CFrame", Value::from(revision))?;
        }
        if let Some(position) = derived_position {
            node["properties"]["Position"] = position;
            set_node_metadata(
                node,
                "origins",
                "Position",
                Value::String("derived_received".into()),
            )?;
            set_node_metadata(
                node,
                "property_revisions",
                "Position",
                Value::from(revision),
            )?;
        }
    }

    let velocity_updates = if has_pv_key {
        if let Some(pv) = node
            .get("properties")
            .and_then(Value::as_object)
            .and_then(|p| p.get("ReplicationPV"))
        {
            let inner = pv.get("$cframe").unwrap_or(pv);
            if let Some(velocities) = inner.get("decoded_velocities").filter(|v| !v.is_null()) {
                let values = velocities
                    .as_array()
                    .filter(|v| v.len() == 2)
                    .ok_or("received PV velocities must contain two vectors")?;
                validate_vector3(&values[0], "received PV velocity")?;
                validate_vector3(&values[1], "received PV velocity")?;
                let revision = node_revision(node, "ReplicationPV")?;
                let properties = node.get("properties").and_then(Value::as_object).unwrap();
                let mut updates: [Option<(&'static str, Value)>; 4] = [None, None, None, None];
                for (slot, (key, idx)) in updates.iter_mut().zip([
                    ("AssemblyLinearVelocity", 0usize),
                    ("Velocity", 0usize),
                    ("AssemblyAngularVelocity", 1usize),
                    ("RotVelocity", 1usize),
                ]) {
                    if !properties.contains_key(key) || node_revision(node, key)? < revision {
                        *slot = Some((key, wrap_vector3(values[idx].clone())));
                    }
                }
                Some((revision, updates))
            } else {
                None
            }
        } else {
            None
        }
    } else {
        None
    };
    if let Some((revision, updates)) = velocity_updates {
        for (key, value) in updates.into_iter().flatten() {
            node["properties"][key] = value;
            set_node_metadata(
                node,
                "origins",
                key,
                Value::String("derived_received".into()),
            )?;
            set_node_metadata(node, "property_revisions", key, Value::from(revision))?;
        }
    }
    Ok(())
}

pub(crate) fn received_velocity(pv: &Value, key: &str) -> Result<Option<Value>, String> {
    let index = match key {
        "AssemblyLinearVelocity" | "Velocity" => 0,
        "AssemblyAngularVelocity" | "RotVelocity" => 1,
        _ => return Ok(None),
    };
    let pv = pv.get("$cframe").unwrap_or(pv);
    let Some(velocities) = pv.get("decoded_velocities").filter(|v| !v.is_null()) else { return Ok(None); };
    let values = velocities.as_array().filter(|v| v.len() == 2)
        .ok_or("received PV velocities must contain two vectors")?;
    validate_vector3(&values[index], "received PV velocity")?;
    Ok(Some(wrap_vector3(values[index].clone())))
}

fn projected_velocity(node: &ReadOnlyNode, key: &str) -> Result<Option<(Value, u64)>, String> {
    if !matches!(key, "AssemblyLinearVelocity" | "Velocity" | "AssemblyAngularVelocity" | "RotVelocity") { return Ok(None); }
    let Some(pv) = node.property("ReplicationPV") else { return Ok(None); };
    let revision = projected_revision(node, "ReplicationPV")?;
    if node.property(key).is_some() && projected_revision(node, key)? >= revision { return Ok(None); }
    Ok(received_velocity(&pv, key)?.map(|value| (value, revision)))
}

/// Validate the value-dependent parts of runtime normalization directly from
/// borrowed property/metadata maps. This lets shared-create compaction validate
/// without cloning the received property tree.
pub fn validate_normalized_node_values(
    properties: &Map<String, Value>,
    revisions: Option<&Map<String, Value>>,
    default_revision: Option<u64>,
) -> Result<(), String> {
    if properties.is_empty() {
        return Ok(());
    }
    validate_tagged_property_values(properties)?;
    if let Some(pv) = properties.get("ReplicationPV") {
        for key in ["AssemblyLinearVelocity", "AssemblyAngularVelocity"] {
            received_velocity(pv, key)?;
        }
    }
    let cframe = properties
        .get("CFrame")
        .filter(|v| frame_position(v).is_some());
    let replication = properties
        .get("ReplicationPV")
        .filter(|v| frame_position(v).is_some());
    let revision = |key: &str| -> Result<u64, String> {
        match revisions.and_then(|map| map.get(key)) {
            None => Ok(if properties.contains_key(key) {
                default_revision.unwrap_or(0)
            } else {
                0
            }),
            Some(value) => value
                .as_u64()
                .ok_or_else(|| format!("property revision for {key} must be unsigned")),
        }
    };
    let winner = match (cframe, replication) {
        (Some(_), Some(_)) => Some(if revision("ReplicationPV")? > revision("CFrame")? {
            "ReplicationPV"
        } else {
            "CFrame"
        }),
        (Some(_), None) => Some("CFrame"),
        (None, Some(_)) => Some("ReplicationPV"),
        (None, None) => None,
    };
    if let Some(winner) = winner {
        let winner_revision = revision(winner)?;
        let frame = if winner == "ReplicationPV" {
            replication.unwrap()
        } else {
            cframe.unwrap()
        };
        let position = frame_position(frame).ok_or("received CFrame position is malformed")?;
        validate_vector3(position, "received CFrame position")?;
        if !properties.contains_key("Position") || revision("Position")? <= winner_revision {
            // Position alias construction cannot fail after vector validation.
        }
    }
    Ok(())
}

/// Validate normalized node values directly against a packed `ReadOnlyNode`
/// without unpacking its full property or metadata maps.
pub(crate) fn validate_read_only_node_values(
    node: &ReadOnlyNode,
    tagged_props: Option<&[&str]>,
    default_revision: Option<u64>,
) -> Result<(), String> {
    match tagged_props {
        Some(names) => {
            for &prop_name in names {
                if let Some(value) = node.property(prop_name) {
                    validate_tagged_property_value(prop_name, &value)?;
                }
            }
        }
        None => {
            if let ReadOnlyField::Value(props) = node.properties() {
                validate_tagged_property_values(&props)?;
            }
        }
    }
    let replication = node.property("ReplicationPV");
    if let Some(pv) = &replication {
        for key in ["AssemblyLinearVelocity", "AssemblyAngularVelocity"] {
            received_velocity(pv, key)?;
        }
    }
    let cframe = node.property("CFrame");
    let cf_pos = cframe.as_ref().and_then(frame_position);
    let rp_pos = replication.as_ref().and_then(frame_position);
    let rev_for = |key: &str, has_prop: bool| -> Result<u64, String> {
        match node.metadata_field("property_revisions", key) {
            None => Ok(if has_prop {
                default_revision.or_else(|| node.created_sequence()).unwrap_or(0)
            } else {
                0
            }),
            Some(value) => value
                .as_u64()
                .ok_or_else(|| format!("property revision for {key} must be unsigned")),
        }
    };
    let winner = match (cf_pos, rp_pos) {
        (Some(cf_p), Some(rp_p)) => {
            let rp_rev = rev_for("ReplicationPV", true)?;
            let cf_rev = rev_for("CFrame", true)?;
            if rp_rev > cf_rev {
                Some(("ReplicationPV", rp_p, rp_rev))
            } else {
                Some(("CFrame", cf_p, cf_rev))
            }
        }
        (Some(cf_p), None) => Some(("CFrame", cf_p, rev_for("CFrame", true)?)),
        (None, Some(rp_p)) => Some(("ReplicationPV", rp_p, rev_for("ReplicationPV", true)?)),
        (None, None) => None,
    };
    if let Some((_, position, winner_revision)) = winner {
        validate_vector3(position, "received CFrame position")?;
        if let Some(pos_rev_val) = node.metadata_field("property_revisions", "Position") {
            let pos_rev = pos_rev_val
                .as_u64()
                .ok_or_else(|| "property revision for Position must be unsigned".to_owned())?;
            let _ = pos_rev <= winner_revision;
        }
    }
    Ok(())
}

/// Read one engine-projected property without unpacking or retaining the
/// node's complete property map. The full snapshot normalizer above remains
/// the parity reference for explicit export paths.
pub fn project_node_property(
    node: &ReadOnlyNode,
    property_types: Option<&HashMap<String, u8>>,
    key: &str,
) -> Result<Option<Value>, String> {
    if let Some((value, _)) = projected_velocity(node, key)? { return Ok(Some(value)); }
    let raw = |name: &str| node.property(name);
    if key == "Size"
        && raw("Size").is_none()
        && property_types.and_then(|types| types.get("size")) == Some(&22)
    {
        return Ok(raw("size"));
    }
    if key != "Position" && key != "CFrame" {
        return Ok(raw(key).map(|mut value| {
            if may_need_cframe_wrap(&value) {
                if let Some(type_id @ (27 | 51 | 57)) =
                    property_types.and_then(|types| types.get(key)).copied()
                {
                    normalize_cframe_in_place(&mut value, type_id);
                }
            }
            value
        }));
    }
    let cframe = raw("CFrame");
    let replication = raw("ReplicationPV");
    let cf_valid = cframe.as_ref().is_some_and(|v| frame_position(v).is_some());
    let rp_valid = replication
        .as_ref()
        .is_some_and(|v| frame_position(v).is_some());
    let cf_rev = projected_revision_known(node, "CFrame", cframe.is_some())?;
    let rp_rev = projected_revision_known(node, "ReplicationPV", replication.is_some())?;
    let winner = match (cf_valid, rp_valid) {
        (true, true) => Some(if rp_rev > cf_rev {
            "ReplicationPV"
        } else {
            "CFrame"
        }),
        (true, false) => Some("CFrame"),
        (false, true) => Some("ReplicationPV"),
        _ => None,
    };
    if key == "Position" {
        let existing_position = raw("Position");
        if let Some(winner_name) = winner {
            let revision = if winner_name == "ReplicationPV" {
                rp_rev
            } else {
                cf_rev
            };
            if existing_position.is_none()
                || projected_revision_known(node, "Position", true)? <= revision
            {
                let value = if winner_name == "ReplicationPV" {
                    replication.as_ref().unwrap()
                } else {
                    cframe.as_ref().unwrap()
                };
                let position =
                    frame_position(value).ok_or("received CFrame position is malformed")?;
                validate_vector3(position, "received CFrame position")?;
                return Ok(Some(wrap_vector3(position.clone())));
            }
        }
        return Ok(existing_position.map(|mut value| {
            if let Some(type_id @ (27 | 51 | 57)) =
                property_types.and_then(|types| types.get(key)).copied()
            {
                normalize_cframe_in_place(&mut value, type_id);
            }
            value
        }));
    }
    if winner == Some("ReplicationPV") {
        let frame = replication.as_ref().unwrap();
        let type_id = property_types
            .and_then(|types| types.get("ReplicationPV"))
            .copied()
            .unwrap_or(57);
        return Ok(Some(normalize_cframe(frame, type_id)));
    }
    Ok(cframe.map(|mut value| {
        if let Some(type_id @ (27 | 51 | 57)) =
            property_types.and_then(|types| types.get(key)).copied()
        {
            normalize_cframe_in_place(&mut value, type_id);
        }
        value
    }))
}

pub fn project_node_origin(
    node: &ReadOnlyNode,
    property_types: Option<&HashMap<String, u8>>,
    key: &str,
) -> Result<Option<Value>, String> {
    if projected_velocity(node, key)?.is_some() {
        return Ok(Some(Value::String("derived_received".into())));
    }
    if key == "Size"
        && node.property("Size").is_none()
        && property_types.and_then(|types| types.get("size")) == Some(&22)
        && node.property("size").is_some()
    {
        return Ok(Some(Value::String("derived_received".into())));
    }
    if key == "CFrame" || key == "Position" {
        let winner = projected_frame_winner(node)?;
        if key == "CFrame" && winner == Some("ReplicationPV") {
            return Ok(Some(Value::String("derived_received".into())));
        }
        if key == "Position" && winner.is_some() {
            let revision = projected_revision(node, winner.unwrap())?;
            if node.property("Position").is_none()
                || projected_revision_known(node, "Position", true)? <= revision
            {
                return Ok(Some(Value::String("derived_received".into())));
            }
        }
    }
    if let Some(value) = node.metadata_field("origins", key) {
        return Ok(Some(value));
    }
    if node.created_sequence().is_some() && node.property(key).is_some() {
        return Ok(Some(Value::String("received".into())));
    }
    Ok(None)
}

pub fn project_node_revision(
    node: &ReadOnlyNode,
    property_types: Option<&HashMap<String, u8>>,
    key: &str,
) -> Result<Option<Value>, String> {
    if let Some((_, revision)) = projected_velocity(node, key)? {
        return Ok(Some(Value::from(revision)));
    }
    if key == "Size"
        && node.property("Size").is_none()
        && property_types.and_then(|types| types.get("size")) == Some(&22)
        && node.property("size").is_some()
    {
        return Ok(Some(Value::from(projected_revision_known(
            node, "size", true,
        )?)));
    }
    if key == "CFrame" || key == "Position" {
        let winner = projected_frame_winner(node)?;
        if (key == "CFrame" && winner == Some("ReplicationPV")) || key == "Position" {
            if let Some(winner) = winner {
                let revision = projected_revision(node, winner)?;
                if key == "CFrame"
                    || node.property("Position").is_none()
                    || projected_revision_known(node, "Position", true)? <= revision
                {
                    return Ok(Some(Value::from(revision)));
                }
            }
        }
    }
    if let Some(value) = node.metadata_field("property_revisions", key) {
        return Ok(Some(value));
    }
    if let Some(seq) = node.created_sequence() {
        if key == "Parent" || node.property(key).is_some() {
            return Ok(Some(Value::from(seq)));
        }
    }
    Ok(None)
}

pub fn projected_frame_winner(node: &ReadOnlyNode) -> Result<Option<&'static str>, String> {
    let cframe = node.property("CFrame");
    let replication = node.property("ReplicationPV");
    let cf_valid = cframe.as_ref().is_some_and(|v| frame_position(v).is_some());
    let rp_valid = replication
        .as_ref()
        .is_some_and(|v| frame_position(v).is_some());
    let cf_rev = projected_revision_known(node, "CFrame", cframe.is_some())?;
    let rp_rev = projected_revision_known(node, "ReplicationPV", replication.is_some())?;
    Ok(match (cf_valid, rp_valid) {
        (true, true) => Some(if rp_rev > cf_rev {
            "ReplicationPV"
        } else {
            "CFrame"
        }),
        (true, false) => Some("CFrame"),
        (false, true) => Some("ReplicationPV"),
        _ => None,
    })
}

fn projected_revision(node: &ReadOnlyNode, key: &str) -> Result<u64, String> {
    match node.metadata_field("property_revisions", key) {
        None => Ok(if node.property(key).is_some() {
            node.created_sequence().unwrap_or(0)
        } else {
            0
        }),
        Some(value) => value
            .as_u64()
            .ok_or_else(|| format!("property revision for {key} must be unsigned")),
    }
}

fn projected_revision_known(
    node: &ReadOnlyNode,
    key: &str,
    has_property: bool,
) -> Result<u64, String> {
    match node.metadata_field("property_revisions", key) {
        None => Ok(if has_property {
            node.created_sequence().unwrap_or(0)
        } else {
            0
        }),
        Some(value) => value
            .as_u64()
            .ok_or_else(|| format!("property revision for {key} must be unsigned")),
    }
}

fn apply_cframe_identity(frame: &mut Map<String, Value>, type_id: u8) {
    let selector = match type_id {
        27 => frame.get("rotation_id").and_then(Value::as_u64),
        51 | 57 => frame.get("rotation").and_then(Value::as_u64),
        _ => None,
    };
    let identity_selector = match type_id {
        27 | 51 => Some(2),
        57 => Some(1),
        _ => None,
    };
    if selector == identity_selector {
        frame.insert(
            "rotation_selector".into(),
            selector.map_or(Value::Null, Value::from),
        );
        frame.insert(
            "rotation".into(),
            Value::Array(vec![
                Value::from(1.0),
                Value::from(0.0),
                Value::from(0.0),
                Value::from(0.0),
                Value::from(1.0),
                Value::from(0.0),
                Value::from(0.0),
                Value::from(0.0),
                Value::from(1.0),
            ]),
        );
        frame.insert(
            "rotation_mapping".into(),
            Value::String("native_745_identity".into()),
        );
    }
}

pub(crate) fn normalize_cframe_in_place(value: &mut Value, type_id: u8) {
    let is_wrapped_or_non_object = match value.as_object() {
        Some(object) => object.len() == 1 && object.contains_key("$cframe"),
        None => true,
    };
    if is_wrapped_or_non_object {
        return;
    }
    let Value::Object(mut frame) = std::mem::take(value) else {
        unreachable!();
    };
    apply_cframe_identity(&mut frame, type_id);
    *value = single_entry_object("$cframe", Value::Object(frame));
}

pub(crate) fn normalize_cframe(value: &Value, type_id: u8) -> Value {
    if value
        .as_object()
        .is_some_and(|object| object.len() == 1 && object.contains_key("$cframe"))
    {
        return value.clone();
    }
    let Some(source) = value.as_object() else {
        return value.clone();
    };
    let mut frame = source.clone();
    apply_cframe_identity(&mut frame, type_id);
    single_entry_object("$cframe", Value::Object(frame))
}

fn frame_position(value: &Value) -> Option<&Value> {
    value
        .get("$cframe")
        .and_then(|frame| frame.get("position"))
        .or_else(|| value.get("position"))
}

fn validate_vector3(value: &Value, context: &str) -> Result<(), String> {
    let Some(items) = value.as_array().filter(|items| items.len() == 3) else {
        return Err(format!("{context} must have three components"));
    };
    if items
        .iter()
        .any(|item| item.as_f64().is_none_or(|component| !component.is_finite()))
    {
        return Err(format!("{context} components must be finite numbers"));
    }
    Ok(())
}

fn validate_finite_pair(value: &Value, context: &str) -> Result<(), String> {
    let Some(items) = value.as_array().filter(|items| items.len() == 2) else {
        return Err(format!("{context} must have two components"));
    };
    if items
        .iter()
        .any(|item| item.as_f64().is_none_or(|component| !component.is_finite()))
    {
        return Err(format!("{context} components must be finite numbers"));
    }
    Ok(())
}

fn is_valid_i16_json(value: &Value) -> bool {
    if let Some(i) = value.as_i64() {
        (i64::from(i16::MIN)..=i64::from(i16::MAX)).contains(&i)
    } else if let Some(u) = value.as_u64() {
        u <= i16::MAX as u64
    } else if let Some(f) = value.as_f64() {
        f.is_finite()
            && f.fract() == 0.0
            && (f64::from(i16::MIN)..=f64::from(i16::MAX)).contains(&f)
    } else {
        false
    }
}

fn validate_i16_vec(value: &Value, dim: usize, prop_name: &str) -> Result<(), String> {
    let Some(items) = value.as_array().filter(|items| items.len() == dim) else {
        return Err(format!("property {prop_name} requires {dim} int16 components"));
    };
    if !items.iter().all(is_valid_i16_json) {
        return Err(format!(
            "property {prop_name} components must be 16-bit signed integers"
        ));
    }
    Ok(())
}

fn validate_direction_mask(value: &Value, is_axes: bool, prop_name: &str) -> Result<(), String> {
    let max_mask: u64 = if is_axes { 0x07 } else { 0x3f };
    match value {
        Value::Number(n) => {
            let ok = if let Some(u) = n.as_u64() {
                u <= max_mask
            } else if let Some(i) = n.as_i64() {
                i >= 0 && (i as u64) <= max_mask
            } else if let Some(f) = n.as_f64() {
                f.is_finite() && f.fract() == 0.0 && f >= 0.0 && f <= max_mask as f64
            } else {
                false
            };
            if ok {
                Ok(())
            } else {
                Err(format!("property {prop_name} direction bitmask is out of range"))
            }
        }
        Value::Array(items) => {
            let expected = if is_axes { 3 } else { 6 };
            if items.len() == expected && items.iter().all(Value::is_boolean) {
                Ok(())
            } else {
                Err(format!(
                    "property {prop_name} direction array must have {expected} booleans"
                ))
            }
        }
        Value::Object(map) => {
            for (k, v) in map {
                if !v.is_boolean() {
                    return Err(format!(
                        "property {prop_name} direction flag {k} must be boolean"
                    ));
                }
                let valid_key = if is_axes {
                    matches!(k.as_str(), "X" | "x" | "Y" | "y" | "Z" | "z")
                } else {
                    matches!(
                        k.as_str(),
                        "Right"
                            | "right"
                            | "Top"
                            | "top"
                            | "Back"
                            | "back"
                            | "Left"
                            | "left"
                            | "Bottom"
                            | "bottom"
                            | "Front"
                            | "front"
                    )
                };
                if !valid_key {
                    return Err(format!(
                        "property {prop_name} has unknown direction key {k}"
                    ));
                }
            }
            Ok(())
        }
        _ => Err(format!("property {prop_name} has invalid direction value")),
    }
}

fn validate_rect_payload(body: &Value, prop_name: &str) -> Result<(), String> {
    let Some(parts) = body.as_array().filter(|a| a.len() == 2) else {
        return Err(format!("property {prop_name} $rect must have two endpoints"));
    };
    for endpoint in parts {
        let coords = endpoint
            .as_object()
            .filter(|m| m.len() == 1)
            .and_then(|m| m.get("$vector2"))
            .unwrap_or(endpoint);
        validate_finite_pair(coords, &format!("property {prop_name} Rect endpoint"))?;
    }
    Ok(())
}

fn validate_vec3_pair_payload(body: &Value, prop_name: &str, kind: &str) -> Result<(), String> {
    let Some(parts) = body.as_array().filter(|a| a.len() == 2) else {
        return Err(format!("property {prop_name} {kind} must have two vectors"));
    };
    for endpoint in parts {
        let coords = endpoint
            .as_object()
            .filter(|m| m.len() == 1)
            .and_then(|m| m.get("$vector3"))
            .unwrap_or(endpoint);
        validate_vector3(coords, &format!("property {prop_name} {kind} vector"))?;
    }
    Ok(())
}

fn validate_region3int16_payload(body: &Value, prop_name: &str) -> Result<(), String> {
    let Some(parts) = body.as_array().filter(|a| a.len() == 2) else {
        return Err(format!(
            "property {prop_name} $region3int16 must have two endpoints"
        ));
    };
    for endpoint in parts {
        let coords = endpoint
            .as_object()
            .filter(|m| m.len() == 1)
            .and_then(|m| m.get("$vector3int16"))
            .unwrap_or(endpoint);
        validate_i16_vec(coords, 3, prop_name)?;
    }
    Ok(())
}

fn validate_font_payload(body: &Value, prop_name: &str) -> Result<(), String> {
    let Some(obj) = body.as_object() else {
        return Err(format!("property {prop_name} $font must be an object"));
    };
    for key in obj.keys() {
        if !matches!(
            key.as_str(),
            "family" | "weight" | "style" | "cached_face_id"
        ) {
            return Err(format!("property {prop_name} $font has unknown field {key}"));
        }
    }
    let Some(family_val) = obj.get("family") else {
        return Err(format!("property {prop_name} $font is missing family"));
    };
    if let Some(s) = family_val.as_str() {
        if s.len() > 4096 || s.contains('\0') {
            return Err(format!("property {prop_name} $font family is invalid"));
        }
    } else if let Some(hex_str) = family_val
        .as_object()
        .filter(|m| m.len() == 1)
        .and_then(|m| m.get("$bytes_hex"))
        .and_then(Value::as_str)
    {
        if hex_str.len() > 8192 || hex_str.len() % 2 != 0 {
            return Err(format!("property {prop_name} $font family is invalid"));
        }
        let mut decoded = Vec::with_capacity(hex_str.len() / 2);
        for pair in hex_str.as_bytes().chunks_exact(2) {
            let (Some(hi), Some(lo)) = (hex_nibble(pair[0]), hex_nibble(pair[1])) else {
                return Err(format!("property {prop_name} $font family is invalid"));
            };
            decoded.push((hi << 4) | lo);
        }
        let Ok(text) = std::str::from_utf8(&decoded) else {
            return Err(format!("property {prop_name} $font family must be UTF-8"));
        };
        if text.contains('\0') {
            return Err(format!("property {prop_name} $font family is invalid"));
        }
    } else {
        return Err(format!("property {prop_name} $font family must be a string"));
    }

    let Some(weight_val) = obj.get("weight") else {
        return Err(format!("property {prop_name} $font is missing weight"));
    };
    let valid_weight_int = |w: i64| w == 0 || ((100..=900).contains(&w) && w % 100 == 0);
    let weight_ok = if let Some(i) = weight_val.as_i64() {
        valid_weight_int(i)
    } else if let Some(u) = weight_val.as_u64() {
        i64::try_from(u).is_ok_and(valid_weight_int)
    } else if let Some(f) = weight_val
        .as_f64()
        .filter(|f| f.is_finite() && f.fract() == 0.0)
    {
        valid_weight_int(f as i64)
    } else if let Some(s) = weight_val.as_str() {
        matches!(
            s,
            "Thin"
                | "ExtraLight"
                | "Light"
                | "Regular"
                | "Medium"
                | "SemiBold"
                | "Bold"
                | "ExtraBold"
                | "Heavy"
        )
    } else if let Some(enum_obj) = weight_val
        .as_object()
        .filter(|m| m.len() == 1)
        .and_then(|m| m.get("$enum"))
        .and_then(Value::as_object)
    {
        enum_obj.get("type").and_then(Value::as_str) == Some("FontWeight")
            && enum_obj
                .get("value")
                .and_then(Value::as_i64)
                .is_some_and(|w| (100..=900).contains(&w) && w % 100 == 0)
    } else {
        false
    };
    if !weight_ok {
        return Err(format!("property {prop_name} $font weight is invalid"));
    }

    let Some(style_val) = obj.get("style") else {
        return Err(format!("property {prop_name} $font is missing style"));
    };
    let style_ok = if let Some(i) = style_val.as_i64() {
        (0..=1).contains(&i)
    } else if let Some(u) = style_val.as_u64() {
        u <= 1
    } else if let Some(f) = style_val
        .as_f64()
        .filter(|f| f.is_finite() && f.fract() == 0.0)
    {
        f == 0.0 || f == 1.0
    } else if let Some(s) = style_val.as_str() {
        matches!(s, "Normal" | "Italic")
    } else if let Some(enum_obj) = style_val
        .as_object()
        .filter(|m| m.len() == 1)
        .and_then(|m| m.get("$enum"))
        .and_then(Value::as_object)
    {
        enum_obj.get("type").and_then(Value::as_str) == Some("FontStyle")
            && enum_obj
                .get("value")
                .and_then(Value::as_i64)
                .is_some_and(|s| (0..=1).contains(&s))
    } else {
        false
    };
    if !style_ok {
        return Err(format!("property {prop_name} $font style is invalid"));
    }

    if let Some(cached) = obj.get("cached_face_id") {
        let cached_ok = match cached {
            Value::Null => true,
            Value::String(s) => s.len() <= 1024 * 1024,
            Value::Object(m) if m.len() == 1 => m
                .get("$bytes_hex")
                .and_then(Value::as_str)
                .is_some_and(|h| {
                    h.len() <= 2 * 1024 * 1024
                        && h.len() % 2 == 0
                        && h.bytes().all(|b| b.is_ascii_hexdigit())
                }),
            _ => false,
        };
        if !cached_ok {
            return Err(format!(
                "property {prop_name} $font cached_face_id is invalid"
            ));
        }
    }
    Ok(())
}

fn is_valid_u32_json(value: &Value) -> bool {
    if let Some(u) = value.as_u64() {
        u <= u64::from(u32::MAX)
    } else if let Some(i) = value.as_i64() {
        i >= 0 && i <= i64::from(u32::MAX)
    } else if let Some(f) = value.as_f64() {
        f.is_finite() && f.fract() == 0.0 && f >= 0.0 && f <= f64::from(u32::MAX)
    } else {
        false
    }
}

fn is_valid_u64_or_i64_json(value: &Value) -> bool {
    value.is_u64()
        || value.is_i64()
        || value
            .as_f64()
            .is_some_and(|f| f.is_finite() && f.fract() == 0.0)
}

fn validate_unique_id_payload(body: &Value, prop_name: &str) -> Result<(), String> {
    let Some(obj) = body.as_object().filter(|m| m.len() == 3) else {
        return Err(format!(
            "property {prop_name} $unique_id requires index, time, and random"
        ));
    };
    if !obj.get("index").is_some_and(is_valid_u32_json) {
        return Err(format!("property {prop_name} $unique_id index is invalid"));
    }
    if !obj.get("time").is_some_and(is_valid_u32_json) {
        return Err(format!("property {prop_name} $unique_id time is invalid"));
    }
    if !obj.get("random").is_some_and(is_valid_u64_or_i64_json) {
        return Err(format!("property {prop_name} $unique_id random is invalid"));
    }
    Ok(())
}

pub(crate) fn validate_tagged_property_value(
    prop_name: &str,
    value: &Value,
) -> Result<(), String> {
    let Some(obj) = value.as_object().filter(|m| m.len() == 1) else {
        return Ok(());
    };
    let (tag, body) = obj.iter().next().expect("single entry");
    match tag.as_str() {
        "$faces" => validate_direction_mask(body, false, prop_name),
        "$axes" => validate_direction_mask(body, true, prop_name),
        "$rect" => validate_rect_payload(body, prop_name),
        "$ray" => validate_vec3_pair_payload(body, prop_name, "Ray"),
        "$region3" => validate_vec3_pair_payload(body, prop_name, "Region3"),
        "$vector2int16" => validate_i16_vec(body, 2, prop_name),
        "$vector3int16" => validate_i16_vec(body, 3, prop_name),
        "$region3int16" => validate_region3int16_payload(body, prop_name),
        "$font" => validate_font_payload(body, prop_name),
        "$unique_id" => validate_unique_id_payload(body, prop_name),
        _ => Ok(()),
    }
}

pub(crate) fn validate_tagged_property_values(
    properties: &Map<String, Value>,
) -> Result<(), String> {
    for (prop_name, value) in properties {
        validate_tagged_property_value(prop_name, value)?;
    }
    Ok(())
}

fn node_revision(node: &Value, property: &str) -> Result<u64, String> {
    match node
        .get("property_revisions")
        .and_then(Value::as_object)
        .and_then(|revisions| revisions.get(property))
    {
        None => Ok(0),
        Some(value) => value
            .as_u64()
            .ok_or_else(|| format!("property revision for {property} must be unsigned")),
    }
}

fn set_node_metadata(
    node: &mut Value,
    map_name: &str,
    key: &str,
    value: Value,
) -> Result<(), String> {
    let object = node.as_object_mut().ok_or("world node must be an object")?;
    let metadata = object
        .entry(map_name)
        .or_insert_with(|| Value::Object(Map::new()))
        .as_object_mut()
        .ok_or_else(|| format!("world node {map_name} must be an object"))?;
    metadata.insert(key.to_owned(), value);
    Ok(())
}

fn validate_schema_tables(schema: &Schema) -> Result<(), String> {
    for (index, property) in schema.properties.iter().enumerate() {
        if property.id != index || property.class >= schema.classes.len() {
            return Err("schema property identifiers are invalid".into());
        }
    }
    for (index, event) in schema.events.iter().enumerate() {
        if event.id != index || event.class >= schema.classes.len() {
            return Err("schema event identifiers are invalid".into());
        }
    }
    for class in &schema.classes {
        for property_id in class.properties.iter().copied().chain(class.isr_properties.iter().map(|&id| id as usize)) {
            let property = schema
                .properties
                .get(property_id)
                .ok_or("schema class references a missing property")?;
            if property.class != class.id {
                return Err("schema class property belongs to a different class".into());
            }
        }
        for event_id in &class.events {
            let event = schema
                .events
                .get(*event_id)
                .ok_or("schema class references a missing event")?;
            if event.class != class.id {
                return Err("schema class event belongs to a different class".into());
            }
        }
    }
    Ok(())
}

fn insert_optional_string(
    output: &mut Map<String, Value>,
    key: &str,
    value: Option<&str>,
) -> Result<(), String> {
    if let Some(value) = value {
        if value.is_empty() {
            return Err(format!("{key} must be a non-empty string"));
        }
        output.insert(key.into(), Value::String(value.into()));
    }
    Ok(())
}

fn insert_optional_object(
    output: &mut Map<String, Value>,
    key: &str,
    value: Option<&Value>,
) -> Result<(), String> {
    if let Some(value) = value {
        if !value.is_object() {
            return Err(format!("{key} metadata must be an object"));
        }
        output.insert(key.into(), value.clone());
    }
    Ok(())
}

fn insert_optional_array(
    output: &mut Map<String, Value>,
    key: &str,
    value: Option<&Value>,
) -> Result<(), String> {
    if let Some(value) = value {
        if !value.is_array() {
            return Err(format!("{key} metadata must be an array"));
        }
        output.insert(key.into(), value.clone());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::schema::{ClassDesc, EventArgument, EventDesc, PropertyDesc};
    use serde_json::json;

    fn fixture_schema() -> Schema {
        Schema {
            version: 3,
            flags: 0,
            enums: Vec::new(),
            classes: vec![
                ClassDesc {
                    id: 0,
                    name: "Workspace".into(),
                    properties: vec![0],
                    events: vec![],
                    isr_properties: vec![],
                    unknown_u16: 0,
                },
                ClassDesc {
                    id: 1,
                    name: "Players".into(),
                    properties: vec![1],
                    events: vec![0],
                    isr_properties: vec![],
                    unknown_u16: 0,
                },
                ClassDesc {
                    id: 2,
                    name: "RunService".into(),
                    properties: vec![],
                    events: vec![],
                    isr_properties: vec![],
                    unknown_u16: 0,
                },
                ClassDesc {
                    id: 3,
                    name: "Player".into(),
                    properties: vec![],
                    events: vec![],
                    isr_properties: vec![],
                    unknown_u16: 0,
                },
                ClassDesc {
                    id: 4,
                    name: "Part".into(),
                    properties: vec![2, 3, 4],
                    events: vec![],
                    isr_properties: vec![],
                    unknown_u16: 0,
                },
            ],
            properties: vec![
                PropertyDesc {
                    id: 0,
                    class: 0,
                    name: "Gravity".into(),
                    type_id: 3,
                    enum_id: None,
                    lr_type: None,
                },
                PropertyDesc {
                    id: 1,
                    class: 1,
                    name: "LocalPlayer".into(),
                    type_id: 28,
                    enum_id: None,
                    lr_type: None,
                },
                PropertyDesc {
                    id: 2,
                    class: 4,
                    name: "CFrame".into(),
                    type_id: 27,
                    enum_id: None,
                    lr_type: None,
                },
                PropertyDesc {
                    id: 3,
                    class: 4,
                    name: "ReplicationPV".into(),
                    type_id: 57,
                    enum_id: None,
                    lr_type: None,
                },
                PropertyDesc {
                    id: 4,
                    class: 4,
                    name: "size".into(),
                    type_id: 22,
                    enum_id: None,
                    lr_type: None,
                },
            ],
            events: vec![EventDesc {
                id: 0,
                class: 1,
                name: "PlayerAdded".into(),
                arguments: vec![EventArgument {
                    type_id: 28,
                    enum_id: u16::MAX,
                }],
            }],
            strings: vec![String::new()],
            names: Vec::new(),
            lr_types: Vec::new(),
            parent_property_id: 2,
            decoded_bytes: 0,
        }
    }

    fn flagged_fixture() -> Value {
        let mut snapshot: Value =
            serde_json::from_str(include_str!("../../tests/fixtures/world_snapshot.json")).unwrap();
        snapshot
            .as_object_mut()
            .unwrap()
            .retain(|key, _| key == "version" || key == "sequence" || key == "nodes");
        for node in snapshot["nodes"].as_array_mut().unwrap() {
            let id = node["id"].as_str().unwrap();
            if ["scope:workspace", "scope:players", "scope:run-service"].contains(&id) {
                node["top_container_flags"] = json!([true, true]);
            }
        }
        snapshot
    }

    #[test]
    fn matches_python_snapshot_metadata_for_received_fixture() {
        let raw = flagged_fixture();
        let python: Value =
            serde_json::from_str(include_str!("../../tests/fixtures/world_snapshot.json")).unwrap();
        let metadata = RuntimeSnapshotMetadata {
            job_id: python["job_id"].as_str(),
            local_player: python["local_player"].as_str(),
            class_parents: Some(&python["class_parents"]),
            defaults: Some(&python["defaults"]),
            default_origins: Some(&python["default_origins"]),
            ..Default::default()
        };
        let output = build_runtime_snapshot(&fixture_schema(), &raw, &metadata).unwrap();
        assert_eq!(output["sequence"], python["sequence"]);
        assert_eq!(output["services"]["Workspace"], "scope:workspace");
        assert_eq!(output["services"]["Players"], "scope:players");
        assert_eq!(output["services"]["RunService"], "scope:run-service");
        assert_eq!(output["job_id"], python["job_id"]);
        assert_eq!(output["local_player"], python["local_player"]);
        assert_eq!(output["class_parents"], python["class_parents"]);
        assert_eq!(output["defaults"], python["defaults"]);
        assert_eq!(output["class_events"]["Players"], json!(["PlayerAdded"]));
        assert_eq!(
            output["class_event_signatures"]["Players"]["PlayerAdded"],
            json!([28])
        );
        assert_eq!(output["class_property_types"]["Workspace"]["Gravity"], 3);
        assert!(output.get("script_sources").is_none());
        assert!(output.get("builtin_player_scripts").is_none());
        assert!(output.get("integrity").is_none());
        assert!(output["nodes"][0].get("top_container_flags").is_none());
        assert!(output["nodes"][0]["origins"].is_null());
        assert_eq!(output["nodes"][0]["properties"]["Gravity"], 196.2);
    }

    #[test]
    fn streamed_view_snapshot_matches_document_builder_and_lifts_node_limit() {
        use crate::world::WorldStore;
        let mut raw = flagged_fixture();
        raw["nodes"].as_array_mut().unwrap().push(json!({
            "id":"part","class_name":"Part","parent":"scope:workspace","properties":{
                "CFrame":{"position":[1,2,3],"rotation_id":17,"packed_rotation":null},
                "size":{"$vector3":[2,3,4]}
            },"origins":{"CFrame":"received","size":"received"},
            "property_revisions":{"CFrame":3,"size":2}
        }));
        let python: Value =
            serde_json::from_str(include_str!("../../tests/fixtures/world_snapshot.json")).unwrap();
        let metadata = RuntimeSnapshotMetadata {
            job_id: Some("job"),
            local_player: python["local_player"].as_str(),
            class_parents: Some(&python["class_parents"]),
            ..Default::default()
        };
        let store = WorldStore::from_snapshot(&raw).unwrap();
        let schema = fixture_schema();
        let whole = build_runtime_snapshot(&schema, &store.to_snapshot(), &metadata).unwrap();
        let streamed =
            build_runtime_snapshot_from_view(&schema, &store.view(), &metadata, true, |_| Ok(()))
                .unwrap();
        assert_eq!(streamed, whole);

        // The reducer sees each finished node, and catalogs can be omitted.
        let mut seen = Vec::new();
        let mut roots = Vec::new();
        let reduced = build_runtime_snapshot_from_view_selecting(&schema, &store.view(), &metadata, false, |node, root| {
            seen.push(node["id"].as_str().unwrap().to_owned());
            if root {
                roots.push(node["id"].as_str().unwrap().to_owned());
            }
            node.as_object_mut().unwrap().remove("properties");
            Ok(true)
        })
        .unwrap();
        assert_eq!(seen.len(), whole["nodes"].as_array().unwrap().len());
        assert!(reduced["nodes"].as_array().unwrap().iter().all(|n| n.get("properties").is_none()));
        assert_eq!(reduced["nodes"].as_array().unwrap().last().unwrap()["origins"], whole["nodes"].as_array().unwrap().last().unwrap()["origins"]);
        assert_eq!(reduced["services"], whole["services"]);
        assert_eq!(reduced["class_event_signatures"], whole["class_event_signatures"]);
        assert!(reduced.get("class_events").is_none() && reduced.get("class_property_types").is_none());
        assert_eq!(roots, ["scope:workspace", "scope:players", "scope:run-service"]);
        // Dropped nodes still validate and still name their services.
        let roots_only = build_runtime_snapshot_from_view_selecting(&schema, &store.view(), &metadata, false, |_, root| Ok(root)).unwrap();
        assert_eq!(roots_only["nodes"].as_array().unwrap().len(), 3);
        assert_eq!(roots_only["services"], whole["services"]);
        let failed = build_runtime_snapshot_from_view(&schema, &store.view(), &metadata, true, |node| {
            if node["id"] == "part" { Err("stop".into()) } else { Ok(()) }
        });
        assert_eq!(failed.unwrap_err(), "stop");

        // A world past the document builder's 20000-node cap still streams.
        let mut large = json!({"version":1,"sequence":2,"nodes":[]});
        let nodes = large["nodes"].as_array_mut().unwrap();
        nodes.push(json!({"id":"w","class_name":"Workspace","name":"Workspace","top_container_flags":[true,true]}));
        for index in 0..20_500 {
            nodes.push(json!({"id":format!("p{index}"),"class_name":"Part","name":"Part","parent":"w",
                "properties":{"Anchored":true}}));
        }
        let store = WorldStore::from_snapshot(&large).unwrap();
        assert!(build_runtime_snapshot(&schema, &store.to_snapshot(), &RuntimeSnapshotMetadata::default()).is_err());
        let streamed = build_runtime_snapshot_from_view(&schema, &store.view(), &RuntimeSnapshotMetadata::default(), false, |_| Ok(())).unwrap();
        assert_eq!(streamed["nodes"].as_array().unwrap().len(), 20_501);
        assert_eq!(streamed["services"]["Workspace"], "w");
    }

    #[test]
    fn preserves_missing_and_explicit_null_node_fields() {
        let raw = json!({"version":1,"sequence":9,"nodes":[
            {"id":"p","class_name":"Player"},
            {"id":"n","class_name":"Player","properties":{"Health":null}},
            {"id":"v","class_name":"Player","properties":{"Name":"Actual","Health":null},
             "origins":{"Health":"received"},"property_revisions":{"Health":3}}
        ]});
        let output =
            build_runtime_snapshot(&fixture_schema(), &raw, &RuntimeSnapshotMetadata::default())
                .unwrap();
        assert_eq!(output["nodes"][0]["name"], "Player");
        assert!(output["nodes"][0].get("properties").is_none());
        assert_eq!(output["nodes"][1]["name"], "Player");
        assert_eq!(output["nodes"][1]["properties"]["Health"], Value::Null);
        assert_eq!(output["nodes"][2]["name"], "Actual");
        assert_eq!(output["nodes"][2]["properties"]["Health"], Value::Null);
        assert_eq!(output["nodes"][2]["origins"]["Health"], "received");
        assert_eq!(output["nodes"][2]["property_revisions"]["Health"], 3);
        assert!(output.get("local_player").is_none());
        assert!(output.get("job_id").is_none());
        assert!(output.get("defaults").is_none());
        assert!(output.get("script_sources").is_none());
    }

    #[test]
    fn rejects_invalid_explicit_name_and_name_property_metadata() {
        for node in [
            json!({"id":"n","class_name":"Player","name":null}),
            json!({"id":"n","class_name":"Player","properties":{"Name":null}}),
            json!({"id":"n","class_name":"Player","properties":{"Name":{"$bytes_hex":"0xz1"}}}),
        ] {
            let raw = json!({"version":1,"nodes":[node]});
            assert!(build_runtime_snapshot(
                &fixture_schema(),
                &raw,
                &RuntimeSnapshotMetadata::default()
            )
            .is_err());
        }
    }

    #[test]
    fn real_session_snapshot_has_native_required_node_fields() {
        use crate::session::SessionCore;

        let schema = fixture_schema();
        let mut session = SessionCore::with_schema(schema.clone(), 8, 4096).unwrap();
        let mut packet = vec![129];
        packet.extend_from_slice(&[0; 7]); // global flags
        packet.push(1); // client scope
        packet.push(1); // one top container
        packet.push(1); // instance reference scope
        packet.extend_from_slice(&42_u32.to_le_bytes());
        packet.extend_from_slice(&0_u16.to_le_bytes()); // Workspace class
        packet.extend_from_slice(&[1, 0]); // container flags
        session.ingest(&packet).unwrap();

        let data_snapshot = session.snapshot().unwrap();
        let output =
            build_runtime_snapshot(&schema, &data_snapshot, &RuntimeSnapshotMetadata::default())
                .unwrap();
        let nodes = output["nodes"].as_array().unwrap();
        assert_eq!(nodes.len(), 1);
        assert_eq!(nodes[0]["id"], "1:42");
        assert_eq!(nodes[0]["class_name"], "Workspace");
        assert_eq!(nodes[0]["name"], "Workspace");
        assert_eq!(output["services"]["Workspace"], "1:42");
        for node in nodes {
            for field in ["id", "class_name", "name"] {
                assert!(
                    node[field].as_str().is_some(),
                    "missing native field {field}"
                );
                assert!(node[field].as_str().unwrap().len() <= 256);
            }
        }
    }

    #[test]
    fn rejects_ambiguous_services_and_untrusted_metadata_shapes() {
        let mut raw = flagged_fixture();
        let mut duplicate = raw["nodes"][0].clone();
        duplicate["id"] = json!("another-workspace");
        raw["nodes"].as_array_mut().unwrap().push(duplicate);
        assert!(build_runtime_snapshot(
            &fixture_schema(),
            &raw,
            &RuntimeSnapshotMetadata::default()
        )
        .unwrap_err()
        .contains("same service class"));

        let raw = flagged_fixture();
        let bad_sources = Value::Null;
        let metadata = RuntimeSnapshotMetadata {
            script_sources: Some(&bad_sources),
            ..Default::default()
        };
        assert!(build_runtime_snapshot(&fixture_schema(), &raw, &metadata)
            .unwrap_err()
            .contains("script_sources metadata must be an object"));
    }

    #[test]
    fn cframe_encodings_match_python_reference_vectors() {
        let vectors: Value = serde_json::from_str(include_str!(
            "../../tests/fixtures/runtime_snapshot_cframe_python_vectors.json"
        ))
        .unwrap();
        for key in [
            "type27_identity",
            "type27_unknown",
            "type51_identity",
            "type57_identity",
            "type51_unknown",
            "type57_unknown",
        ] {
            let item = &vectors[key];
            assert_eq!(
                normalize_cframe(&item["input"], item["type"].as_u64().unwrap() as u8),
                item["expected"],
                "Python snapshot parity vector {key}"
            );
        }
    }

    #[test]
    fn normalizes_received_frames_derives_position_and_size_idempotently() {
        let schema = fixture_schema();
        let raw = json!({"version":1,"sequence":3,"nodes":[{
            "id":"part","class_name":"Part","properties":{
                "CFrame":{"position":[1,2,3],"rotation_id":17,"packed_rotation":null},
                "ReplicationPV":{"position":[4,5,6],"rotation":1,"decoded_velocities":null},
                "size":{"$vector3":[2,3,4]}
            },"origins":{"CFrame":"received","ReplicationPV":"received","size":"received"},
            "property_revisions":{"CFrame":3,"ReplicationPV":4,"size":2,"Position":1}
        }]});
        let output =
            build_runtime_snapshot(&schema, &raw, &RuntimeSnapshotMetadata::default()).unwrap();
        let node = &output["nodes"][0];
        assert_eq!(
            node["properties"]["CFrame"]["$cframe"]["position"],
            json!([4, 5, 6])
        );
        assert_eq!(
            node["properties"]["CFrame"]["$cframe"]["rotation_mapping"],
            "native_745_identity"
        );
        assert_eq!(node["origins"]["CFrame"], "derived_received");
        assert_eq!(node["origins"]["ReplicationPV"], "received");
        assert_eq!(node["property_revisions"]["CFrame"], 4);
        assert_eq!(node["properties"]["Position"], json!({"$vector3":[4,5,6]}));
        assert_eq!(node["origins"]["Position"], "derived_received");
        assert_eq!(node["property_revisions"]["Position"], 4);
        assert_eq!(node["properties"]["Size"], json!({"$vector3":[2,3,4]}));
        assert_eq!(node["origins"]["Size"], "derived_received");
        assert_eq!(node["property_revisions"]["Size"], 2);

        let newer_position = json!({"version":1,"nodes":[{
            "id":"part-new-position","class_name":"Part","properties":{
                "CFrame":{"position":[1,2,3],"rotation_id":2},
                "Position":{"$vector3":[9,8,7]}
            },"origins":{"CFrame":"received","Position":"received"},
            "property_revisions":{"CFrame":4,"Position":5}
        }]});
        let newer = build_runtime_snapshot(
            &schema,
            &newer_position,
            &RuntimeSnapshotMetadata::default(),
        )
        .unwrap();
        assert_eq!(
            newer["nodes"][0]["properties"]["Position"],
            json!({"$vector3":[9,8,7]})
        );
        assert_eq!(newer["nodes"][0]["origins"]["Position"], "received");

        let second = build_runtime_snapshot(
            &schema,
            &json!({"version":1,"nodes":[node]}),
            &RuntimeSnapshotMetadata::default(),
        )
        .unwrap();
        assert_eq!(
            second["nodes"][0]["properties"]["CFrame"],
            node["properties"]["CFrame"]
        );
    }

    #[test]
    fn lossless_snapshot_and_projection_cover_isr_hex_names_and_omitted_catalogs() {
        use crate::world::WorldStore;

        let mut schema = fixture_schema();
        // Move ReplicationPV onto ISR properties to verify ISR indexing parity.
        schema.classes[4].properties = vec![2, 4];
        schema.classes[4].isr_properties = vec![3];

        let raw = json!({"version":1,"sequence":7,"nodes":[
            {"id":"w","class_name":"Workspace","top_container_flags":[true,false],"properties":{"Gravity":196.2}},
            {"id":"hex-utf8","class_name":"Part","parent":"w","properties":{
                "Name":{"$bytes_hex":"537061776e"},
                "ReplicationPV":{"position":[7,8,9],"rotation":1,"decoded_velocities":[[1,2,3],[4,5,6]]},
                "size":{"$vector3":[10,11,12]}
            }},
            {"id":"hex-lossy","class_name":"Player","properties":{
                "Name":{"$bytes_hex":"ff41"}
            }}
        ]});
        let store = WorldStore::from_snapshot(&raw).unwrap();
        let whole = build_runtime_snapshot(
            &schema,
            &store.to_snapshot(),
            &RuntimeSnapshotMetadata::default(),
        )
        .unwrap();
        let streamed_full = build_runtime_snapshot_from_view(
            &schema,
            &store.view(),
            &RuntimeSnapshotMetadata::default(),
            true,
            |_| Ok(()),
        )
        .unwrap();
        assert_eq!(streamed_full, whole);

        let streamed_lean = build_runtime_snapshot_from_view(
            &schema,
            &store.view(),
            &RuntimeSnapshotMetadata::default(),
            false,
            |_| Ok(()),
        )
        .unwrap();
        assert!(streamed_lean.get("class_events").is_none());
        assert!(streamed_lean.get("class_property_types").is_none());
        assert_eq!(streamed_lean["nodes"], whole["nodes"]);
        assert_eq!(whole["nodes"][1]["name"], "Spawn");
        assert_eq!(whole["nodes"][2]["name"], "\u{fffd}A");

        let view = store.view();
        let handle = view.read_only_node("hex-utf8").unwrap();
        let types = HashMap::from([
            ("CFrame".to_owned(), 27u8),
            ("ReplicationPV".to_owned(), 57u8),
            ("size".to_owned(), 22u8),
        ]);
        for key in [
            "CFrame",
            "Position",
            "Size",
            "AssemblyLinearVelocity",
            "Velocity",
            "AssemblyAngularVelocity",
            "RotVelocity",
        ] {
            assert_eq!(
                project_node_property(&handle, Some(&types), key).unwrap(),
                whole["nodes"][1]["properties"].get(key).cloned(),
                "projected property {key}"
            );
            assert_eq!(
                project_node_origin(&handle, Some(&types), key).unwrap(),
                whole["nodes"][1]["origins"].get(key).cloned(),
                "projected origin {key}"
            );
            assert_eq!(
                project_node_revision(&handle, Some(&types), key).unwrap(),
                whole["nodes"][1]["property_revisions"].get(key).cloned(),
                "projected revision {key}"
            );
        }
    }

    #[test]
    fn validates_both_wire_and_host_tagged_property_shapes_and_rejects_malformed_values() {
        use crate::world::WorldStore;

        let schema = fixture_schema();
        let valid_props = json!({
            "FacesBits": {"$faces": 63},
            "FacesArr": {"$faces": [true, false, true, false, true, false]},
            "AxesBits": {"$axes": 7},
            "AxesArr": {"$axes": [true, false, true]},
            "RectWire": {"$rect": [[0.0, 1.0], [10.0, 20.0]]},
            "RectHost": {"$rect": [{"$vector2": [0.0, 1.0]}, {"$vector2": [10.0, 20.0]}]},
            "RayWire": {"$ray": [{"$vector3": [1.0, 2.0, 3.0]}, {"$vector3": [0.0, 1.0, 0.0]}]},
            "RayHost": {"$ray": [[1.0, 2.0, 3.0], [0.0, 1.0, 0.0]]},
            "Vec2i16": {"$vector2int16": [-32768, 32767]},
            "Vec3i16": {"$vector3int16": [-100, 0, 250]},
            "Region3Wire": {"$region3": [{"$vector3": [-4.0, 0.0, -4.0]}, {"$vector3": [4.0, 8.0, 4.0]}]},
            "Region3Host": {"$region3": [[-4.0, 0.0, -4.0], [4.0, 8.0, 4.0]]},
            "Region3i16Wire": {"$region3int16": [{"$vector3int16": [-10, -20, -30]}, {"$vector3int16": [10, 20, 30]}]},
            "Region3i16Host": {"$region3int16": [[-10, -20, -30], [10, 20, 30]]},
            "FontWire": {"$font": {"family": "rbxasset://fonts/families/SourceSansPro.json", "weight": 400, "style": 0, "cached_face_id": ""}},
            "FontZero": {"$font": {"family": "", "weight": 0, "style": 0, "cached_face_id": ""}},
            "FontHost": {"$font": {"family": "rbxasset://fonts/families/BuilderSans.json", "weight": 700, "style": 1}},
            "UniqueId": {"$unique_id": {"index": 12, "time": 1_700_000_000, "random": 18_446_744_073_709_551_615u64}}
        });
        validate_normalized_node_values(valid_props.as_object().unwrap(), None, Some(1)).unwrap();

        let raw = json!({
            "version": 1,
            "sequence": 4,
            "nodes": [{
                "id": "part-wire",
                "class_name": "Part",
                "properties": valid_props
            }]
        });
        let store = WorldStore::from_snapshot(&raw).unwrap();
        let whole = build_runtime_snapshot(
            &schema,
            &store.to_snapshot(),
            &RuntimeSnapshotMetadata::default(),
        )
        .unwrap();
        let streamed = build_runtime_snapshot_from_view(
            &schema,
            &store.view(),
            &RuntimeSnapshotMetadata::default(),
            false,
            |_| Ok(()),
        )
        .unwrap();
        assert_eq!(whole["nodes"][0]["properties"], streamed["nodes"][0]["properties"]);

        for bad_prop in [
            json!({"Faces": {"$faces": 64}}),
            json!({"Axes": {"$axes": 8}}),
            json!({"Rect": {"$rect": [[1.0], [2.0, 3.0]]}}),
            json!({"RectNan": {"$rect": [[{"$number": "nan"}, 0.0], [1.0, 2.0]]}}),
            json!({"Ray": {"$ray": [{"$vector3": [1.0, 2.0]}, {"$vector3": [0.0, 1.0, 0.0]}]}}),
            json!({"Vec2i16": {"$vector2int16": [40000, 0]}}),
            json!({"Vec3i16": {"$vector3int16": [0, 0, -40000]}}),
            json!({"Region3i16": {"$region3int16": [{"$vector3int16": [40000, 0, 0]}, {"$vector3int16": [0, 0, 0]}]}}),
            json!({"Font": {"$font": {"family": "ok", "weight": 450, "style": 0}}}),
            json!({"UniqueId": {"$unique_id": {"index": 1, "time": 2}}}),
            json!({"UniqueIdRange": {"$unique_id": {"index": 5_000_000_000u64, "time": 2, "random": 3}}}),
        ] {
            assert!(
                validate_normalized_node_values(bad_prop.as_object().unwrap(), None, Some(1))
                    .is_err(),
                "expected validation error for {bad_prop}"
            );
            let bad_doc = json!({
                "version": 1,
                "nodes": [{"id": "bad", "class_name": "Part", "properties": bad_prop}]
            });
            assert!(
                build_runtime_snapshot(&schema, &bad_doc, &RuntimeSnapshotMetadata::default())
                    .is_err()
            );
        }
    }

    #[test]
    fn view_selecting_presizes_nodes_skips_unselected_maps_and_validates_dropped_nodes() {
        use crate::world::WorldStore;

        let mut schema = fixture_schema();
        // Add a tagged property (Faces, type 6) to Part so schematized tagged
        // validation on non-selected ReadOnlyNodes is exercised too.
        let faces_prop_id = schema.properties.len();
        schema.properties.push(PropertyDesc {
            id: faces_prop_id,
            class: 4,
            name: "Faces".into(),
            type_id: 6,
            enum_id: None,
            lr_type: None,
        });
        schema.classes[4].properties.push(faces_prop_id);
        let dm_class_id = schema.classes.len();
        schema.classes.push(ClassDesc {
            id: dm_class_id,
            name: "DataModel".into(),
            properties: vec![],
            events: vec![],
            isr_properties: vec![],
            unknown_u16: 0,
        });

        let mut nodes = vec![
            json!({"id": "game", "class_name": "DataModel", "name": "Game", "parent": null, "properties": {}}),
            json!({"id": "ws", "class_name": "Workspace", "top_container_flags": [true, true], "properties": {"Gravity": 196.2}}),
            json!({"id": "players", "class_name": "Players", "top_container_flags": [true, false], "properties": {"LocalPlayer": {"$ref": "p1"}}}),
            json!({"id": "rs", "class_name": "RunService", "top_container_flags": [false, false], "properties": {}}),
            json!({"id": "p1", "class_name": "Player", "parent": "players", "properties": {"Name": {"$bytes_hex": "4c6f63616c"}}}),
        ];
        for i in 0..1_500 {
            nodes.push(json!({
                "id": format!("part-{i}"),
                "class_name": "Part",
                "parent": "ws",
                "properties": {
                    "CFrame": {"position": [i as f64, 2.0, -3.0], "rotation_id": 2},
                    "ReplicationPV": {"position": [i as f64, 4.0, -3.0], "rotation": 1, "decoded_velocities": [[1.0, 0.0, 0.0], [0.0, 2.0, 0.0]]},
                    "size": {"$vector3": [4.0, 1.0, 2.0]},
                    "Faces": {"$faces": 63}
                },
                "origins": {"CFrame": "received", "ReplicationPV": "received", "size": "received"},
                "property_revisions": {"CFrame": 1, "ReplicationPV": 2, "size": 1},
                "attributes": {"idx": i},
                "attributes_known": true,
                "collection_tags": ["world_part"]
            }));
        }
        let raw = json!({"version": 1, "sequence": 11, "nodes": nodes});
        let store = WorldStore::from_snapshot(&raw).unwrap();
        let view = store.view();
        let metadata = RuntimeSnapshotMetadata {
            job_id: Some("bench-job"),
            local_player: Some("p1"),
            initial_replication_complete: Some(true),
            ..Default::default()
        };

        // `shared_startup_snapshot`-style selection: keep only DataModel + service roots
        // and strip heavy sections on kept nodes.
        let bootstrap = build_runtime_snapshot_from_view_selecting(
            &schema,
            &view,
            &metadata,
            false,
            |node, service_root| {
                let obj = node.as_object_mut().unwrap();
                if !service_root && obj.get("class_name").and_then(Value::as_str) != Some("DataModel") {
                    return Ok(false);
                }
                for key in ["properties", "origins", "property_revisions"] {
                    obj.remove(key);
                }
                obj.insert("_rust_shared_node".into(), Value::Bool(true));
                Ok(true)
            },
        )
        .unwrap();

        let kept = bootstrap["nodes"].as_array().unwrap();
        assert_eq!(kept.len(), 4);
        assert!(
            kept.capacity() <= 64,
            "selective snapshot nodes Vec capacity {} should not pre-allocate all {} world nodes",
            kept.capacity(),
            view.node_count()
        );
        assert_eq!(
            bootstrap["services"],
            json!({"Workspace": "ws", "Players": "players", "RunService": "rs"})
        );
        assert_eq!(bootstrap["local_player"], "p1");
        assert!(kept.iter().all(|n| n["_rust_shared_node"] == true && n.get("properties").is_none()));

        // Full parity check when all nodes are selected vs whole-document builder.
        let whole = build_runtime_snapshot(&schema, &store.to_snapshot(), &metadata).unwrap();
        let all_selected = build_runtime_snapshot_from_view_selecting(
            &schema,
            &view,
            &metadata,
            true,
            |_, _| Ok(true),
        )
        .unwrap();
        assert_eq!(all_selected, whole);

        // Dropped nodes must still enforce frame, velocity, tagged-type, and name validation.
        for bad_node in [
            json!({"id": "bad-cf", "class_name": "Part", "properties": {"CFrame": {"position": [1.0, 2.0], "rotation_id": 2}}}),
            json!({"id": "bad-pv", "class_name": "Part", "properties": {"ReplicationPV": {"position": [1.0, 2.0, 3.0], "rotation": 1, "decoded_velocities": [[1.0, 2.0]]}}}),
            json!({"id": "bad-faces", "class_name": "Part", "properties": {"Faces": {"$faces": 99}}}),
            json!({"id": "bad-name", "class_name": "Player", "properties": {"Name": {"$bytes_hex": "zz"}}}),
        ] {
            let bad_store = WorldStore::from_snapshot(&json!({
                "version": 1,
                "sequence": 1,
                "nodes": [
                    {"id": "ws", "class_name": "Workspace", "top_container_flags": [true, true], "properties": {}},
                    bad_node
                ]
            }))
            .unwrap();
            assert!(
                build_runtime_snapshot_from_view_selecting(
                    &schema,
                    &bad_store.view(),
                    &RuntimeSnapshotMetadata::default(),
                    false,
                    |_, root| Ok(root),
                )
                .is_err()
            );
        }
    }
}
