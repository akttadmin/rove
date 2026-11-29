//! turn accepted world updates into the shape the luau bridge understands.
//! the view is from just before this batch. we only use it to look up classes,
//! so this path never rebuilds or serializes the whole world.

use crate::{
    runtime_snapshot::{
        class_transform_flags_for_map, decode_name_hex, may_need_cframe_wrap,
        normalize_cframe_in_place, normalize_node_values_with_flags, received_velocity,
        single_entry_object, validate_normalized_node_values, validate_tagged_property_value,
        CLASS_HAS_CFRAME, CLASS_HAS_LOWER_SIZE, CLASS_HAS_PV,
    },
    schema::Schema,
    session::SessionRecord,
    world::{ReadOnlyNode, WorldView},
};
use serde_json::{Map, Value};
use std::collections::{HashMap, HashSet};
use std::sync::Arc;

pub type ClassPropertyTypeIndex = HashMap<String, HashMap<String, u8>>;
pub type ServiceRootMap = HashMap<String, (String, String)>;

/// A normalized worker update plus packet side channels that must remain
/// associated with this receipt batch for session-owned consumers.
#[derive(Clone, Debug, PartialEq)]
pub struct NormalizedRuntimeDelta {
    /// Value to pass as `delta` to the existing persistent Luau worker.
    pub worker_delta: Value,
    pub property_changes: Vec<Value>,
    pub pings: Vec<Value>,
    pub tags: Vec<i32>,
    pub regions: Vec<Value>,
    pub metadata: Vec<Value>,
    /// Create IDs whose heavy sections were omitted because the matching final
    /// immutable view owns the exact, unmodified create record.
    pub compact_create_ids: Vec<String>,
}

/// The worker-owned portion of a normalized receipt. VM callers that already
/// retain the original `SessionRecord` can use this to avoid cloning its
/// session-owned side-channel vectors.
#[derive(Clone, Debug, PartialEq)]
pub struct NormalizedWorkerDelta {
    /// Value to pass as `delta` to the existing persistent Luau worker.
    pub worker_delta: Value,
    /// Create IDs whose heavy sections were omitted because the matching final
    /// immutable view owns the exact, unmodified create record.
    pub compact_create_ids: Vec<String>,
}

/// Reusable schema-derived type index for an incremental session. Construct
/// once after the schema arrives, then normalize every accepted packet without
/// rescanning classes or rebuilding property maps.
#[derive(Clone, Debug)]
pub struct RuntimeDeltaNormalizer {
    class_property_types: Arc<ClassPropertyTypeIndex>,
    class_transform_flags: Arc<HashMap<String, u8>>,
    service_roots: Arc<ServiceRootMap>,
    datamodel_root: Arc<str>,
}

fn build_transform_flags(index: &ClassPropertyTypeIndex) -> Arc<HashMap<String, u8>> {
    let mut flags_map = HashMap::new();
    for (class_name, types) in index {
        let flags = class_transform_flags_for_map(types);
        if flags != 0 {
            flags_map.insert(class_name.clone(), flags);
        }
    }
    flags_map.shrink_to_fit();
    Arc::new(flags_map)
}

impl RuntimeDeltaNormalizer {
    /// Build a shareable `Arc<ClassPropertyTypeIndex>` once from a validated schema.
    pub fn build_class_property_types(schema: &Schema) -> Result<Arc<ClassPropertyTypeIndex>, String> {
        validate_schema(schema)?;
        let mut class_property_types = HashMap::with_capacity(schema.classes.len());
        let mut flags_map = HashMap::new();
        for class in &schema.classes {
            let prop_len = class.properties.len() + class.isr_properties.len();
            let mut types = HashMap::with_capacity(prop_len);
            let mut flags = 0u8;
            for property_id in class
                .properties
                .iter()
                .copied()
                .chain(class.isr_properties.iter().map(|&id| id as usize))
            {
                let property = &schema.properties[property_id];
                let type_id = property.type_id;
                if matches!(type_id, 26 | 27 | 50 | 51 | 57) {
                    flags |= CLASS_HAS_CFRAME;
                }
                if type_id == 57 && property.name == "ReplicationPV" {
                    flags |= CLASS_HAS_PV;
                }
                if type_id == 22 && property.name == "size" {
                    flags |= CLASS_HAS_LOWER_SIZE;
                }
                types.insert(property.name.clone(), type_id);
            }
            if flags != 0 {
                flags_map.insert(class.name.clone(), flags);
            }
            class_property_types.insert(class.name.clone(), types);
        }
        let _ = flags_map;
        Ok(Arc::new(class_property_types))
    }

    /// Construct a normalizer sharing an already-built `Arc<ClassPropertyTypeIndex>`.
    pub fn with_class_property_types(class_property_types: Arc<ClassPropertyTypeIndex>) -> Self {
        let class_transform_flags = build_transform_flags(&class_property_types);
        Self {
            class_property_types,
            class_transform_flags,
            service_roots: Arc::new(HashMap::new()),
            datamodel_root: Arc::from("__world_snapshot_datamodel__"),
        }
    }

    pub fn new(schema: &Schema) -> Result<Self, String> {
        validate_schema(schema)?;
        let mut class_property_types = HashMap::with_capacity(schema.classes.len());
        let mut flags_map = HashMap::new();
        for class in &schema.classes {
            let prop_len = class.properties.len() + class.isr_properties.len();
            let mut types = HashMap::with_capacity(prop_len);
            let mut flags = 0u8;
            for property_id in class
                .properties
                .iter()
                .copied()
                .chain(class.isr_properties.iter().map(|&id| id as usize))
            {
                let property = &schema.properties[property_id];
                let type_id = property.type_id;
                if matches!(type_id, 26 | 27 | 50 | 51 | 57) {
                    flags |= CLASS_HAS_CFRAME;
                }
                if type_id == 57 && property.name == "ReplicationPV" {
                    flags |= CLASS_HAS_PV;
                }
                if type_id == 22 && property.name == "size" {
                    flags |= CLASS_HAS_LOWER_SIZE;
                }
                types.insert(property.name.clone(), type_id);
            }
            if flags != 0 {
                flags_map.insert(class.name.clone(), flags);
            }
            class_property_types.insert(class.name.clone(), types);
        }
        flags_map.shrink_to_fit();
        Ok(Self {
            class_property_types: Arc::new(class_property_types),
            class_transform_flags: Arc::new(flags_map),
            service_roots: Arc::new(HashMap::new()),
            datamodel_root: Arc::from("__world_snapshot_datamodel__"),
        })
    }

    #[inline]
    pub fn class_property_types(&self) -> &Arc<ClassPropertyTypeIndex> {
        &self.class_property_types
    }

    #[inline]
    pub fn shared_service_roots(&self) -> &Arc<ServiceRootMap> {
        &self.service_roots
    }

    #[inline]
    pub fn shared_projection_parts(&self) -> (Arc<ClassPropertyTypeIndex>, Arc<ServiceRootMap>) {
        (
            Arc::clone(&self.class_property_types),
            Arc::clone(&self.service_roots),
        )
    }

    pub fn projection_parts(
        &self,
    ) -> (
        Arc<ClassPropertyTypeIndex>,
        HashMap<String, (String, String)>,
    ) {
        (
            Arc::clone(&self.class_property_types),
            (*self.service_roots).clone(),
        )
    }

    /// Retain the small, explicit service map from the initial VM snapshot.
    /// A wire top container can reference the server DataModel, which is not
    /// sent as an ordinary node. Repeated full records must keep the same
    /// local DataModel projection as initialization, regardless of wire ID.
    /// Ordinary unparented instances remain unparented in both stores.
    pub fn bind_snapshot_services(&mut self, snapshot: &Value) -> Result<(), String> {
        let nodes = snapshot
            .get("nodes")
            .and_then(Value::as_array)
            .ok_or("snapshot nodes missing")?;
        let services = snapshot
            .get("services")
            .and_then(Value::as_object)
            .ok_or("snapshot services missing")?;
        if services.len() > 128 {
            return Err("too many snapshot services".into());
        }
        let mut datamodel_node = None;
        for node in nodes {
            if node.get("class_name").and_then(Value::as_str) == Some("DataModel") {
                if datamodel_node.is_some() {
                    return Err("multiple DataModel roots".into());
                }
                datamodel_node = Some(node);
            }
        }
        let root = match datamodel_node {
            Some(node) => node["id"].as_str().ok_or("invalid DataModel id")?,
            None => "__world_snapshot_datamodel__",
        };
        let mut roots = HashMap::with_capacity(services.len());
        for (class, value) in services {
            let id = value.as_str().ok_or("invalid service id")?;
            let node = nodes
                .iter()
                .find(|n| n["id"] == id)
                .ok_or("unknown service id")?;
            if node["class_name"] != *class || id == root || roots.contains_key(id) {
                return Err("ambiguous service root".into());
            }
            // Preserve an explicitly supplied parent. The absent wire parent
            // is the only case where the local DataModel relationship applies.
            let parent = node.get("parent").and_then(Value::as_str).unwrap_or(root);
            roots.insert(id.to_owned(), (class.clone(), parent.to_owned()));
        }
        self.datamodel_root = Arc::from(root);
        self.service_roots = Arc::new(roots);
        Ok(())
    }

    pub fn normalize(
        &mut self,
        pre_receipt_view: &WorldView,
        record: &SessionRecord,
        initial_replication_complete: bool,
    ) -> Result<NormalizedRuntimeDelta, String> {
        self.normalize_record(pre_receipt_view, None, record, initial_replication_complete)
    }

    /// Normalize a receipt for a VM caller that consumes side channels from
    /// the original `SessionRecord` separately. This returns only the worker
    /// update and compact-create bindings, avoiding clones of pings, regions,
    /// metadata, tags, and property changes.
    pub fn normalize_worker(
        &mut self,
        pre_receipt_view: &WorldView,
        record: &SessionRecord,
        initial_replication_complete: bool,
    ) -> Result<NormalizedWorkerDelta, String> {
        self.normalize_worker_record(pre_receipt_view, None, record, initial_replication_complete)
    }

    /// Normalize against the matching post-receipt view. Unambiguous create
    /// records can then emit compact headers plus IDs that the caller must
    /// verify and bind to that same view.
    pub fn normalize_for_shared_view(
        &mut self,
        pre_receipt_view: &WorldView,
        post_receipt_view: &WorldView,
        record: &SessionRecord,
        initial_replication_complete: bool,
    ) -> Result<NormalizedRuntimeDelta, String> {
        self.normalize_record(
            pre_receipt_view,
            Some(post_receipt_view),
            record,
            initial_replication_complete,
        )
    }

    /// Shared-view variant of [`Self::normalize_worker`]. Eligible creates
    /// can emit compact headers while this result identifies the nodes that
    /// must be verified and bound to the supplied post-receipt view.
    pub fn normalize_for_shared_view_worker(
        &mut self,
        pre_receipt_view: &WorldView,
        post_receipt_view: &WorldView,
        record: &SessionRecord,
        initial_replication_complete: bool,
    ) -> Result<NormalizedWorkerDelta, String> {
        self.normalize_worker_record(
            pre_receipt_view,
            Some(post_receipt_view),
            record,
            initial_replication_complete,
        )
    }

    fn normalize_record(
        &mut self,
        pre_receipt_view: &WorldView,
        post_receipt_view: Option<&WorldView>,
        record: &SessionRecord,
        initial_replication_complete: bool,
    ) -> Result<NormalizedRuntimeDelta, String> {
        let worker = self.normalize_worker_record(
            pre_receipt_view,
            post_receipt_view,
            record,
            initial_replication_complete,
        )?;
        Ok(NormalizedRuntimeDelta {
            worker_delta: worker.worker_delta,
            property_changes: record.property_changes.clone(),
            pings: record.pings.clone(),
            tags: record.tags.clone(),
            regions: record.regions.clone(),
            metadata: record.metadata.clone(),
            compact_create_ids: worker.compact_create_ids,
        })
    }

    fn normalize_worker_record(
        &mut self,
        pre_receipt_view: &WorldView,
        post_receipt_view: Option<&WorldView>,
        record: &SessionRecord,
        initial_replication_complete: bool,
    ) -> Result<NormalizedWorkerDelta, String> {
        let envelope = record
            .world_delta
            .compact()
            .as_object()
            .ok_or("session world delta must be an object")?;
        if envelope.get("version").and_then(Value::as_u64) != Some(1)
            || envelope.get("delta").and_then(Value::as_bool) != Some(true)
        {
            return Err("session record has an invalid world delta envelope".into());
        }
        let target_sequence = envelope
            .get("sequence")
            .and_then(Value::as_u64)
            .ok_or("session world delta sequence must be unsigned")?;
        let base_sequence = pre_receipt_view.sequence();
        if target_sequence < base_sequence {
            return Err("session world delta predates the supplied pre-receipt view".into());
        }
        if target_sequence != record.world_sequence {
            return Err("session record and world delta sequence disagree".into());
        }
        if post_receipt_view.is_some_and(|view| view.sequence() != target_sequence) {
            return Err("post-receipt view does not match the session record".into());
        }
        let actions = envelope
            .get("actions")
            .and_then(Value::as_array)
            .ok_or("session world delta actions must be an array")?;
        if actions
            .first()
            .and_then(|action| action.get("sequence"))
            .and_then(Value::as_u64)
            .is_some_and(|sequence| sequence <= base_sequence)
        {
            return Err("session world delta needs a view captured before its first action".into());
        }
        validate_event_records(actions, &record.events)?;

        let mut compact_candidates = post_receipt_view
            .map(|view| eligible_compact_creates(actions, view))
            .unwrap_or_default();
        let mut compact_create_ids = Vec::with_capacity(compact_candidates.len());

        let pre_view_empty = pre_receipt_view.node_count() == 0;
        let mut normalized_actions = Vec::with_capacity(actions.len());
        let mut created_classes = HashMap::<&str, &str>::new();
        let mut removed = HashSet::<&str>::new();
        let mut next_service_roots: Option<ServiceRootMap> = None;
        let mut service_updates = Map::new();
        let mut last_sequence = None;
        for (action_index, source) in actions.iter().enumerate() {
            let object = source
                .as_object()
                .ok_or("session world action must be an object")?;
            let sequence = object
                .get("sequence")
                .and_then(Value::as_u64)
                .ok_or("session world action sequence must be unsigned")?;
            if sequence > target_sequence || last_sequence.is_some_and(|last| sequence <= last) {
                return Err("session world action ordering is invalid".into());
            }
            last_sequence = Some(sequence);

            let kind = object
                .get("kind")
                .and_then(Value::as_str)
                .ok_or("session world action kind must be a string")?;
            let id = object.get("id").and_then(Value::as_str).unwrap_or("");
            match kind {
                "create" => {
                    let source_node = object
                        .get("node")
                        .ok_or("create action node is missing")?;
                    let class_name = source_node
                        .get("class_name")
                        .and_then(Value::as_str)
                        .filter(|value| !value.is_empty())
                        .ok_or("create node class_name must be a non-empty string")?;
                    let node_id = source_node
                        .get("id")
                        .and_then(Value::as_str)
                        .filter(|value| !value.is_empty())
                        .ok_or("create node id must be a non-empty string")?;
                    if !id.is_empty() && id != node_id {
                        return Err("create action id differs from node id".into());
                    }
                    let service = top_container_service(source, &self.datamodel_root)?;
                    let compacted_post_node = compact_candidates.remove(node_id);
                    let active_services: &ServiceRootMap =
                        next_service_roots.as_ref().unwrap_or(&self.service_roots);
                    let service_entry = if active_services.is_empty() {
                        None
                    } else {
                        active_services.get(node_id)
                    };

                    let mut action = if let Some(ref post_node) = compacted_post_node {
                        // Fast-path packed properties: read shared `Name` directly
                        // from the post-receipt `ReadOnlyNode` instead of calling
                        // `action_owned`, which would unpack the entire `PackedProperties` map.
                        let raw_name_prop = source_node
                            .get("properties")
                            .and_then(|p| p.get("Name"));
                        let shared_name = if source_node.get("name").is_none()
                            && !matches!(raw_name_prop, None | Some(Value::String(_)))
                            && record.world_delta.has_shared_field(action_index, "Name")
                        {
                            Some(post_node.property("Name"))
                        } else {
                            None
                        };
                        compact_create_action(source, sequence, service_entry, shared_name)?
                    } else {
                        record.world_delta.action_owned(action_index)?
                    };

                    let node = action
                        .get_mut("node")
                        .ok_or("create action node is missing")?;
                    // Mirror canonical creation semantics before compacting the
                    // VM view. Explicit malformed blobs must remain unknown.
                    let mut fresh_origin_cached: Option<bool> = None;
                    let mut is_fresh_complete = |node_obj: &Map<String, Value>| -> bool {
                        if node_obj.get("received_creation_complete") != Some(&Value::Bool(true)) {
                            return false;
                        }
                        *fresh_origin_cached.get_or_insert_with(|| {
                            !created_classes.contains_key(node_id)
                                && (pre_view_empty
                                    || removed.contains(node_id)
                                    || !pre_receipt_view.contains(node_id))
                        })
                    };
                    {
                        let node_obj = node.as_object_mut().ok_or("create node must be an object")?;
                        if let Some(ref post_node) = compacted_post_node {
                            let attr_blob = post_node.property("AttributesReplicate");
                            let fresh_attrs = attr_blob.is_none()
                                && !node_obj.contains_key("attributes_known")
                                && is_fresh_complete(node_obj);
                            apply_creation_attributes(node_obj, attr_blob.as_ref(), fresh_attrs);

                            let tag_blob = post_node.property("Tags");
                            let fresh_tags = tag_blob.is_none()
                                && !node_obj.contains_key("collection_tags_known")
                                && !node_obj.contains_key("collection_tags")
                                && is_fresh_complete(node_obj);
                            apply_creation_tags(node_obj, tag_blob.as_ref(), fresh_tags);
                        } else {
                            let has_attr_blob = node_obj
                                .get("properties")
                                .and_then(|p| p.get("AttributesReplicate"))
                                .is_some();
                            if has_attr_blob {
                                let snap = crate::received_attributes::snapshot(
                                    &node_obj["properties"]["AttributesReplicate"],
                                );
                                node_obj.extend(snap);
                            } else if !node_obj.contains_key("attributes_known")
                                && is_fresh_complete(node_obj)
                            {
                                apply_creation_attributes(node_obj, None, true);
                            }

                            let has_tag_blob = node_obj
                                .get("properties")
                                .and_then(|p| p.get("Tags"))
                                .is_some();
                            if has_tag_blob {
                                let snap = crate::received_tags::snapshot(
                                    &node_obj["properties"]["Tags"],
                                );
                                node_obj.extend(snap);
                            } else if !node_obj.contains_key("collection_tags_known")
                                && !node_obj.contains_key("collection_tags")
                                && is_fresh_complete(node_obj)
                            {
                                apply_creation_tags(node_obj, None, true);
                            }
                        }
                    }

                    if compacted_post_node.is_some() {
                        compact_create_ids.push(node_id.to_owned());
                    } else {
                        let types = self.class_property_types.get(class_name);
                        let class_flags = self
                            .class_transform_flags
                            .get(class_name)
                            .copied()
                            .unwrap_or(0);
                        normalize_create_node(node, types, class_flags, sequence)?;
                        if let Some((service_class, parent)) = service_entry {
                            if service_class != class_name {
                                return Err("received service changed class".into());
                            }
                            if node.get("destroyed").and_then(Value::as_bool) != Some(true) {
                                node["parent"] = Value::String(parent.clone());
                            }
                        }
                    }
                    if let Some((service_class, parent)) = service {
                        if service_class != class_name {
                            return Err("top container class differs from its service name".into());
                        }
                        let roots = next_service_roots
                            .get_or_insert_with(|| (*self.service_roots).clone());
                        if roots.iter().any(|(existing_id, (class, _))| {
                            existing_id != node_id && class == &service_class
                        }) {
                            return Err(
                                "multiple top containers have the same service class".into()
                            );
                        }
                        if node.get("destroyed").and_then(Value::as_bool) == Some(true) {
                            roots.remove(node_id);
                            service_updates.insert(service_class, Value::Null);
                        } else {
                            node["parent"] = Value::String(parent.clone());
                            roots.insert(node_id.to_owned(), (service_class.clone(), parent));
                            service_updates.insert(service_class, Value::String(node_id.to_owned()));
                        }
                    }
                    created_classes.insert(node_id, class_name);
                    removed.remove(node_id);
                    if id.is_empty() {
                        action["id"] = Value::String(node_id.to_owned());
                    }
                    normalized_actions.push(action);
                }
                "set" => {
                    if id.is_empty() {
                        return Err("set action id must be a non-empty string".into());
                    }
                    let mut action = record.world_delta.action_owned(action_index)?;
                    if let Some(blob) = action.get("fields").and_then(|f| f.get("AttributesReplicate")) {
                        action["attribute_snapshot"] = Value::Object(crate::received_attributes::snapshot(blob));
                    }
                    if let Some(blob) = action.get("fields").and_then(|f| f.get("Tags")) {
                        action["tag_snapshot"] = Value::Object(crate::received_tags::snapshot(blob));
                    }
                    let class_name = created_classes.get(id).copied().or_else(|| {
                        (!pre_view_empty && !removed.contains(id))
                            .then(|| pre_receipt_view.class_name(id))
                            .flatten()
                    });
                    if let Some(class_name) = class_name {
                        let flags = self
                            .class_transform_flags
                            .get(class_name)
                            .copied()
                            .unwrap_or(0);
                        normalize_set_fields_with_flags(
                            &mut action,
                            self.class_property_types.get(class_name),
                            flags,
                        )?;
                    }
                    let active_services: &ServiceRootMap =
                        next_service_roots.as_ref().unwrap_or(&self.service_roots);
                    if !active_services.is_empty()
                        && action.get("fields").and_then(|f| f.get("Parent")).is_some()
                    {
                        if let Some((_, parent)) = active_services.get(id) {
                            action["fields"]["Parent"] =
                                single_entry_object("$ref", Value::String(parent.clone()));
                        }
                    }
                    normalized_actions.push(action);
                }
                "remove" => {
                    if !id.is_empty() {
                        removed.insert(id);
                        created_classes.remove(id);
                        let active_services: &ServiceRootMap =
                            next_service_roots.as_ref().unwrap_or(&self.service_roots);
                        if !active_services.is_empty() && active_services.contains_key(id) {
                            let roots = next_service_roots
                                .get_or_insert_with(|| (*self.service_roots).clone());
                            if let Some((class, _)) = roots.remove(id) {
                                service_updates.insert(class, Value::Null);
                            }
                        }
                    }
                    normalized_actions.push(source.clone());
                }
                "event" => {
                    if id.is_empty() {
                        return Err("event action id must be a non-empty string".into());
                    }
                    let name = object.get("name").and_then(Value::as_str);
                    let Some(src_args) = object.get("arguments").and_then(Value::as_array) else {
                        return Err("event action needs a name and argument array".into());
                    };
                    if name.is_none() {
                        return Err("event action needs a name and argument array".into());
                    }
                    let remote_invoke = name == Some("RemoteOnInvokeClient");
                    let client_event = name == Some("OnClientEvent");
                    let needs_variant_norm = if remote_invoke {
                        src_args.len() == 2
                            && src_args[1]
                                .as_array()
                                .is_some_and(|tuple| tuple.iter().any(contains_remote_variant))
                    } else if client_event {
                        src_args.iter().any(contains_remote_variant)
                    } else {
                        false
                    };
                    let mut action = source.clone();
                    if needs_variant_norm {
                        let arguments = action["arguments"].as_array_mut().unwrap();
                        if remote_invoke {
                            if let Some(tuple) = arguments[1].as_array_mut() {
                                for argument in tuple {
                                    normalize_remote_variant_in_place(argument, 0)?;
                                }
                            }
                        } else {
                            for argument in arguments {
                                normalize_remote_variant_in_place(argument, 0)?;
                            }
                        }
                    }
                    normalized_actions.push(action);
                }
                "attribute" => {
                    if id.is_empty()
                        || !object.get("attribute_update").is_some_and(Value::is_object)
                    {
                        return Err("attribute action needs an id and update object".into());
                    }
                    normalized_actions.push(source.clone());
                }
                other => return Err(format!("unsupported session world action {other:?}")),
            }
        }

        if let Some(roots) = next_service_roots {
            self.service_roots = Arc::new(roots);
        }
        let extra = usize::from(!service_updates.is_empty())
            + usize::from(initial_replication_complete || record.tags.contains(&13));
        let mut delta_map = Map::with_capacity(4 + extra);
        delta_map.insert("version".into(), Value::from(1));
        delta_map.insert("delta".into(), Value::Bool(true));
        delta_map.insert("sequence".into(), Value::from(target_sequence));
        delta_map.insert("actions".into(), Value::Array(normalized_actions));
        if !service_updates.is_empty() {
            delta_map.insert("services".into(), Value::Object(service_updates));
        }
        if initial_replication_complete || record.tags.contains(&13) {
            delta_map.insert("initial_replication_complete".into(), Value::Bool(true));
        }
        Ok(NormalizedWorkerDelta {
            worker_delta: Value::Object(delta_map),
            compact_create_ids,
        })
    }
}

fn top_container_service(
    action: &Value,
    default_parent: &str,
) -> Result<Option<(String, String)>, String> {
    let Some(node) = action.get("node") else {
        return Ok(None);
    };
    let Some(flags) = node.get("top_container_flags") else {
        return Ok(None);
    };
    let flags = flags
        .as_array()
        .filter(|values| values.len() == 2 && values.iter().all(Value::is_boolean))
        .ok_or("top-container flags must be a pair of booleans")?;
    let _ = flags;
    let class_name = node
        .get("class_name")
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .ok_or("top container class_name must be a non-empty string")?
        .to_owned();
    let parent = match node.get("parent") {
        Some(Value::String(parent)) => parent.clone(),
        Some(Value::Object(reference))
            if reference.len() == 1 && reference.get("$ref").and_then(Value::as_str).is_some() =>
        {
            reference["$ref"].as_str().unwrap().to_owned()
        }
        None | Some(Value::Null) => default_parent.to_owned(),
        _ => return Err("top container parent must be null or an instance reference".into()),
    };
    Ok(Some((class_name, parent)))
}

#[inline]
fn apply_creation_attributes(
    node_obj: &mut Map<String, Value>,
    blob: Option<&Value>,
    fresh_complete: bool,
) {
    if let Some(blob) = blob {
        node_obj.extend(crate::received_attributes::snapshot(blob));
    } else if fresh_complete {
        node_obj.insert("attributes".to_owned(), Value::Object(Map::new()));
        node_obj.insert("attributes_known".to_owned(), Value::Bool(true));
        node_obj.insert(
            "attributes_origin".to_owned(),
            Value::String("constructor_default".to_owned()),
        );
    }
}

#[inline]
fn apply_creation_tags(
    node_obj: &mut Map<String, Value>,
    blob: Option<&Value>,
    fresh_complete: bool,
) {
    if let Some(blob) = blob {
        node_obj.extend(crate::received_tags::snapshot(blob));
    } else if fresh_complete {
        node_obj.insert("collection_tags".to_owned(), Value::Array(Vec::new()));
        node_obj.insert("collection_tags_known".to_owned(), Value::Bool(true));
        node_obj.insert(
            "collection_tags_origin".to_owned(),
            Value::String("constructor_default".to_owned()),
        );
    }
}

#[inline]
fn contains_remote_variant(value: &Value) -> bool {
    value
        .as_object()
        .is_some_and(|obj| obj.contains_key("$remote_variant"))
}

/// Convert a single committed record, using a WorldView captured before the
/// record was ingested. Session loops should retain a
/// [`RuntimeDeltaNormalizer`] and call `.normalize()`.
pub fn normalize_session_record(
    schema: &Schema,
    pre_receipt_view: &WorldView,
    record: &SessionRecord,
    initial_replication_complete: bool,
) -> Result<NormalizedRuntimeDelta, String> {
    RuntimeDeltaNormalizer::new(schema)?.normalize(
        pre_receipt_view,
        record,
        initial_replication_complete,
    )
}

/// Convert a single committed record using a shared `Arc<ClassPropertyTypeIndex>`
/// without rebuilding the schema property table.
pub fn normalize_session_record_with_types(
    class_property_types: Arc<ClassPropertyTypeIndex>,
    pre_receipt_view: &WorldView,
    record: &SessionRecord,
    initial_replication_complete: bool,
) -> Result<NormalizedRuntimeDelta, String> {
    RuntimeDeltaNormalizer::with_class_property_types(class_property_types).normalize(
        pre_receipt_view,
        record,
        initial_replication_complete,
    )
}

fn eligible_compact_creates<'a>(
    actions: &'a [Value],
    post_view: &WorldView,
) -> HashMap<&'a str, ReadOnlyNode> {
    let mut create_count = 0usize;
    for action in actions {
        if action.get("kind").and_then(Value::as_str) == Some("create") {
            create_count += 1;
        }
    }
    if create_count == 0 {
        return HashMap::new();
    }
    // Track only created IDs so packets with many `set`/`remove` updates on
    // pre-existing nodes never hash or insert non-created IDs.
    let mut candidates =
        HashMap::<&'a str, Option<(u64, &'a str)>>::with_capacity(create_count);
    for action in actions {
        if action.get("kind").and_then(Value::as_str) != Some("create") {
            continue;
        }
        let Some(node) = action.get("node") else {
            continue;
        };
        let id = action
            .get("id")
            .and_then(Value::as_str)
            .or_else(|| node.get("id").and_then(Value::as_str));
        let Some(id) = id else {
            continue;
        };
        if candidates.contains_key(id) {
            candidates.insert(id, None);
            continue;
        }
        let meta = match (
            node.get("id").and_then(Value::as_str),
            node.get("class_name").and_then(Value::as_str),
            action.get("sequence").and_then(Value::as_u64),
        ) {
            (Some(nid), Some(class_name), Some(sequence)) if nid == id => {
                Some((sequence, class_name))
            }
            _ => None,
        };
        candidates.insert(id, meta);
    }
    for action in actions {
        let Some(kind) = action.get("kind").and_then(Value::as_str) else {
            continue;
        };
        if matches!(kind, "set" | "remove") {
            if let Some(id) = action.get("id").and_then(Value::as_str) {
                if let Some(slot) = candidates.get_mut(id) {
                    *slot = None;
                }
            }
        }
    }
    let mut eligible = HashMap::with_capacity(candidates.len());
    for (id, meta) in candidates {
        let Some((sequence, class_name)) = meta else {
            continue;
        };
        if let Some(record) = post_view.read_only_node(id) {
            if record.class_name() == class_name && record.created_sequence() == Some(sequence) {
                eligible.insert(id, record);
            }
        }
    }
    eligible
}

/// Build a small create action without cloning the property, origin, or
/// revision trees. The caller only uses this after final-view eligibility has
/// been proven and receives the ID separately for mandatory native binding.
fn compact_create_action(
    action: &Value,
    sequence: u64,
    service_root: Option<&(String, String)>,
    shared_name_override: Option<Option<Value>>,
) -> Result<Value, String> {
    let action_object = action
        .as_object()
        .ok_or("session world action must be an object")?;
    let node = action_object
        .get("node")
        .and_then(Value::as_object)
        .ok_or("create node must be an object")?;
    let class_name = node
        .get("class_name")
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .ok_or("create node class_name must be a non-empty string")?;
    let node_id = node
        .get("id")
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .ok_or("create node id must be a non-empty string")?;
    if action_object
        .get("id")
        .and_then(Value::as_str)
        .is_some_and(|id| id != node_id)
    {
        return Err("create action id differs from node id".into());
    }

    let parse_name_prop = |prop: Option<&Value>| -> Result<String, String> {
        match prop {
            Some(Value::String(name)) => Ok(name.to_owned()),
            Some(Value::Object(value)) if value.len() == 1 && value.contains_key("$bytes_hex") => {
                decode_name_hex(
                    value["$bytes_hex"]
                        .as_str()
                        .ok_or("encoded Name bytes must be hexadecimal text")?,
                )
            }
            Some(_) => Err("create node Name property must be text when present".into()),
            None => Ok(class_name.to_owned()),
        }
    };

    let name = match node.get("name") {
        Some(Value::String(name)) => name.to_owned(),
        Some(_) => return Err("create node name must be text when present".into()),
        None => match shared_name_override {
            Some(ref resolved) => parse_name_prop(resolved.as_ref())?,
            None => parse_name_prop(
                node.get("properties")
                    .and_then(|properties| properties.get("Name")),
            )?,
        },
    };
    let mut parent = match node.get("parent") {
        None => None,
        Some(Value::Null) => Some(Value::Null),
        Some(Value::String(parent)) => Some(Value::String(parent.clone())),
        Some(Value::Object(reference))
            if reference.len() == 1 && reference.get("$ref").and_then(Value::as_str).is_some() =>
        {
            Some(Value::String(reference["$ref"].as_str().unwrap().to_owned()))
        }
        Some(_) => return Err("create node parent must be null or an instance reference".into()),
    };
    let properties = match node.get("properties") {
        Some(Value::Object(properties)) => properties,
        _ => return Err("create node properties must be an object".into()),
    };
    match node.get("origins") {
        None | Some(Value::Object(_)) => {}
        Some(_) => return Err("create node origins must be an object".into()),
    }
    let revisions = match node.get("property_revisions") {
        None => None,
        Some(Value::Object(values)) => Some(values),
        Some(_) => return Err("create node property_revisions must be an object".into()),
    };
    validate_normalized_node_values(properties, revisions, Some(sequence))?;
    if let Some((service_class, service_parent)) = service_root {
        if service_class != class_name {
            return Err("received service changed class".into());
        }
        if node.get("destroyed").and_then(Value::as_bool) != Some(true) {
            parent = Some(Value::String(service_parent.clone()));
        }
    }

    let mut compact_node = Map::with_capacity(node.len().saturating_sub(3) + 2);
    for (key, value) in node {
        if matches!(
            key.as_str(),
            "properties" | "origins" | "property_revisions" | "top_container_flags"
        ) {
            continue;
        }
        if key != "name" && key != "parent" {
            compact_node.insert(key.clone(), value.clone());
        }
    }
    compact_node.insert("name".into(), Value::String(name));
    if let Some(parent) = parent {
        compact_node.insert("parent".into(), parent);
    }
    let mut compact_action = Map::with_capacity(action_object.len() + 1);
    for (key, value) in action_object {
        if key != "node" {
            compact_action.insert(key.clone(), value.clone());
        }
    }
    if !action_object
        .get("id")
        .and_then(Value::as_str)
        .is_some_and(|id| !id.is_empty())
    {
        compact_action.insert("id".into(), Value::String(node_id.to_owned()));
    }
    compact_action.insert("node".into(), Value::Object(compact_node));
    Ok(Value::Object(compact_action))
}

/// Convert one typed replication `Variant` into the data representation used
/// by the Luau host. The host also calls this at its authenticated event
/// boundary so a raw typed value cannot leak through an alternate receipt
/// path.
pub fn normalize_remote_variant(value: &Value, depth: usize) -> Result<Value, String> {
    if depth > 16 {
        return Err("remote value nesting exceeds limit".into());
    }
    let Some(typed) = value.get("$remote_variant") else {
        return Ok(value.clone());
    };
    let kind = typed
        .get("type")
        .and_then(Value::as_u64)
        .and_then(|kind| u8::try_from(kind).ok())
        .ok_or("remote variant type is invalid")?;
    let raw = typed
        .get("value")
        .ok_or("remote variant value is missing")?;
    match kind {
        29 | 30 => {
            let items = raw.as_array().ok_or("remote array value is invalid")?;
            let mut values = Vec::with_capacity(items.len());
            for item in items {
                values.push(normalize_remote_variant(item, depth + 1)?);
            }
            Ok(single_entry_object("$remote_array", Value::Array(values)))
        }
        31 | 32 => {
            let items = raw.as_array().ok_or("remote dictionary value is invalid")?;
            let mut entries = Vec::with_capacity(items.len());
            for entry in items {
                let pair = entry
                    .as_array()
                    .filter(|pair| pair.len() == 2)
                    .ok_or("remote dictionary entry is invalid")?;
                let key = &pair[0];
                if !key.is_string() && key.get("$bytes_hex").and_then(Value::as_str).is_none() {
                    return Err("remote dictionary key is invalid".into());
                }
                let normalized_val = normalize_remote_variant(&pair[1], depth + 1)?;
                entries.push(Value::Array(vec![key.clone(), normalized_val]));
            }
            Ok(single_entry_object("$remote_map", Value::Array(entries)))
        }
        27 => crate::rpc::normalize_received_cframe(raw).map_err(|error| error.to_string()),
        51 => {
            if raw.is_null() {
                Ok(Value::Null)
            } else {
                crate::rpc::normalize_received_cframe(raw).map_err(|error| error.to_string())
            }
        }
        40 => {
            let inner = raw
                .as_object()
                .filter(|m| m.len() == 1)
                .and_then(|m| m.get("$rect"))
                .unwrap_or(raw);
            let parts = inner
                .as_array()
                .filter(|parts| parts.len() == 2)
                .ok_or("remote Rect value is invalid")?;
            let wrap_v2 = |pt: &Value| {
                if pt
                    .as_object()
                    .is_some_and(|m| m.len() == 1 && m.contains_key("$vector2"))
                {
                    pt.clone()
                } else {
                    single_entry_object("$vector2", pt.clone())
                }
            };
            Ok(single_entry_object(
                "$rect",
                Value::Array(vec![wrap_v2(&parts[0]), wrap_v2(&parts[1])]),
            ))
        }
        41 => {
            if raw.is_array() {
                Ok(single_entry_object("$physical_properties", raw.clone()))
            } else {
                Ok(raw.clone())
            }
        }
        0 | 2 | 3 | 6 | 8 | 9 | 10 | 11 | 12 | 13 | 14 | 15 | 16 | 17 | 18 | 19 | 20 | 21
        | 22 | 24 | 25 | 26 | 28 | 33 | 34 | 35 | 36 | 37 | 38 | 39 | 42 | 43 | 44 | 46 | 47
        | 48 | 49 | 50 | 52 | 53 | 54 | 55 | 56 | 58 | 59 | 60 | 61 | 62 | 63 | 65 | 66 | 67
        | 68 | 69 | 70 | 71 => Ok(raw.clone()),
        // Truly unknown payloads keep the kind only, matching the documented
        // marker shape; the value is not required for scripts to run.
        _ => Ok(single_entry_object(
            "$unsupported_remote_type",
            Value::from(kind),
        )),
    }
}

fn normalize_remote_variant_in_place(value: &mut Value, depth: usize) -> Result<(), String> {
    if depth > 16 {
        return Err("remote value nesting exceeds limit".into());
    }
    let is_typed = value
        .as_object()
        .is_some_and(|obj| obj.contains_key("$remote_variant"));
    if !is_typed {
        return Ok(());
    }
    let Value::Object(mut outer) = std::mem::take(value) else {
        unreachable!();
    };
    let Some(Value::Object(mut typed)) = outer.remove("$remote_variant") else {
        return Err("remote variant type is invalid".into());
    };
    let kind = typed
        .get("type")
        .and_then(Value::as_u64)
        .and_then(|kind| u8::try_from(kind).ok())
        .ok_or("remote variant type is invalid")?;
    let mut raw = typed
        .remove("value")
        .ok_or("remote variant value is missing")?;
    *value = match kind {
        29 | 30 => {
            let Value::Array(mut items) = raw else {
                return Err("remote array value is invalid".into());
            };
            for item in &mut items {
                normalize_remote_variant_in_place(item, depth + 1)?;
            }
            single_entry_object("$remote_array", Value::Array(items))
        }
        31 | 32 => {
            let Value::Array(mut items) = raw else {
                return Err("remote dictionary value is invalid".into());
            };
            for entry in &mut items {
                let Some(pair) = entry.as_array_mut().filter(|pair| pair.len() == 2) else {
                    return Err("remote dictionary entry is invalid".into());
                };
                if !pair[0].is_string()
                    && pair[0].get("$bytes_hex").and_then(Value::as_str).is_none()
                {
                    return Err("remote dictionary key is invalid".into());
                }
                normalize_remote_variant_in_place(&mut pair[1], depth + 1)?;
            }
            single_entry_object("$remote_map", Value::Array(items))
        }
        27 => crate::rpc::normalize_received_cframe(&raw).map_err(|error| error.to_string())?,
        51 => {
            if raw.is_null() {
                Value::Null
            } else {
                crate::rpc::normalize_received_cframe(&raw).map_err(|error| error.to_string())?
            }
        }
        40 => {
            let unwrapped = match raw {
                Value::Object(mut m) if m.len() == 1 && m.contains_key("$rect") => {
                    m.remove("$rect").unwrap()
                }
                other => other,
            };
            let Value::Array(mut parts) = unwrapped else {
                return Err("remote Rect value is invalid".into());
            };
            if parts.len() != 2 {
                return Err("remote Rect value is invalid".into());
            }
            let max = parts.pop().unwrap();
            let min = parts.pop().unwrap();
            let wrap_v2 = |pt: Value| {
                if pt
                    .as_object()
                    .is_some_and(|m| m.len() == 1 && m.contains_key("$vector2"))
                {
                    pt
                } else {
                    single_entry_object("$vector2", pt)
                }
            };
            single_entry_object("$rect", Value::Array(vec![wrap_v2(min), wrap_v2(max)]))
        }
        41 => {
            if raw.is_array() {
                single_entry_object("$physical_properties", raw)
            } else {
                raw
            }
        }
        0 | 2 | 3 | 6 | 8 | 9 | 10 | 11 | 12 | 13 | 14 | 15 | 16 | 17 | 18 | 19 | 20 | 21
        | 22 | 24 | 25 | 26 | 28 | 33 | 34 | 35 | 36 | 37 | 38 | 39 | 42 | 43 | 44 | 46 | 47
        | 48 | 49 | 50 | 52 | 53 | 54 | 55 | 56 | 58 | 59 | 60 | 61 | 62 | 63 | 65 | 66 | 67
        | 68 | 69 | 70 | 71 => {
            let _ = &mut raw;
            raw
        }
        _ => single_entry_object("$unsupported_remote_type", Value::from(kind)),
    };
    Ok(())
}

fn validate_event_records(actions: &[Value], events: &[Value]) -> Result<(), String> {
    let mut action_events = actions
        .iter()
        .filter(|action| action.get("kind").and_then(Value::as_str) == Some("event"));
    for event in events {
        let action = action_events
            .next()
            .ok_or("session event metadata has no ordered event action")?;
        if event.get("key").and_then(Value::as_str) != action.get("id").and_then(Value::as_str)
            || event.get("name") != action.get("name")
            || event.get("arguments") != action.get("arguments")
        {
            return Err("session event metadata differs from the ordered world action".into());
        }
    }
    if action_events.next().is_some() {
        return Err("world delta has an event without session event metadata".into());
    }
    Ok(())
}

fn validate_schema(schema: &Schema) -> Result<(), String> {
    for (index, property) in schema.properties.iter().enumerate() {
        if property.id != index || property.class >= schema.classes.len() {
            return Err("schema property identifiers are invalid".into());
        }
    }
    for (index, class) in schema.classes.iter().enumerate() {
        if class.id != index {
            return Err("schema class identifiers are invalid".into());
        }
        for property_id in class.properties.iter().copied().chain(class.isr_properties.iter().map(|&id| id as usize)) {
            let property = schema
                .properties
                .get(property_id)
                .ok_or("schema class references a missing property")?;
            if property.class != class.id {
                return Err("schema class property belongs to another class".into());
            }
        }
    }
    Ok(())
}

fn normalize_create_node(
    node: &mut Value,
    types: Option<&HashMap<String, u8>>,
    class_flags: u8,
    sequence: u64,
) -> Result<(), String> {
    let object = node
        .as_object_mut()
        .ok_or("create node must be an object")?;
    object.remove("top_container_flags");
    let id_non_empty = {
        let class_name = object
            .get("class_name")
            .and_then(Value::as_str)
            .ok_or("create node class_name must be text")?;
        let id = object
            .get("id")
            .and_then(Value::as_str)
            .ok_or("create node id must be text")?;
        let name_to_insert = match object.get("name") {
            Some(Value::String(_)) => None,
            Some(_) => return Err("create node name must be text when present".into()),
            None => Some(match object
                .get("properties")
                .and_then(|properties| properties.get("Name"))
            {
                Some(Value::String(name)) => name.clone(),
                Some(Value::Object(value))
                    if value.len() == 1 && value.contains_key("$bytes_hex") =>
                {
                    let hex = value["$bytes_hex"]
                        .as_str()
                        .ok_or("encoded Name bytes must be hexadecimal text")?;
                    decode_name_hex(hex)?
                }
                Some(_) => return Err("create node Name property must be text".into()),
                None => class_name.to_owned(),
            }),
        };
        let id_non_empty = !id.is_empty();
        if let Some(name) = name_to_insert {
            object.insert("name".into(), Value::String(name));
        }
        id_non_empty
    };

    let unwrapped_parent = match object.get("parent") {
        None | Some(Value::Null | Value::String(_)) => None,
        Some(Value::Object(reference))
            if reference.len() == 1 && reference.get("$ref").and_then(Value::as_str).is_some() =>
        {
            Some(reference["$ref"].as_str().unwrap().to_owned())
        }
        Some(_) => return Err("create node parent must be null or an instance reference".into()),
    };
    if let Some(parent) = unwrapped_parent {
        object.insert("parent".into(), Value::String(parent));
    }

    let prop_len = object
        .get("properties")
        .and_then(Value::as_object)
        .ok_or("create node properties must be an object")?
        .len();
    if prop_len == 0 {
        // Avoid removing/rebuilding empty `origins` and `property_revisions` maps
        // when `properties` is empty.
        match object.get("origins") {
            None => {
                object.insert("origins".into(), Value::Object(Map::new()));
            }
            Some(Value::Object(_)) => {}
            Some(_) => return Err("create node origins must be an object".into()),
        }
        match object.get_mut("property_revisions") {
            None => {
                let mut revisions = Map::new();
                revisions.insert("Parent".into(), Value::from(sequence));
                object.insert("property_revisions".into(), Value::Object(revisions));
            }
            Some(Value::Object(revisions)) => {
                if !revisions.contains_key("Parent") {
                    revisions.insert("Parent".into(), Value::from(sequence));
                }
            }
            Some(_) => return Err("create node property_revisions must be an object".into()),
        }
        return if id_non_empty {
            Ok(())
        } else {
            Err("create node id must be non-empty".into())
        };
    }

    // Reuse existing `String` keys via `remove_entry` instead of dropping and
    // reallocating `"origins"` / `"property_revisions"` on every instance create.
    let (origins_key, mut origins) = match object.remove_entry("origins") {
        None => ("origins".to_owned(), Map::new()),
        Some((key, Value::Object(values))) => (key, values),
        Some(_) => return Err("create node origins must be an object".into()),
    };
    let (revisions_key, mut revisions) = match object.remove_entry("property_revisions") {
        None => ("property_revisions".to_owned(), Map::new()),
        Some((key, Value::Object(values))) => (key, values),
        Some(_) => return Err("create node property_revisions must be an object".into()),
    };
    let properties = object
        .get("properties")
        .and_then(Value::as_object)
        .unwrap();
    for key in properties.keys() {
        if !origins.contains_key(key.as_str()) {
            origins.insert(key.clone(), Value::String("received".into()));
        }
        if !revisions.contains_key(key.as_str()) {
            revisions.insert(key.clone(), Value::from(sequence));
        }
    }
    if !revisions.contains_key("Parent") {
        revisions.insert("Parent".into(), Value::from(sequence));
    }
    object.insert(origins_key, Value::Object(origins));
    object.insert(revisions_key, Value::Object(revisions));
    normalize_node_values_with_flags(node, types, class_flags)?;
    // `Name` can be encoded in the received property set. The normalized
    // engine record needs both the instance name and its received property.
    if id_non_empty {
        Ok(())
    } else {
        Err("create node id must be non-empty".into())
    }
}

#[cfg(test)]
fn normalize_set_fields(
    action: &mut Value,
    types: Option<&HashMap<String, u8>>,
) -> Result<(), String> {
    let flags = types.map_or(0, class_transform_flags_for_map);
    normalize_set_fields_with_flags(action, types, flags)
}

fn normalize_set_fields_with_flags(
    action: &mut Value,
    types: Option<&HashMap<String, u8>>,
    class_flags: u8,
) -> Result<(), String> {
    // Rebuild provenance from the received schema; never trust a source mask.
    if let Some(object) = action.as_object_mut() {
        object.remove("_physics_fields");
    }
    let fields = action
        .get_mut("fields")
        .and_then(Value::as_object_mut)
        .ok_or("set action fields must be an object")?;
    if fields.is_empty() {
        return Ok(());
    }

    let check_cframe = types.is_some() && (class_flags & CLASS_HAS_CFRAME != 0);
    let mut has_pv_key = false;
    let mut has_cframe_key = false;
    let mut has_size_lower = false;
    let mut has_size_upper = false;
    for (name, value) in fields.iter_mut() {
        validate_tagged_property_value(name, value)?;
        match name.as_str() {
            "ReplicationPV" => has_pv_key = true,
            "CFrame" => has_cframe_key = true,
            "size" => has_size_lower = true,
            "Size" => has_size_upper = true,
            _ => {}
        }
        if check_cframe && may_need_cframe_wrap(value) {
            if let Some(type_id @ (27 | 51 | 57)) = types.and_then(|t| t.get(name)).copied() {
                normalize_cframe_in_place(value, type_id);
            }
        }
    }

    if class_flags == 0 {
        return Ok(());
    }

    let mut physics_fields: Vec<Value> = Vec::new();
    if has_pv_key && (class_flags & CLASS_HAS_PV != 0) {
        if let Some(pv) = fields.get("ReplicationPV") {
            let derived_cframe = (!has_cframe_key).then(|| pv.clone());
            let mut velocities: [Option<(&'static str, Value)>; 4] = [None, None, None, None];
            for (slot, key) in velocities.iter_mut().zip([
                "AssemblyLinearVelocity",
                "Velocity",
                "AssemblyAngularVelocity",
                "RotVelocity",
            ]) {
                if let Some(value) = received_velocity(pv, key)? {
                    if !fields.contains_key(key) {
                        *slot = Some((key, value));
                    }
                }
            }
            // Preserve physics provenance for notification planning. These
            // values still replace local overrides and update Actor reads.
            physics_fields.reserve(6);
            physics_fields.push(Value::String("ReplicationPV".into()));
            if let Some(cframe) = derived_cframe {
                fields.insert("CFrame".into(), cframe);
                physics_fields.push(Value::String("CFrame".into()));
            }
            for (key, value) in velocities.into_iter().flatten() {
                fields.insert(key.into(), value);
                physics_fields.push(Value::String(key.into()));
            }
        }
    }
    if has_size_lower && !has_size_upper && (class_flags & CLASS_HAS_LOWER_SIZE != 0) {
        if let Some(size) = fields.get("size").cloned() {
            fields.insert("Size".into(), size);
        }
    }
    if !physics_fields.is_empty() {
        action["_physics_fields"] = Value::Array(physics_fields);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runtime_snapshot::normalize_cframe;
    use crate::schema::{ClassDesc, EventArgument, EventDesc, PropertyDesc};
    use crate::world::WorldStore;
    use serde_json::json;

    fn schema() -> Schema {
        Schema {
            version: 3,
            flags: 0,
            enums: vec![],
            classes: vec![ClassDesc {
                id: 0,
                name: "Part".into(),
                properties: vec![0, 1],
                events: vec![0],
                isr_properties: vec![],
                unknown_u16: 0,
            }],
            properties: vec![
                PropertyDesc {
                    id: 0,
                    class: 0,
                    name: "CFrame".into(),
                    type_id: 27,
                    enum_id: None,
                    lr_type: None,
                },
                PropertyDesc {
                    id: 1,
                    class: 0,
                    name: "size".into(),
                    type_id: 22,
                    enum_id: None,
                    lr_type: None,
                },
            ],
            events: vec![EventDesc {
                id: 0,
                class: 0,
                name: "Changed".into(),
                arguments: vec![EventArgument {
                    type_id: 10,
                    enum_id: u16::MAX,
                }],
            }],
            strings: vec![],
            names: vec![],
            lr_types: vec![],
            parent_property_id: 2,
            decoded_bytes: 0,
        }
    }

    fn record(world_delta: Value, world_sequence: u64) -> SessionRecord {
        SessionRecord {
            packet_kind: 131,
            world_sequence,
            world_delta: world_delta.into(),
            events: vec![],
            pings: vec![],
            tags: vec![],
            regions: vec![],
            metadata: vec![],
            property_changes: vec![],
        }
    }

    #[test]
    fn received_attributes_match_in_eager_and_shared_creation_and_updates() {
        let schema = schema();
        let mut normalizer = RuntimeDeltaNormalizer::new(&schema).unwrap();
        let mut store = WorldStore::from_snapshot(&json!({"version":1,"sequence":0,"nodes":[]})).unwrap();
        let before = store.view();
        let receipt = record(json!({"version":1,"delta":true,"sequence":1,"actions":[
            {"sequence":1,"kind":"create","id":"p","node":{"id":"p","class_name":"Part",
             "received_creation_complete":true,"properties":{}}}]}),1);
        store.apply_delta(&receipt.world_delta).unwrap();
        let full = normalizer.normalize(&before,&receipt,false).unwrap();
        let compact = normalizer.normalize_for_shared_view(&before,&store.view(),&receipt,false).unwrap();
        for result in [full,compact] {
            let node = &result.worker_delta["actions"][0]["node"];
            assert_eq!(node["attributes_known"],true);
            assert_eq!(node["attributes"],json!({}));
        }
        let before = store.view();
        let receipt = record(json!({"version":1,"delta":true,"sequence":2,"actions":[
            {"sequence":2,"kind":"set","id":"p","fields":{"AttributesReplicate":{"$bytes_hex":"010000000100000078042a000000"}}}]}),2);
        store.apply_delta(&receipt.world_delta).unwrap();
        let result = normalizer.normalize(&before,&receipt,false).unwrap();
        assert_eq!(result.worker_delta["actions"][0]["attribute_snapshot"], json!({"attributes":{"x":42},"attributes_known":true}));
        assert_eq!(store.view().read_only_node("p").unwrap().metadata_field("attributes","x"),Some(json!(42)));
    }

    #[test]
    fn physics_projection_marks_only_fields_derived_from_typed_pv() {
        let types = HashMap::from([("ReplicationPV".into(), 57)]);
        let pv = json!({"position":[10,0,0],"rotation":1,"decoded_velocities":[[3,0,0],[0,4,0]]});
        let mut action = json!({"kind":"set","fields":{"ReplicationPV":pv,"Transparency":0.5}});
        normalize_set_fields(&mut action, Some(&types)).unwrap();
        assert_eq!(action["_physics_fields"], json!(["ReplicationPV","CFrame","AssemblyLinearVelocity","Velocity","AssemblyAngularVelocity","RotVelocity"]));
        assert_eq!(action["fields"]["AssemblyLinearVelocity"], json!({"$vector3":[3,0,0]}));
        assert!(action["fields"]["CFrame"].get("$cframe").is_some());
        assert!(action["fields"].get("_physics_fields").is_none());
    }

    #[test]
    fn received_tags_match_in_eager_and_shared_creation_and_updates() {
        let schema=schema();
        let mut normalizer=RuntimeDeltaNormalizer::new(&schema).unwrap();
        let mut store=WorldStore::from_snapshot(&json!({"version":1,"sequence":0,"nodes":[]})).unwrap();
        let before=store.view();
        let receipt=record(json!({"version":1,"delta":true,"sequence":1,"actions":[
            {"sequence":1,"kind":"create","id":"p","node":{"id":"p","class_name":"Part",
             "received_creation_complete":true,"properties":{}}}]}),1);
        store.apply_delta(&receipt.world_delta).unwrap();
        for result in [normalizer.normalize(&before,&receipt,false).unwrap(),
            normalizer.normalize_for_shared_view(&before,&store.view(),&receipt,false).unwrap()] {
            let node=&result.worker_delta["actions"][0]["node"];
            assert_eq!(node["collection_tags_known"],true);
            assert_eq!(node["collection_tags"],json!([]));
        }
        for (sequence,blob,known,tags) in [(2,json!({"$bytes_hex":"620061"}),true,json!(["a","b"])),
            (3,json!({"$bytes_hex":"ff"}),false,json!([])),(4,json!(""),true,json!([]))] {
            let before=store.view();
            let receipt=record(json!({"version":1,"delta":true,"sequence":sequence,"actions":[
                {"sequence":sequence,"kind":"set","id":"p","fields":{"Tags":blob}}]}),sequence);
            store.apply_delta(&receipt.world_delta).unwrap();
            for result in [normalizer.normalize(&before,&receipt,false).unwrap(),
                normalizer.normalize_for_shared_view(&before,&store.view(),&receipt,false).unwrap()] {
                assert_eq!(result.worker_delta["actions"][0]["tag_snapshot"],
                    json!({"collection_tags":tags,"collection_tags_known":known}));
            }
        }
    }

    #[test]
    fn explicit_motion_properties_keep_their_own_notification_origin() {
        let types = HashMap::from([("ReplicationPV".into(), 57)]);
        let mut action = json!({"kind":"set","fields":{
            "ReplicationPV":{"position":[10,0,0],"rotation":1,"decoded_velocities":[[3,0,0],[0,4,0]]},
            "CFrame":{"$cframe":{"position":[20,0,0],"rotation":[1,0,0,0,1,0,0,0,1]}},
            "AssemblyLinearVelocity":{"$vector3":[7,0,0]}
        }});
        normalize_set_fields(&mut action, Some(&types)).unwrap();
        assert_eq!(action["_physics_fields"],json!(["ReplicationPV","Velocity","AssemblyAngularVelocity","RotVelocity"]));
        assert_eq!(action["fields"]["CFrame"]["$cframe"]["position"],json!([20,0,0]));
        assert_eq!(action["fields"]["AssemblyLinearVelocity"],json!({"$vector3":[7,0,0]}));
    }

    #[test]
    fn physics_provenance_requires_the_received_pv_type_and_does_not_guess_velocity() {
        let pv = json!({"position":[10,0,0],"rotation":1});
        let mut action = json!({"kind":"set","_physics_fields":["Color"],"fields":{"ReplicationPV":pv}});
        normalize_set_fields(&mut action, None).unwrap();
        assert!(action.get("_physics_fields").is_none());
        assert!(action["fields"].get("CFrame").is_none());
        normalize_set_fields(&mut action, Some(&HashMap::from([("ReplicationPV".into(),57)]))).unwrap();
        assert_eq!(action["_physics_fields"],json!(["ReplicationPV","CFrame"]));
        assert!(action["fields"].get("AssemblyLinearVelocity").is_none());
    }

    #[test]
    fn top_container_projection_is_stable_and_does_not_parent_ordinary_nodes() {
        let snapshot = json!({"version":1,"sequence":0,"services":{"Workspace":"ws"},"nodes":[
            {"id":"game","class_name":"DataModel","parent":null,"properties":{}},
            {"id":"ws","class_name":"Workspace","parent":null,"properties":{}}]});
        let world = WorldStore::from_snapshot(&snapshot).unwrap();
        let mut normalizer = RuntimeDeltaNormalizer::new(&schema()).unwrap();
        normalizer.bind_snapshot_services(&snapshot).unwrap();
        let input = json!({"version":1,"delta":true,"sequence":5,"actions":[
            {"sequence":1,"kind":"create","id":"ws","node":{"id":"ws","class_name":"Workspace","parent":null,"properties":{}}},
            {"sequence":2,"kind":"create","id":"ordinary","node":{"id":"ordinary","class_name":"Workspace","parent":null,"properties":{}}},
            {"sequence":3,"kind":"set","id":"ws","fields":{"Parent":null}},
            {"sequence":4,"kind":"create","id":"ws","node":{"id":"ws","class_name":"Workspace","parent":{"$ref":"server-datamodel"},"properties":{}}},
            {"sequence":5,"kind":"set","id":"ws","fields":{"Parent":{"$ref":"server-datamodel"}}}]});
        let receipt = record(input, 5);
        let output = normalizer
            .normalize(&world.view(), &receipt, false)
            .unwrap();
        assert_eq!(output.worker_delta["actions"][0]["node"]["parent"], "game");
        assert_eq!(
            output.worker_delta["actions"][1]["node"]["parent"],
            Value::Null
        );
        assert_eq!(
            output.worker_delta["actions"][2]["fields"]["Parent"],
            json!({"$ref":"game"})
        );
        assert_eq!(output.worker_delta["actions"][3]["node"]["parent"], "game");
        assert_eq!(
            output.worker_delta["actions"][4]["fields"]["Parent"],
            json!({"$ref":"game"})
        );
        assert_eq!(
            receipt.world_delta["actions"][0]["node"]["parent"],
            Value::Null
        );
        assert_eq!(world.view().parent("ws"), None);
        let mut bad = snapshot.clone();
        bad["services"]["Workspace"] = json!("unknown");
        assert!(normalizer.bind_snapshot_services(&bad).is_err());
        assert_eq!(
            normalizer
                .normalize(&world.view(), &receipt, false)
                .unwrap(),
            output
        );
    }

    #[test]
    fn later_globals_update_services_and_preserve_their_projection() {
        let snapshot = json!({"version":1,"sequence":0,"services":{"Workspace":"ws"},"nodes":[
            {"id":"game","class_name":"DataModel","parent":null,"properties":{}},
            {"id":"ws","class_name":"Workspace","parent":null,"properties":{}}]});
        let world = WorldStore::from_snapshot(&snapshot).unwrap();
        let mut normalizer = RuntimeDeltaNormalizer::new(&schema()).unwrap();
        normalizer.bind_snapshot_services(&snapshot).unwrap();
        let mut receipt = record(
            json!({"version":1,"delta":true,"sequence":2,"actions":[
                {"sequence":1,"kind":"create","id":"rs","node":{"id":"rs","class_name":"RunService","parent":null,"top_container_flags":[true,true],"properties":{}}},
                {"sequence":2,"kind":"set","id":"rs","fields":{"Parent":null}}
            ]}),
            2,
        );
        receipt.packet_kind = 129;
        let output = normalizer
            .normalize(&world.view(), &receipt, false)
            .unwrap();
        assert_eq!(output.worker_delta["services"]["RunService"], "rs");
        assert_eq!(output.worker_delta["actions"][0]["node"]["parent"], "game");
        assert!(output.worker_delta["actions"][0]["node"]
            .get("top_container_flags")
            .is_none());
        assert_eq!(
            output.worker_delta["actions"][1]["fields"]["Parent"],
            json!({"$ref":"game"})
        );

        let refresh = record(
            json!({"version":1,"delta":true,"sequence":3,"actions":[
                {"sequence":3,"kind":"create","id":"rs","node":{"id":"rs","class_name":"RunService","parent":null,"properties":{}}}
            ]}),
            3,
        );
        let output = normalizer
            .normalize(&world.view(), &refresh, false)
            .unwrap();
        assert_eq!(output.worker_delta["actions"][0]["node"]["parent"], "game");

        let mut duplicate = receipt.clone();
        duplicate.world_delta["actions"][0]["node"]["id"] = json!("other");
        duplicate.world_delta["actions"][0]["id"] = json!("other");
        duplicate.world_delta["actions"]
            .as_array_mut()
            .unwrap()
            .remove(1);
        assert!(normalizer
            .normalize(&world.view(), &duplicate, false)
            .is_err());

        let removed = record(
            json!({"version":1,"delta":true,"sequence":4,"actions":[
                {"sequence":4,"kind":"remove","id":"rs"}
            ]}),
            4,
        );
        let output = normalizer
            .normalize(&world.view(), &removed, false)
            .unwrap();
        assert_eq!(output.worker_delta["services"]["RunService"], Value::Null);
    }

    #[test]
    fn compact_service_create_matches_full_flag_removal_and_service_parenting() {
        let schema = schema();
        let pre_store =
            WorldStore::from_snapshot(&json!({"version":1,"sequence":0,"nodes":[]})).unwrap();
        let pre = pre_store.view();
        let receipt = record(
            json!({"version":1,"delta":true,"sequence":1,"actions":[{
                "sequence":1,"kind":"create","id":"rs","node":{
                    "id":"rs","class_name":"RunService","parent":null,
                    "top_container_flags":[true,true],"properties":{}
                }
            }]}),
            1,
        );
        let mut post_store = pre_store;
        post_store.apply_delta(&receipt.world_delta).unwrap();
        let post = post_store.view();

        let mut full_normalizer = RuntimeDeltaNormalizer::new(&schema).unwrap();
        let full = full_normalizer.normalize(&pre, &receipt, false).unwrap();
        let mut compact_normalizer = RuntimeDeltaNormalizer::new(&schema).unwrap();
        let compact = compact_normalizer
            .normalize_for_shared_view(&pre, &post, &receipt, false)
            .unwrap();

        assert_eq!(compact.compact_create_ids, ["rs"]);
        assert_eq!(compact.worker_delta["services"]["RunService"], "rs");
        assert_eq!(
            compact.worker_delta["actions"][0]["node"]["parent"],
            full.worker_delta["actions"][0]["node"]["parent"]
        );
        assert_eq!(compact.worker_delta["services"], full.worker_delta["services"]);
        assert!(full.worker_delta["actions"][0]["node"]
            .get("top_container_flags")
            .is_none());
        assert!(compact.worker_delta["actions"][0]["node"]
            .get("top_container_flags")
            .is_none());
    }

    #[test]
    fn create_projects_name_cframe_position_size_and_provenance() {
        let world =
            WorldStore::from_snapshot(&json!({"version":1,"sequence":0,"nodes":[]})).unwrap();
        let view = world.view();
        let input = json!({"version":1,"delta":true,"sequence":1,"actions":[{
            "sequence":1,"kind":"create","id":"1:7","node":{"id":"1:7","class_name":"Part","parent":{"$ref":"1:1"},
                "properties":{"CFrame":{"position":[1,2,3],"rotation_id":2},"size":{"$vector3":[4,5,6]}}}
        }]});
        let output = normalize_session_record(&schema(), &view, &record(input, 1), false).unwrap();
        let node = &output.worker_delta["actions"][0]["node"];
        assert_eq!(node["name"], "Part");
        assert_eq!(node["parent"], "1:1");
        assert_eq!(
            node["properties"]["CFrame"]["$cframe"]["rotation_mapping"],
            "native_745_identity"
        );
        assert_eq!(node["properties"]["Position"]["$vector3"], json!([1, 2, 3]));
        assert_eq!(node["properties"]["Size"], json!({"$vector3":[4,5,6]}));
        assert_eq!(node["origins"]["Position"], "derived_received");
        assert_eq!(node["property_revisions"]["CFrame"], 1);
    }

    #[test]
    fn shared_view_create_emits_header_and_preserves_projected_values_and_side_channels() {
        let schema = schema();
        let pre_store =
            WorldStore::from_snapshot(&json!({"version":1,"sequence":0,"nodes":[]})).unwrap();
        let pre = pre_store.view();
        let create = json!({"sequence":1,"kind":"create","id":"1:7","node":{
            "id":"1:7","class_name":"Part","parent":{"$ref":"1:1"},
            "properties":{"CFrame":{"position":[1,2,3],"rotation_id":2},"size":{"$vector3":[4,5,6]}}
        }});
        let event =
            json!({"sequence":2,"kind":"event","id":"1:7","name":"Changed","arguments":[1]});
        let receipt = SessionRecord {
            packet_kind: 131,
            world_sequence: 2,
            world_delta: json!({"version":1,"delta":true,"sequence":2,"actions":[create,event]}).into(),
            events: vec![json!({"key":"1:7","name":"Changed","arguments":[1]})],
            pings: vec![],
            tags: vec![],
            regions: vec![],
            metadata: vec![],
            property_changes: vec![json!({"id":"1:7","property_index":0,"reset_version":false})],
        };
        let mut post_store = pre_store.clone();
        post_store.apply_delta(&receipt.world_delta).unwrap();
        let post = post_store.view();
        let mut normalizer = RuntimeDeltaNormalizer::new(&schema).unwrap();
        let full = normalizer.normalize(&pre, &receipt, false).unwrap();
        let compact = normalizer
            .normalize_for_shared_view(&pre, &post, &receipt, false)
            .unwrap();
        assert_eq!(compact.compact_create_ids, ["1:7"]);
        assert_eq!(
            compact.worker_delta["actions"][0]["node"]["name"],
            full.worker_delta["actions"][0]["node"]["name"]
        );
        assert_eq!(
            compact.worker_delta["actions"][0]["node"]["parent"],
            full.worker_delta["actions"][0]["node"]["parent"]
        );
        assert!(compact.worker_delta["actions"][0]["node"]
            .get("properties")
            .is_none());
        assert!(compact.worker_delta["actions"][0]["node"]
            .get("origins")
            .is_none());
        assert!(compact.worker_delta["actions"][0]["node"]
            .get("property_revisions")
            .is_none());
        assert_eq!(
            compact.worker_delta["actions"][1],
            full.worker_delta["actions"][1]
        );
        assert_eq!(
            compact.worker_delta["actions"][1]["arguments"],
            receipt.events[0]["arguments"]
        );
        assert_eq!(compact.property_changes, receipt.property_changes);
        let handle = post.read_only_node("1:7").unwrap();
        let types = normalizer.class_property_types.get("Part");
        for key in ["CFrame", "size", "Size", "Position"] {
            assert_eq!(
                crate::runtime_snapshot::project_node_property(&handle, types, key).unwrap(),
                full.worker_delta["actions"][0]["node"]["properties"]
                    .get(key)
                    .cloned()
            );
            assert_eq!(
                crate::runtime_snapshot::project_node_origin(&handle, types, key).unwrap(),
                full.worker_delta["actions"][0]["node"]["origins"]
                    .get(key)
                    .cloned()
            );
            assert_eq!(
                crate::runtime_snapshot::project_node_revision(&handle, types, key).unwrap(),
                full.worker_delta["actions"][0]["node"]["property_revisions"]
                    .get(key)
                    .cloned()
            );
        }
    }

    #[test]
    fn shared_view_create_falls_back_for_create_set_and_create_remove() {
        let schema = schema();
        let mut normalizer = RuntimeDeltaNormalizer::new(&schema).unwrap();
        for second_action in [
            json!({"sequence":2,"kind":"set","id":"p","fields":{"size":{"$vector3":[2,2,2]}}}),
            json!({"sequence":2,"kind":"remove","id":"p"}),
        ] {
            let create = json!({"sequence":1,"kind":"create","id":"p","node":{"id":"p","class_name":"Part","properties":{"size":{"$vector3":[1,1,1]}}}});
            let delta =
                json!({"version":1,"delta":true,"sequence":2,"actions":[create,second_action]});
            let receipt = record(delta, 2);
            let pre_store =
                WorldStore::from_snapshot(&json!({"version":1,"sequence":0,"nodes":[]})).unwrap();
            let pre = pre_store.view();
            let mut post_store = pre_store;
            post_store.apply_delta(&receipt.world_delta).unwrap();
            let compact = normalizer
                .normalize_for_shared_view(&pre, &post_store.view(), &receipt, false)
                .unwrap();
            assert!(compact.compact_create_ids.is_empty());
            assert!(compact.worker_delta["actions"][0]["node"]
                .get("properties")
                .is_some());
            let worker = normalizer
                .normalize_for_shared_view_worker(&pre, &post_store.view(), &receipt, false)
                .unwrap();
            assert!(worker.compact_create_ids.is_empty());
            assert_eq!(worker.worker_delta, compact.worker_delta);
        }
    }

    #[test]
    fn vm_only_normalization_matches_worker_output_without_losing_full_sidechannels() {
        let schema = schema();
        let pre_store =
            WorldStore::from_snapshot(&json!({"version":1,"sequence":0,"nodes":[]})).unwrap();
        let pre = pre_store.view();
        let mut receipt = record(
            json!({"version":1,"delta":true,"sequence":1,"actions":[{
                "sequence":1,"kind":"create","id":"p","node":{
                    "id":"p","class_name":"Part","name":"Part",
                    "properties":{"size":{"$vector3":[1,2,3]}}
                }
            }]}),
            1,
        );
        receipt.tags = vec![13, 21];
        receipt.property_changes = vec![json!({"id":"p","property_index":2})];
        receipt.pings = vec![json!({"kind":1,"flags":2})];
        receipt.regions = vec![json!({"coordinate":[1,2,3],"radius":4})];
        receipt.metadata = vec![json!({"kind":"example","nested":[1,2]})];

        let mut post_store = pre_store;
        post_store.apply_delta(&receipt.world_delta).unwrap();
        let post = post_store.view();

        let mut full_normalizer = RuntimeDeltaNormalizer::new(&schema).unwrap();
        let full = full_normalizer
            .normalize_for_shared_view(&pre, &post, &receipt, false)
            .unwrap();
        assert_eq!(full.property_changes, receipt.property_changes);
        assert_eq!(full.pings, receipt.pings);
        assert_eq!(full.tags, receipt.tags);
        assert_eq!(full.regions, receipt.regions);
        assert_eq!(full.metadata, receipt.metadata);

        let mut worker_normalizer = RuntimeDeltaNormalizer::new(&schema).unwrap();
        let worker = worker_normalizer
            .normalize_for_shared_view_worker(&pre, &post, &receipt, false)
            .unwrap();
        assert_eq!(worker.worker_delta, full.worker_delta);
        assert_eq!(worker.compact_create_ids, full.compact_create_ids);
        assert_eq!(worker.compact_create_ids, ["p"]);
        assert_eq!(worker.worker_delta["initial_replication_complete"], true);
    }

    #[test]
    fn shared_view_create_runs_frame_validation_and_rejects_wrong_view() {
        let schema = schema();
        let mut normalizer = RuntimeDeltaNormalizer::new(&schema).unwrap();
        let pre_store =
            WorldStore::from_snapshot(&json!({"version":1,"sequence":0,"nodes":[]})).unwrap();
        let pre = pre_store.view();
        let receipt = record(
            json!({"version":1,"delta":true,"sequence":1,"actions":[{
                "sequence":1,"kind":"create","id":"p","node":{"id":"p","class_name":"Part","properties":{"CFrame":{"position":[1,2],"rotation_id":2}}}
            }]}),
            1,
        );
        let mut post_store = pre_store.clone();
        post_store.apply_delta(&receipt.world_delta).unwrap();
        assert!(normalizer.normalize(&pre, &receipt, false).is_err());
        assert!(normalizer
            .normalize_for_shared_view(&pre, &post_store.view(), &receipt, false)
            .is_err());
        assert!(normalizer
            .normalize_for_shared_view_worker(&pre, &post_store.view(), &receipt, false)
            .is_err());
        assert!(normalizer
            .normalize_for_shared_view(&pre, &pre, &receipt, false)
            .is_err());
    }

    #[test]
    fn shared_create_validates_winning_revision_even_without_position() {
        let schema = schema();
        let mut normalizer = RuntimeDeltaNormalizer::new(&schema).unwrap();
        let pre_store =
            WorldStore::from_snapshot(&json!({"version":1,"sequence":0,"nodes":[]})).unwrap();
        let pre = pre_store.view();
        let receipt = record(
            json!({"version":1,"delta":true,"sequence":1,"actions":[{
                "sequence":1,"kind":"create","id":"p","node":{"id":"p","class_name":"Part",
                    "properties":{"CFrame":{"position":[1,2,3],"rotation_id":2}},
                    "property_revisions":{"CFrame":"invalid"}}
            }]}),
            1,
        );
        let mut post_store = pre_store;
        post_store.apply_delta(&receipt.world_delta).unwrap();
        let post = post_store.view();
        assert!(normalizer.normalize(&pre, &receipt, false).is_err());
        assert!(normalizer
            .normalize_for_shared_view(&pre, &post, &receipt, false)
            .is_err());
    }

    #[test]
    fn ordered_actions_keep_event_and_set_receipt_order() {
        let world = WorldStore::from_snapshot(&json!({"version":1,"sequence":5,"nodes":[{
            "id":"1:7","class_name":"Part","name":"Part","parent":null,"properties":{}
        }]}))
        .unwrap();
        let input = json!({"version":1,"delta":true,"sequence":9,"actions":[
            {"sequence":6,"kind":"event","id":"1:7","name":"Changed","arguments":[1]},
            {"sequence":7,"kind":"set","id":"1:7","fields":{"CFrame":{"position":[4,5,6],"rotation_id":0},"size":{"$vector3":[1,2,3]}}},
            {"sequence":8,"kind":"event","id":"1:7","name":"Changed","arguments":[2]},
            {"sequence":9,"kind":"remove","id":"1:7"}
        ]});
        let mut receipt = record(input, 9);
        receipt.events = vec![
            json!({"key":"1:7","name":"Changed","arguments":[1]}),
            json!({"key":"1:7","name":"Changed","arguments":[2]}),
        ];
        receipt.property_changes =
            vec![json!({"id":"1:7","property_index":0,"reset_version":false})];
        let output = normalize_session_record(&schema(), &world.view(), &receipt, true).unwrap();
        let actions = output.worker_delta["actions"].as_array().unwrap();
        assert_eq!(
            actions
                .iter()
                .map(|a| a["kind"].as_str().unwrap())
                .collect::<Vec<_>>(),
            ["event", "set", "event", "remove"]
        );
        assert!(actions[1]["fields"]["CFrame"].get("$cframe").is_some());
        assert_eq!(actions[1]["fields"]["Size"], json!({"$vector3":[1,2,3]}));
        assert_eq!(output.worker_delta["initial_replication_complete"], true);
        assert_eq!(output.property_changes, receipt.property_changes);
    }

    #[test]
    fn pre_receipt_view_resolves_set_before_remove() {
        let schema = schema();
        let mut normalizer = RuntimeDeltaNormalizer::new(&schema).unwrap();
        let mut world = WorldStore::from_snapshot(&json!({"version":1,"sequence":5,"nodes":[{
            "id":"1:7","class_name":"Part","name":"Part","parent":null,"properties":{}
        }]}))
        .unwrap();
        let pre_receipt_view = world.view();
        let receipt = record(
            json!({"version":1,"delta":true,"sequence":7,"actions":[
                {"sequence":6,"kind":"set","id":"1:7","fields":{"CFrame":{"position":[1,2,3],"rotation_id":2}}},
                {"sequence":7,"kind":"remove","id":"1:7"}
            ]}),
            7,
        );
        world.apply_delta(&receipt.world_delta).unwrap();
        let post_receipt_view = world.view();
        assert_eq!(post_receipt_view.class_name("1:7"), None);

        let normalized = normalizer
            .normalize(&pre_receipt_view, &receipt, false)
            .unwrap();
        assert!(normalized.worker_delta["actions"][0]["fields"]["CFrame"]
            .get("$cframe")
            .is_some());
        assert!(normalizer
            .normalize(&post_receipt_view, &receipt, false)
            .unwrap_err()
            .contains("view captured before"));
    }

    #[test]
    fn reusable_normalizer_keeps_schema_types_across_packets() {
        let schema = schema();
        let mut normalizer = RuntimeDeltaNormalizer::new(&schema).unwrap();
        let world = WorldStore::from_snapshot(&json!({"version":1,"sequence":5,"nodes":[{
            "id":"1:7","class_name":"Part","name":"Part","parent":null,"properties":{}
        }]}))
        .unwrap();
        for (sequence, x) in [(6, 1), (7, 4)] {
            let receipt = record(
                json!({"version":1,"delta":true,"sequence":sequence,"actions":[
                    {"sequence":sequence,"kind":"set","id":"1:7","fields":{
                        "CFrame":{"position":[x,2,3],"rotation_id":2},"size":{"$vector3":[1,2,3]}
                    }}
                ]}),
                sequence,
            );
            let normalized = normalizer
                .normalize(&world.view(), &receipt, false)
                .unwrap();
            let fields = &normalized.worker_delta["actions"][0]["fields"];
            assert_eq!(
                fields["CFrame"]["$cframe"]["rotation_mapping"],
                "native_745_identity"
            );
            assert_eq!(fields["Size"], json!({"$vector3":[1,2,3]}));
        }
    }

    #[test]
    fn normalizer_rejects_invalid_schema_once_at_construction() {
        let mut bad_schema = schema();
        bad_schema.classes[0].id = 1;
        assert!(RuntimeDeltaNormalizer::new(&bad_schema)
            .unwrap_err()
            .contains("class identifiers"));
    }

    #[test]
    fn cframe_encodings_match_python_reference_vectors() {
        let vectors: Value = serde_json::from_str(include_str!(
            "../../tests/fixtures/runtime_snapshot_cframe_python_vectors.json"
        ))
        .unwrap();
        for vector in vectors.as_object().unwrap().values() {
            assert_eq!(
                normalize_cframe(&vector["input"], vector["type"].as_u64().unwrap() as u8),
                vector["expected"]
            );
        }
    }

    #[test]
    fn rejects_wrong_world_sequence_and_bad_order() {
        let world = WorldStore::from_snapshot(&json!({"version":1,"nodes":[]})).unwrap();
        let mismatch = record(
            json!({"version":1,"delta":true,"sequence":1,"actions":[]}),
            2,
        );
        assert!(normalize_session_record(&schema(), &world.view(), &mismatch, false).is_err());
        let unordered = record(
            json!({"version":1,"delta":true,"sequence":2,"actions":[
                {"sequence":2,"kind":"remove","id":"a"},{"sequence":1,"kind":"remove","id":"b"}
            ]}),
            2,
        );
        assert!(normalize_session_record(&schema(), &world.view(), &unordered, false).is_err());
    }

    #[test]
    fn remote_variants_preserve_nested_values_and_explicit_unsupported_types() {
        fn typed(kind: u8, value: impl Into<Value>) -> Value {
            json!({"$remote_variant":{"type":kind,"value":value.into()}})
        }
        assert_eq!(
            normalize_remote_variant(
                &typed(
                    30,
                    vec![
                        typed(12, json!(2.5)),
                        typed(30, vec![typed(2, json!("text"))]),
                        typed(31, vec![json!(["key", typed(9, json!(true))])]),
                    ],
                ),
                0,
            )
            .unwrap(),
            json!({"$remote_array":[2.5,{"$remote_array":["text"]},
                {"$remote_map":[["key",true]]}]})
        );
        assert_eq!(
            normalize_remote_variant(&typed(22, json!({"$vector3":[1,2,3]})), 0).unwrap(),
            json!({"$vector3":[1,2,3]})
        );
        assert_eq!(
            normalize_remote_variant(&typed(40, json!([[1, 2], [3, 4]])), 0).unwrap(),
            json!({"$rect":[{"$vector2":[1,2]},{"$vector2":[3,4]}]})
        );
        assert_eq!(
            normalize_remote_variant(&typed(7, json!(2)), 0).unwrap(),
            json!({"$unsupported_remote_type":7})
        );
        assert!(normalize_remote_variant(&typed(30, json!({})), 0).is_err());

        let world = WorldStore::from_snapshot(&json!({"version":1,"nodes":[]})).unwrap();
        let action = json!({"sequence":1,"kind":"event","id":"1:3",
            "name":"RemoteOnInvokeClient","arguments":[41,[typed(12,json!(2.0))]]});
        let mut receipt = record(
            json!({"version":1,"delta":true,"sequence":1,
            "actions":[action.clone()]}),
            1,
        );
        receipt.events = vec![json!({"key":"1:3","name":"RemoteOnInvokeClient",
            "arguments":action["arguments"].clone()})];
        let normalized =
            normalize_session_record(&schema(), &world.view(), &receipt, false).unwrap();
        assert_eq!(
            normalized.worker_delta["actions"][0]["arguments"],
            json!([41, [2.0]])
        );
    }

    #[test]
    fn shared_worker_normalizes_remote_event_variants_before_vm_submission() {
        let typed_array = json!({"$remote_variant":{"type":30,"value":[
            {"$remote_variant":{"type":12,"value":2.5}},
            {"$remote_variant":{"type":2,"value":"ok"}}
        ]}});
        let actions = json!([
            {"sequence":1,"kind":"create","id":"remote","node":{
                "id":"remote","class_name":"RemoteEvent","name":"Event","properties":{}}},
            {"sequence":2,"kind":"event","id":"remote","name":"OnClientEvent",
             "arguments":[typed_array]}
        ]);
        let receipt = SessionRecord {
            packet_kind: 131,
            world_sequence: 2,
            world_delta: json!({"version":1,"delta":true,"sequence":2,"actions":actions}).into(),
            events: vec![json!({"key":"remote","name":"OnClientEvent","arguments":[typed_array]})],
            pings: vec![],
            tags: vec![],
            regions: vec![],
            metadata: vec![],
            property_changes: vec![],
        };
        let pre_store = WorldStore::from_snapshot(&json!({"version":1,"sequence":0,"nodes":[]})).unwrap();
        let pre = pre_store.view();
        let mut post_store = pre_store;
        post_store.apply_delta(&receipt.world_delta).unwrap();
        let mut normalizer = RuntimeDeltaNormalizer::new(&schema()).unwrap();

        let output = normalizer
            .normalize_for_shared_view_worker(&pre, &post_store.view(), &receipt, false)
            .unwrap();

        assert_eq!(
            output.worker_delta["actions"][1]["arguments"],
            json!([{"$remote_array":[2.5,"ok"]}])
        );
        assert_ne!(
            output.worker_delta["actions"][1]["arguments"][0],
            typed_array,
            "the VM handoff must not retain replication's typed variant wrapper"
        );
    }

    #[test]
    fn lossless_delta_normalization_covers_string_blobs_and_in_place_remote_variants() {
        let schema = schema();
        let pre_store =
            WorldStore::from_snapshot(&json!({"version":1,"sequence":0,"nodes":[]})).unwrap();
        let pre = pre_store.view();

        let attr_bytes = [1u8, 0, 0, 0, 2, 0, 0, 0, b'k', b'1', 2, 2, 0, 0, 0, b'v', b'1'];
        let attr_str = std::str::from_utf8(&attr_bytes).unwrap();
        let receipt = record(
            json!({"version":1,"delta":true,"sequence":1,"actions":[{
                "sequence":1,"kind":"create","id":"p1","node":{
                    "id":"p1","class_name":"Part","received_creation_complete":true,
                    "properties":{
                        "Name":{"$bytes_hex":"426c6f636b"},
                        "AttributesReplicate":attr_str,
                        "Tags":"alpha\0beta\0alpha",
                        "CFrame":{"position":[1.5,-2.5,3.0],"rotation_id":2}
                    }
                }
            }]}),
            1,
        );
        let mut post_store = pre_store.clone();
        post_store.apply_delta(&receipt.world_delta).unwrap();
        let post = post_store.view();

        let mut eager_norm = RuntimeDeltaNormalizer::new(&schema).unwrap();
        let mut shared_norm = RuntimeDeltaNormalizer::new(&schema).unwrap();
        let eager = eager_norm.normalize(&pre, &receipt, false).unwrap();
        let shared = shared_norm
            .normalize_for_shared_view_worker(&pre, &post, &receipt, false)
            .unwrap();
        assert_eq!(shared.compact_create_ids, ["p1"]);
        let eager_node = &eager.worker_delta["actions"][0]["node"];
        let shared_node = &shared.worker_delta["actions"][0]["node"];
        assert_eq!(eager_node["name"], "Block");
        assert_eq!(shared_node["name"], "Block");
        assert_eq!(
            eager_node["attributes"],
            json!({"k1": "v1"})
        );
        assert_eq!(shared_node["attributes"], eager_node["attributes"]);
        assert_eq!(
            eager_node["collection_tags"],
            json!(["alpha", "beta"])
        );
        assert_eq!(shared_node["collection_tags"], eager_node["collection_tags"]);

        // Steady-state set + remote event batch with nested Rect, binary-key map, and plain values.
        let nested_variant = json!({"$remote_variant":{"type":31,"value":[
            [{"$bytes_hex":"ff00"},{"$remote_variant":{"type":40,"value":[[1.0,2.0],[3.0,4.0]]}}],
            ["plain",{"$remote_variant":{"type":30,"value":[
                {"$remote_variant":{"type":12,"value":-0.0}},
                {"$remote_variant":{"type":99,"value":"ignored"}}
            ]}}]
        ]}});
        let expected_variant = normalize_remote_variant(&nested_variant, 0).unwrap();
        let event_args = json!(["unwrapped", nested_variant]);
        let set_and_event = SessionRecord {
            packet_kind: 131,
            world_sequence: 3,
            world_delta: json!({"version":1,"delta":true,"sequence":3,"actions":[
                {"sequence":2,"kind":"set","id":"p1","fields":{
                    "AttributesReplicate":"",
                    "Tags":"gamma",
                    "size":{"$vector3":[4,5,6]}
                }},
                {"sequence":3,"kind":"event","id":"p1","name":"OnClientEvent","arguments":event_args}
            ]})
            .into(),
            events: vec![json!({"key":"p1","name":"OnClientEvent","arguments":event_args})],
            pings: vec![],
            tags: vec![],
            regions: vec![],
            metadata: vec![],
            property_changes: vec![],
        };
        let mut next_store = post_store.clone();
        next_store.apply_delta(&set_and_event.world_delta).unwrap();
        let out = shared_norm
            .normalize_for_shared_view_worker(&post, &next_store.view(), &set_and_event, false)
            .unwrap();
        assert!(out.compact_create_ids.is_empty());
        assert_eq!(
            out.worker_delta["actions"][0]["attribute_snapshot"],
            json!({"attributes":{},"attributes_known":true})
        );
        assert_eq!(
            out.worker_delta["actions"][0]["tag_snapshot"],
            json!({"collection_tags":["gamma"],"collection_tags_known":true})
        );
        assert_eq!(
            out.worker_delta["actions"][0]["fields"]["Size"],
            json!({"$vector3":[4,5,6]})
        );
        assert_eq!(
            out.worker_delta["actions"][1]["arguments"],
            json!(["unwrapped", expected_variant])
        );
    }

    #[test]
    fn wave6_wire_variants_and_delta_actions_validate_and_normalize_cleanly() {
        let schema = schema();
        let pre_store =
            WorldStore::from_snapshot(&json!({"version":1,"sequence":0,"nodes":[]})).unwrap();
        let pre = pre_store.view();

        let create_props = json!({
            "Faces": {"$faces": 63},
            "Axes": {"$axes": 5},
            "Rect": {"$rect": [[0.0, 0.0], [50.0, 25.0]]},
            "Ray": {"$ray": [{"$vector3": [0.0, 5.0, 0.0]}, {"$vector3": [0.0, -1.0, 0.0]}]},
            "Grid2": {"$vector2int16": [-12, 34]},
            "Grid3": {"$vector3int16": [1, -2, 3]},
            "Region": {"$region3": [{"$vector3": [-1.0, -1.0, -1.0]}, {"$vector3": [1.0, 1.0, 1.0]}]},
            "RegionI": {"$region3int16": [{"$vector3int16": [0, 0, 0]}, {"$vector3int16": [4, 4, 4]}]},
            "FontFace": {"$font": {"family": "rbxasset://fonts/families/Arimo.json", "weight": 400, "style": 0, "cached_face_id": ""}},
            "UniqueId": {"$unique_id": {"index": 1, "time": 2, "random": 3}}
        });
        let event_args = json!([
            {"$remote_variant": {"type": 15, "value": {"$ray": [{"$vector3": [1.0, 2.0, 3.0]}, {"$vector3": [0.0, 0.0, -1.0]}]}}},
            {"$remote_variant": {"type": 23, "value": {"$vector2int16": [-5, 9]}}},
            {"$remote_variant": {"type": 40, "value": {"$rect": [[1.0, 2.0], [3.0, 4.0]]}}},
            {"$remote_variant": {"type": 53, "value": {"$font": {"family": "", "weight": 700, "style": 1, "cached_face_id": ""}}}}
        ]);
        let receipt = SessionRecord {
            packet_kind: 131,
            world_sequence: 2,
            world_delta: json!({"version":1,"delta":true,"sequence":2,"actions":[
                {"sequence":1,"kind":"create","id":"p","node":{"id":"p","class_name":"Part","properties":create_props}},
                {"sequence":2,"kind":"event","id":"p","name":"OnClientEvent","arguments":event_args}
            ]})
            .into(),
            events: vec![json!({"key":"p","name":"OnClientEvent","arguments":event_args})],
            pings: vec![],
            tags: vec![],
            regions: vec![],
            metadata: vec![],
            property_changes: vec![],
        };
        let mut post_store = pre_store.clone();
        post_store.apply_delta(&receipt.world_delta).unwrap();
        let mut normalizer = RuntimeDeltaNormalizer::new(&schema).unwrap();
        let shared = normalizer
            .normalize_for_shared_view_worker(&pre, &post_store.view(), &receipt, false)
            .unwrap();
        assert_eq!(shared.compact_create_ids, ["p"]);
        assert_eq!(
            shared.worker_delta["actions"][1]["arguments"][2],
            json!({"$rect": [{"$vector2": [1.0, 2.0]}, {"$vector2": [3.0, 4.0]}]})
        );
        assert_eq!(
            shared.worker_delta["actions"][1]["arguments"][0],
            json!({"$ray": [{"$vector3": [1.0, 2.0, 3.0]}, {"$vector3": [0.0, 0.0, -1.0]}]})
        );

        let bad_set = record(
            json!({"version":1,"delta":true,"sequence":3,"actions":[
                {"sequence":3,"kind":"set","id":"p","fields":{"Axes":{"$axes":99}}}
            ]}),
            3,
        );
        assert!(normalizer.normalize(&post_store.view(), &bad_set, false).is_err());
    }

    #[test]
    fn arc_type_sharing_cow_service_roots_and_packed_passthroughs_preserve_exact_output() {
        let mut s = schema();
        // Add a non-transform class (`Folder`) alongside `Part` to verify the
        // `ClassTransformFlags == 0` fast path and `Arc` sharing.
        s.classes.push(ClassDesc {
            id: 1,
            name: "Folder".into(),
            properties: vec![2],
            events: vec![],
            isr_properties: vec![],
            unknown_u16: 0,
        });
        s.properties.push(PropertyDesc {
            id: 2,
            class: 1,
            name: "Name".into(),
            type_id: 2,
            enum_id: None,
            lr_type: None,
        });

        let shared_types = RuntimeDeltaNormalizer::build_class_property_types(&s).unwrap();
        let mut norm_from_arc =
            RuntimeDeltaNormalizer::with_class_property_types(Arc::clone(&shared_types));
        let mut norm_from_schema = RuntimeDeltaNormalizer::new(&s).unwrap();
        assert!(Arc::ptr_eq(norm_from_arc.class_property_types(), &shared_types));
        assert_eq!(
            norm_from_arc.class_transform_flags.get("Folder"),
            None,
            "Folder has no wire CFrame/PV/size transforms"
        );
        assert!(norm_from_arc.class_transform_flags.contains_key("Part"));

        let snapshot = json!({
            "version": 1,
            "sequence": 0,
            "services": {"Workspace": "ws"},
            "nodes": [
                {"id": "game", "class_name": "DataModel", "parent": null, "properties": {}},
                {"id": "ws", "class_name": "Workspace", "parent": null, "properties": {}}
            ]
        });
        norm_from_arc.bind_snapshot_services(&snapshot).unwrap();
        norm_from_schema.bind_snapshot_services(&snapshot).unwrap();
        let initial_roots_ptr = Arc::as_ptr(norm_from_arc.shared_service_roots());
        let cloned_norm = norm_from_arc.clone();
        assert!(Arc::ptr_eq(
            cloned_norm.class_property_types(),
            norm_from_arc.class_property_types()
        ));
        assert!(Arc::ptr_eq(
            cloned_norm.shared_service_roots(),
            norm_from_arc.shared_service_roots()
        ));

        let mut store = WorldStore::from_snapshot(&snapshot).unwrap();
        // Batch 1: empty-property Folder create, Part create, remove + recreate check, attribute, plain event.
        let pre1 = store.view();
        let mut batch1 = record(
            json!({
                "version": 1,
                "delta": true,
                "sequence": 4,
                "actions": [
                    {"sequence": 1, "kind": "create", "id": "f1", "node": {
                        "id": "f1", "class_name": "Folder", "parent": "ws",
                        "received_creation_complete": true, "origins": {}, "properties": {}
                    }},
                    {"sequence": 2, "kind": "create", "id": "p1", "node": {
                        "id": "p1", "class_name": "Part", "parent": "f1",
                        "received_creation_complete": true, "origins": {},
                        "properties": {
                            "CFrame": {"position": [3.0, 4.0, 5.0], "rotation_id": 2},
                            "size": {"$vector3": [2.0, 2.0, 2.0]}
                        }
                    }},
                    {"sequence": 3, "kind": "attribute", "id": "f1", "attribute_update": {"name": "Score", "known": true, "value": 10}},
                    {"sequence": 4, "kind": "event", "id": "p1", "name": "Changed", "arguments": ["Size"]}
                ]
            }),
            4,
        );
        batch1.events = vec![json!({"key": "p1", "name": "Changed", "arguments": ["Size"]})];
        store.apply_delta(&batch1.world_delta).unwrap();
        let post1 = store.view();

        let eager_arc = norm_from_arc.normalize(&pre1, &batch1, false).unwrap();
        let eager_schema = norm_from_schema.normalize(&pre1, &batch1, false).unwrap();
        let single_shot =
            normalize_session_record_with_types(Arc::clone(&shared_types), &pre1, &batch1, false)
                .unwrap();
        assert_eq!(eager_arc, eager_schema);
        assert_eq!(eager_arc.worker_delta["actions"][0]["node"]["origins"], json!({}));
        assert_eq!(
            eager_arc.worker_delta["actions"][0]["node"]["property_revisions"],
            json!({"Parent": 1})
        );
        assert_eq!(single_shot.worker_delta["actions"], eager_arc.worker_delta["actions"]);

        let shared1 = norm_from_arc
            .normalize_for_shared_view_worker(&pre1, &post1, &batch1, false)
            .unwrap();
        assert_eq!(shared1.compact_create_ids, ["f1", "p1"]);
        // Service roots Arc must remain untouched across non-service deltas.
        assert_eq!(Arc::as_ptr(norm_from_arc.shared_service_roots()), initial_roots_ptr);

        // Batch 2: remove before create on same ID must NOT compact-elide, while scalar sets
        // on Folder/Part and plain non-service removes stay zero-service-clone.
        let pre2 = store.view();
        let batch2 = record(
            json!({
                "version": 1,
                "delta": true,
                "sequence": 8,
                "actions": [
                    {"sequence": 5, "kind": "set", "id": "f1", "fields": {"Name": "Container"}},
                    {"sequence": 6, "kind": "set", "id": "p1", "fields": {"Anchored": true}},
                    {"sequence": 7, "kind": "remove", "id": "p1"},
                    {"sequence": 8, "kind": "create", "id": "p1", "node": {
                        "id": "p1", "class_name": "Part", "parent": "f1",
                        "properties": {"size": {"$vector3": [9.0, 9.0, 9.0]}}
                    }}
                ]
            }),
            8,
        );
        store.apply_delta(&batch2.world_delta).unwrap();
        let post2 = store.view();
        let shared2 = norm_from_arc
            .normalize_for_shared_view_worker(&pre2, &post2, &batch2, false)
            .unwrap();
        let full2 = norm_from_schema
            .normalize_for_shared_view(&pre2, &post2, &batch2, false)
            .unwrap();
        assert!(
            shared2.compact_create_ids.is_empty(),
            "remove + recreate in same batch must keep full create payload"
        );
        assert_eq!(shared2.worker_delta, full2.worker_delta);
        assert_eq!(Arc::as_ptr(norm_from_arc.shared_service_roots()), initial_roots_ptr);
    }

    #[test]
    fn shared_name_compact_create_reads_post_node_without_unpacking_eager_delta() {
        use crate::session::SessionCore;

        let mut s = schema();
        // Property 0 on Part: Name as SharedString (type 46), plus size (type 22).
        s.properties[0].name = "Name".into();
        s.properties[0].type_id = 46;

        let mut session = SessionCore::with_schema(s.clone(), 8, 1024 * 1024).unwrap();
        let mut globals = vec![129];
        globals.extend_from_slice(&[0; 7]);
        globals.push(1);
        globals.push(0);
        session.ingest(&globals).unwrap();

        let reader = session.retain(0).unwrap();
        let pre = session.world_view().unwrap();

        let name_bytes = b"SharedPartName";
        let key = crate::shared_payload::digest_raw(name_bytes);
        let mut pkt = vec![131, 2, 1];
        pkt.extend_from_slice(&7u32.to_le_bytes());
        pkt.extend_from_slice(&0u16.to_le_bytes()); // Part
        pkt.push(0); // property order 0 -> Name (SharedString)
        pkt.extend_from_slice(&key);
        pkt.extend_from_slice(&[255, 255]);
        pkt.extend_from_slice(&key);
        pkt.push(0);
        pkt.push(name_bytes.len() as u8);
        pkt.extend_from_slice(name_bytes);
        pkt.push(0); // nil parent
        pkt.push(0); // packet terminator
        session.ingest(&pkt).unwrap();

        let post = session.world_view().unwrap();
        let rows = session.read_after(reader, 0, 8).unwrap();
        let receipt = &rows.iter().find(|r| r.value.packet_kind == 131).unwrap().value;

        let mut shared_norm = RuntimeDeltaNormalizer::new(&s).unwrap();
        let compact = shared_norm
            .normalize_for_shared_view_worker(&pre, &post, receipt, false)
            .unwrap();
        assert_eq!(compact.compact_create_ids, ["1:7"]);
        assert_eq!(
            compact.worker_delta["actions"][0]["node"]["name"],
            "SharedPartName"
        );
        let mut eager_norm = RuntimeDeltaNormalizer::new(&s).unwrap();
        let eager = eager_norm.normalize(&pre, receipt, false).unwrap();
        assert_eq!(
            compact.worker_delta["actions"][0]["node"]["name"],
            eager.worker_delta["actions"][0]["node"]["name"]
        );
        session.release(reader).unwrap();
    }
}
