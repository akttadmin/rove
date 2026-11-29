//! Lazy engine-compatible projection over canonical packed world records.
//!
//! A projected node owns one `ReadOnlyNode` plus shared schema/service context.
//! Normalization is performed on demand and temporary JSON is dropped at the
//! end of each read; no projected all-world property map is retained.

use rove_client_core::{
    runtime_delta::{ClassPropertyTypeIndex, RuntimeDeltaNormalizer},
    runtime_snapshot::{
        decode_name_hex, normalize_node_values, project_node_origin, project_node_property,
        project_node_revision, projected_frame_winner,
    },
    schema::Schema,
    world::{ReadOnlyField, ReadOnlyNode, WorldView},
};
use serde_json::{Map, Value};
use std::{
    borrow::Cow,
    collections::HashMap,
    sync::{Arc, OnceLock},
};

pub type ServiceRootsMap = HashMap<String, (String, String)>;

fn empty_property_types() -> &'static Arc<ClassPropertyTypeIndex> {
    static EMPTY: OnceLock<Arc<ClassPropertyTypeIndex>> = OnceLock::new();
    EMPTY.get_or_init(|| Arc::new(HashMap::new()))
}

fn empty_service_roots() -> &'static Arc<ServiceRootsMap> {
    static EMPTY: OnceLock<Arc<ServiceRootsMap>> = OnceLock::new();
    EMPTY.get_or_init(|| Arc::new(HashMap::new()))
}

#[derive(Clone)]
pub struct ProjectionContext {
    property_types: Arc<ClassPropertyTypeIndex>,
    /// service id -> (class name, projected DataModel parent id)
    service_roots: Arc<ServiceRootsMap>,
}

impl ProjectionContext {
    pub fn new(schema: &Schema, service_roots: ServiceRootsMap) -> Result<Arc<Self>, String> {
        let property_types = if schema.classes.is_empty() {
            empty_property_types().clone()
        } else {
            let mut property_types = HashMap::with_capacity(schema.classes.len());
            for class in &schema.classes {
                let mut types = HashMap::with_capacity(
                    class.properties.len() + class.isr_properties.len(),
                );
                for property_id in class
                    .properties
                    .iter()
                    .copied()
                    .chain(class.isr_properties.iter().map(|&id| id as usize))
                {
                    let property = schema
                        .properties
                        .get(property_id)
                        .ok_or("schema class references missing property")?;
                    if property.class != class.id {
                        return Err("schema class property belongs to another class".into());
                    }
                    types.insert(property.name.clone(), property.type_id);
                }
                property_types.insert(class.name.clone(), types);
            }
            Arc::new(property_types)
        };
        Ok(Self::from_parts(property_types, service_roots))
    }

    pub fn from_parts(
        property_types: Arc<ClassPropertyTypeIndex>,
        service_roots: ServiceRootsMap,
    ) -> Arc<Self> {
        let service_roots = if service_roots.is_empty() {
            empty_service_roots().clone()
        } else {
            Arc::new(service_roots)
        };
        Self::from_shared_parts(property_types, service_roots)
    }

    pub fn from_shared_parts(
        property_types: Arc<ClassPropertyTypeIndex>,
        service_roots: Arc<ServiceRootsMap>,
    ) -> Arc<Self> {
        let service_roots = if service_roots.is_empty() {
            empty_service_roots().clone()
        } else {
            service_roots
        };
        Arc::new(Self {
            property_types,
            service_roots,
        })
    }

    pub fn from_normalizer(normalizer: &RuntimeDeltaNormalizer) -> Arc<Self> {
        let (property_types, service_roots) = normalizer.shared_projection_parts();
        Self::from_shared_parts(property_types, service_roots)
    }

    #[inline]
    pub fn property_types(&self) -> &Arc<ClassPropertyTypeIndex> {
        &self.property_types
    }

    #[inline]
    pub fn class_property_types(&self, class_name: &str) -> Option<&HashMap<String, u8>> {
        self.property_types.get(class_name)
    }

    #[inline]
    pub fn service_roots(&self) -> &Arc<ServiceRootsMap> {
        &self.service_roots
    }
}

#[derive(Clone)]
pub struct ProjectedWorldView {
    pub view: Arc<WorldView>,
    pub context: Arc<ProjectionContext>,
}

impl ProjectedWorldView {
    pub fn new(view: WorldView, context: Arc<ProjectionContext>) -> Self {
        Self {
            view: Arc::new(view),
            context,
        }
    }

    pub fn sequence(&self) -> u64 {
        self.view.sequence()
    }
    pub fn node_count(&self) -> usize {
        self.view.node_count()
    }

    pub fn for_each_node(&self, mut visit: impl FnMut(ProjectedNode)) {
        let context = self.context.clone();
        self.view.for_each_node(|node| {
            visit(ProjectedNode {
                node,
                context: context.clone(),
            })
        });
    }

    pub fn lookup_node(&self, id: &str) -> Option<ProjectedNode> {
        self.view.read_only_node(id).map(|node| ProjectedNode {
            node,
            context: self.context.clone(),
        })
    }
}

#[derive(Clone)]
pub struct ProjectedNode {
    node: ReadOnlyNode,
    context: Arc<ProjectionContext>,
}

impl ProjectedNode {
    #[inline]
    pub fn raw(&self) -> &ReadOnlyNode {
        &self.node
    }
    #[inline]
    pub fn context(&self) -> &Arc<ProjectionContext> {
        &self.context
    }
    #[inline]
    pub fn id(&self) -> &str {
        self.node.id()
    }
    #[inline]
    pub fn class_name(&self) -> &str {
        self.node.class_name()
    }
    #[inline]
    pub fn class_property_type(&self, key: &str) -> Option<u8> {
        self.context
            .property_types
            .get(self.class_name())
            .and_then(|types| types.get(key))
            .copied()
    }

    /// Borrowed/Cow projected name: avoids heap allocation whenever the node
    /// carries an explicit name sidecar, inline/uncompressed `Name` property,
    /// or defaults to its `ClassName`.
    pub fn name_str(&self) -> Result<Cow<'_, str>, String> {
        match self.node.name() {
            ReadOnlyField::Value(name) => return Ok(Cow::Borrowed(name)),
            ReadOnlyField::Null => return Err("node name is null".into()),
            ReadOnlyField::Missing => {}
        }
        if !self.node.has_property("Name") {
            return Ok(Cow::Borrowed(self.class_name()));
        }
        if let Some(name) = self.node.property_cow_str("Name") {
            return Ok(name);
        }
        match self.node.property("Name") {
            None => Ok(Cow::Borrowed(self.class_name())),
            Some(Value::String(name)) => Ok(Cow::Owned(name)),
            Some(Value::Object(value)) if value.len() == 1 && value.contains_key("$bytes_hex") => {
                let hex = value["$bytes_hex"]
                    .as_str()
                    .ok_or("encoded Name bytes must be hexadecimal text")?;
                decode_name_hex(hex).map(Cow::Owned)
            }
            Some(_) => Err("world Name property must be a string when present".into()),
        }
    }

    /// Projected name follows initial/create normalization: explicit sidecar,
    /// then string/encoded Name property, then class name.
    pub fn name(&self) -> Result<String, String> {
        self.name_str().map(Cow::into_owned)
    }

    /// Compare the projected name without allocating an owned `String` when
    /// borrowed from the node sidecar or `ClassName`.
    pub fn name_matches(&self, expected: &str) -> Result<bool, String> {
        Ok(self.name_str()?.as_ref() == expected)
    }

    /// Zero-allocation borrowed parent ID (resolving service-root DataModel
    /// fallbacks directly from `ProjectionContext` without cloning `String`).
    pub fn parent_str(&self) -> ReadOnlyField<&str> {
        if !self.context.service_roots.is_empty() {
            if let Some((service_class, fallback)) = self.context.service_roots.get(self.id()) {
                if service_class == self.class_name()
                    && (self.node.created_sequence().is_some()
                        || matches!(
                            self.node.parent(),
                            ReadOnlyField::Missing | ReadOnlyField::Null
                        ))
                    && self.node.record_field("destroyed") != Some(Value::Bool(true))
                {
                    return ReadOnlyField::Value(fallback.as_str());
                }
            }
        }
        self.node.parent()
    }

    pub fn parent(&self) -> ReadOnlyField<String> {
        match self.parent_str() {
            ReadOnlyField::Missing => ReadOnlyField::Missing,
            ReadOnlyField::Null => ReadOnlyField::Null,
            ReadOnlyField::Value(parent) => ReadOnlyField::Value(parent.to_owned()),
        }
    }

    /// Check a hierarchy edge without allocating a copied parent ID.
    #[inline]
    pub fn parent_matches(&self, parent: &str) -> bool {
        matches!(self.parent_str(), ReadOnlyField::Value(value) if value == parent)
    }

    /// Read a single attribute directly without unpacking all attributes or
    /// calling `normalized_node()`.
    #[inline]
    pub fn attribute(&self, key: &str) -> Option<Value> {
        self.node.metadata_field("attributes", key)
    }

    #[inline]
    pub fn has_property(&self, key: &str) -> bool {
        self.node.has_property(key)
    }

    #[inline]
    pub fn property_bool(&self, key: &str) -> Option<bool> {
        self.node.property_bool(key)
    }

    #[inline]
    pub fn property_i64(&self, key: &str) -> Option<i64> {
        self.node.property_i64(key)
    }

    #[inline]
    pub fn property_f64(&self, key: &str) -> Option<f64> {
        self.node.property_f64(key)
    }

    #[inline]
    pub fn property_str(&self, key: &str) -> Option<&str> {
        self.node.property_str(key)
    }

    #[inline]
    pub fn property_cow_str(&self, key: &str) -> Option<Cow<'_, str>> {
        self.node.property_cow_str(key)
    }

    #[inline]
    pub fn property_vec2(&self, key: &str) -> Option<[f64; 2]> {
        self.node.property_vec2(key)
    }

    #[inline]
    pub fn property_vec3(&self, key: &str) -> Option<[f64; 3]> {
        self.node.property_vec3(key)
    }

    #[inline]
    pub fn property_color3(&self, key: &str) -> Option<[f64; 3]> {
        self.node.property_color3(key)
    }

    #[inline]
    pub fn property_cframe(&self, key: &str) -> Option<([f64; 3], Option<[f64; 9]>)> {
        self.node.property_cframe(key)
    }

    #[inline]
    pub fn metadata_u64(&self, section: &str, key: &str) -> Option<u64> {
        self.node.metadata_u64(section, key)
    }

    /// Zero-JSON projected `Size` (`Vector3`), resolving lowercase wire `size`
    /// (schema type 22) when `Size` itself is absent.
    #[inline]
    pub fn projected_size_vec3(&self) -> Option<[f64; 3]> {
        if matches!(self.class_property_type("Size"), Some(27 | 51 | 57)) {
            return None;
        }
        let v = self.node.property_vec3("Size").or_else(|| {
            (!self.node.has_property("Size") && self.class_property_type("size") == Some(22))
                .then(|| self.node.property_vec3("size"))
                .flatten()
        })?;
        v.iter()
            .all(|x| x.is_finite() && x.abs() <= f32::MAX as f64)
            .then_some(v)
    }

    /// Zero-JSON projected `Position` (`Vector3`), resolving `CFrame` vs
    /// `ReplicationPV` revision precedence and explicit `Position` overrides.
    #[inline]
    pub fn projected_position_vec3(&self) -> Option<[f64; 3]> {
        let cf = self.node.property_cframe("CFrame");
        if cf.is_none() && self.node.has_property("CFrame") {
            return None;
        }
        let rp = self.node.property_cframe("ReplicationPV");
        if rp.is_none() && self.node.has_property("ReplicationPV") {
            return None;
        }
        let valid_vec3 =
            |v: [f64; 3]| v.iter().all(|x| x.is_finite() && x.abs() <= f32::MAX as f64);
        let winner = match (cf, rp) {
            (Some((cf_pos, _)), Some((rp_pos, _))) => {
                let created = self.node.created_sequence().unwrap_or(0);
                let cf_rev = self
                    .node
                    .metadata_u64("property_revisions", "CFrame")
                    .unwrap_or(created);
                let rp_rev = self
                    .node
                    .metadata_u64("property_revisions", "ReplicationPV")
                    .unwrap_or(created);
                Some(if rp_rev > cf_rev {
                    (rp_pos, rp_rev)
                } else {
                    (cf_pos, cf_rev)
                })
            }
            (Some((cf_pos, _)), None) => {
                let cf_rev = self
                    .node
                    .metadata_u64("property_revisions", "CFrame")
                    .unwrap_or_else(|| self.node.created_sequence().unwrap_or(0));
                Some((cf_pos, cf_rev))
            }
            (None, Some((rp_pos, _))) => {
                let rp_rev = self
                    .node
                    .metadata_u64("property_revisions", "ReplicationPV")
                    .unwrap_or_else(|| self.node.created_sequence().unwrap_or(0));
                Some((rp_pos, rp_rev))
            }
            (None, None) => None,
        };
        if let Some((pos, winner_rev)) = winner {
            if !self.node.has_property("Position") {
                return valid_vec3(pos).then_some(pos);
            }
            let pos_rev = self
                .node
                .metadata_u64("property_revisions", "Position")
                .or_else(|| self.node.created_sequence())?;
            if pos_rev <= winner_rev {
                return valid_vec3(pos).then_some(pos);
            }
            let explicit = self.node.property_vec3("Position")?;
            return (!matches!(self.class_property_type("Position"), Some(27 | 51 | 57))
                && valid_vec3(explicit))
            .then_some(explicit);
        }
        if matches!(self.class_property_type("Position"), Some(27 | 51 | 57)) {
            return None;
        }
        self.node
            .property_vec3("Position")
            .filter(|&v| valid_vec3(v))
    }

    /// Zero-JSON projected `CFrame` (`(position, rotation_matrix)`), resolving
    /// `CFrame` vs `ReplicationPV` revision precedence.
    #[inline]
    pub fn projected_cframe(&self) -> Option<([f64; 3], [f64; 9])> {
        let cf = self.node.property_cframe("CFrame");
        if cf.is_none() && self.node.has_property("CFrame") {
            return None;
        }
        let rp = self.node.property_cframe("ReplicationPV");
        if rp.is_none() && self.node.has_property("ReplicationPV") {
            return None;
        }
        let (pos, rot) = match (cf, rp) {
            (Some(cf_frame), Some(rp_frame)) => {
                let created = self.node.created_sequence().unwrap_or(0);
                let cf_rev = self
                    .node
                    .metadata_u64("property_revisions", "CFrame")
                    .unwrap_or(created);
                let rp_rev = self
                    .node
                    .metadata_u64("property_revisions", "ReplicationPV")
                    .unwrap_or(created);
                let (p, r) = if rp_rev > cf_rev { rp_frame } else { cf_frame };
                (p, r?)
            }
            (Some((p, Some(r))), None) | (None, Some((p, Some(r)))) => (p, r),
            _ => return None,
        };
        (pos.iter().all(|x| x.is_finite() && x.abs() <= f32::MAX as f64)
            && rot.iter().all(|x| x.is_finite()))
        .then_some((pos, rot))
    }

    /// Project only the property-related maps (`properties`, `origins`,
    /// `property_revisions`) required by `normalize_node_values`, without
    /// unpacking unrelated sections (`attributes`, `tags`, `collection_tags`)
    /// or cloning header strings and intermediate maps.
    fn normalized_property_sections(&self) -> Result<Map<String, Value>, String> {
        let mut object = Map::with_capacity(3);
        let properties = match self.node.properties() {
            ReadOnlyField::Missing => None,
            ReadOnlyField::Null => {
                object.insert("properties".into(), Value::Null);
                None
            }
            ReadOnlyField::Value(properties) => Some(properties),
        };
        for section in ["origins", "property_revisions"] {
            match self.node.metadata_section(section) {
                ReadOnlyField::Missing => {}
                ReadOnlyField::Null => {
                    object.insert(section.into(), Value::Null);
                }
                ReadOnlyField::Value(value) => {
                    object.insert(section.into(), value);
                }
            }
        }
        let Some(properties) = properties else {
            return Ok(object);
        };
        if let Some(sequence) = self.node.created_sequence() {
            let mut origins = match object.remove("origins") {
                Some(Value::Object(map)) => map,
                _ => Map::with_capacity(properties.len()),
            };
            let mut revisions = match object.remove("property_revisions") {
                Some(Value::Object(map)) => map,
                _ => Map::with_capacity(properties.len() + 1),
            };
            let seq_val = Value::from(sequence);
            for key in properties.keys() {
                if !origins.contains_key(key.as_str()) {
                    origins.insert(key.clone(), Value::String("received".into()));
                }
                if !revisions.contains_key(key.as_str()) {
                    revisions.insert(key.clone(), seq_val.clone());
                }
            }
            if !revisions.contains_key("Parent") {
                revisions.insert("Parent".into(), seq_val);
            }
            object.insert("origins".into(), Value::Object(origins));
            object.insert("property_revisions".into(), Value::Object(revisions));
        }
        object.insert("properties".into(), Value::Object(properties));
        let mut value = Value::Object(object);
        normalize_node_values(
            &mut value,
            self.context.property_types.get(self.class_name()),
        )?;
        match value {
            Value::Object(map) => Ok(map),
            _ => unreachable!(),
        }
    }

    /// A normalized engine property. Absent and explicit JSON null remain
    /// distinct (`None` versus `Some(Value::Null)`).
    pub fn property(&self, key: &str) -> Result<Option<Value>, String> {
        project_node_property(
            &self.node,
            self.context.property_types.get(self.class_name()),
            key,
        )
    }

    pub fn origin(&self, key: &str) -> Result<Option<Value>, String> {
        project_node_origin(
            &self.node,
            self.context.property_types.get(self.class_name()),
            key,
        )
    }

    pub fn revision(&self, key: &str) -> Result<Option<Value>, String> {
        project_node_revision(
            &self.node,
            self.context.property_types.get(self.class_name()),
            key,
        )
    }

    /// Explicit full-section operation, intended for clone/export only.
    pub fn section(&self, section: &str) -> Result<ReadOnlyField<Value>, String> {
        match section {
            "attributes" | "tags" | "collection_tags" => Ok(self.node.metadata_section(section)),
            "id" => Ok(ReadOnlyField::Value(Value::String(self.id().to_owned()))),
            "class_name" => Ok(ReadOnlyField::Value(Value::String(
                self.class_name().to_owned(),
            ))),
            "name" => Ok(ReadOnlyField::Value(Value::String(self.name()?))),
            "parent" => Ok(match self.parent_str() {
                ReadOnlyField::Missing => ReadOnlyField::Missing,
                ReadOnlyField::Null => ReadOnlyField::Null,
                ReadOnlyField::Value(parent) => {
                    ReadOnlyField::Value(Value::String(parent.to_owned()))
                }
            }),
            "properties" | "origins" | "property_revisions" => {
                let mut map = self.normalized_property_sections()?;
                Ok(match map.remove(section) {
                    None => ReadOnlyField::Missing,
                    Some(Value::Null) => ReadOnlyField::Null,
                    Some(value) => ReadOnlyField::Value(value),
                })
            }
            _ => {
                let _ = self.name_str()?;
                let _ = self.normalized_property_sections()?;
                Ok(ReadOnlyField::Missing)
            }
        }
    }

    pub fn section_len(&self, section: &str) -> Result<Option<usize>, String> {
        if matches!(section, "attributes" | "tags" | "collection_tags") {
            return Ok(match self.node.metadata_section(section) {
                ReadOnlyField::Missing | ReadOnlyField::Null => None,
                ReadOnlyField::Value(Value::Object(map)) => Some(map.len()),
                ReadOnlyField::Value(Value::Array(items)) => Some(items.len()),
                ReadOnlyField::Value(_) => None,
            });
        }
        if section == "properties" {
            return match self.node.properties_len() {
                ReadOnlyField::Missing | ReadOnlyField::Null => Ok(None),
                ReadOnlyField::Value(mut count) => {
                    if !self.node.has_property("Size")
                        && self.node.has_property("size")
                        && self
                            .context
                            .property_types
                            .get(self.class_name())
                            .and_then(|types| types.get("size"))
                            == Some(&22)
                    {
                        count += 1;
                    }
                    if let Some(winner) = projected_frame_winner(&self.node)? {
                        if winner == "ReplicationPV" && !self.node.has_property("CFrame") {
                            count += 1;
                        }
                        if !self.node.has_property("Position") {
                            count += 1;
                        }
                    }
                    for key in [
                        "AssemblyLinearVelocity",
                        "Velocity",
                        "AssemblyAngularVelocity",
                        "RotVelocity",
                    ] {
                        if !self.node.has_property(key)
                            && project_node_property(&self.node, None, key)?.is_some()
                        {
                            count += 1;
                        }
                    }
                    Ok(Some(count))
                }
            };
        }
        let mut map = self.normalized_property_sections()?;
        let Some(value) = map.remove(section) else {
            return Ok(None);
        };
        if value.is_null() {
            return Ok(None);
        }
        Ok(value.as_object().map(|entries| entries.len()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine_world_view::SharedWorldView;
    use serde_json::json;
    use rove_client_core::{
        runtime_snapshot::{build_runtime_snapshot, RuntimeSnapshotMetadata},
        schema::{ClassDesc, PropertyDesc},
        world::WorldStore,
    };

    fn schema() -> Schema {
        Schema {
            version: 3,
            flags: 0,
            enums: vec![],
            classes: vec![ClassDesc {
                id: 0,
                name: "Part".into(),
                properties: vec![0, 1, 2],
                events: vec![],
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
                    name: "ReplicationPV".into(),
                    type_id: 57,
                    enum_id: None,
                    lr_type: None,
                },
                PropertyDesc {
                    id: 2,
                    class: 0,
                    name: "size".into(),
                    type_id: 22,
                    enum_id: None,
                    lr_type: None,
                },
            ],
            events: vec![],
            strings: vec![String::new()],
            names: vec![],
            lr_types: vec![],
            parent_property_id: 3,
            decoded_bytes: 0,
        }
    }

    #[test]
    fn projected_initial_fields_match_snapshot_normalizer() {
        let schema = schema();
        let raw = json!({"version":1,"sequence":4,"nodes":[{"id":"p","class_name":"Part","properties":{
            "CFrame":{"position":[1.0,2.0,3.0],"rotation_id":2},
            "ReplicationPV":{"position":[5.0,6.0,7.0],"rotation":1},
            "size":{"$vector3":[2.0,3.0,4.0]}
        },"property_revisions":{"CFrame":2,"ReplicationPV":3}}]});
        let expected =
            build_runtime_snapshot(&schema, &raw, &RuntimeSnapshotMetadata::default()).unwrap();
        let store = WorldStore::from_snapshot(&raw).unwrap();
        let context = ProjectionContext::new(&schema, HashMap::new()).unwrap();
        let view = SharedWorldView::projected(store.view(), context);
        let node = view.lookup_node("p").unwrap();
        let expected_node = &expected["nodes"][0];
        for key in ["CFrame", "ReplicationPV", "size", "Size", "Position"] {
            assert_eq!(
                node.property(key).unwrap(),
                expected_node["properties"].get(key).cloned()
            );
            assert_eq!(
                node.origin(key).unwrap(),
                expected_node["origins"].get(key).cloned()
            );
            assert_eq!(
                node.revision(key).unwrap(),
                expected_node["property_revisions"].get(key).cloned()
            );
        }
    }

    #[test]
    fn created_node_defaults_metadata_without_retaining_sequence_maps() {
        let schema = schema();
        let mut store =
            WorldStore::from_snapshot(&json!({"version":1,"sequence":0,"nodes":[]})).unwrap();
        store.apply_delta(&json!({"version":1,"delta":true,"sequence":7,"actions":[{"sequence":7,"kind":"create","node":{
            "id":"p","class_name":"Part","properties":{"size":{"$vector3":[1,1,1]}}
        }}]})).unwrap();
        let context = ProjectionContext::new(&schema, HashMap::new()).unwrap();
        let view = SharedWorldView::projected(store.view(), context);
        let node = view.lookup_node("p").unwrap();
        assert_eq!(node.origin("size").unwrap(), Some(json!("received")));
        assert_eq!(node.revision("size").unwrap(), Some(json!(7)));
        assert_eq!(
            node.origin("Size").unwrap(),
            Some(json!("derived_received"))
        );
        assert_eq!(node.revision("Size").unwrap(), Some(json!(7)));
        assert_eq!(node.revision("Parent").unwrap(), Some(json!(7)));
        assert_eq!(node.raw().created_sequence(), Some(7));
    }

    #[test]
    fn context_clones_in_o1_and_borrowed_node_helpers_preserve_projection_semantics() {
        let schema = schema();
        let services = HashMap::from([(
            "ws".to_owned(),
            ("Workspace".to_owned(), "game".to_owned()),
        )]);
        let context = ProjectionContext::new(&schema, services).unwrap();
        let cloned = (*context).clone();
        assert!(Arc::ptr_eq(context.property_types(), cloned.property_types()));
        assert!(Arc::ptr_eq(context.service_roots(), cloned.service_roots()));
        assert_eq!(context.class_property_types("Part").unwrap().get("size"), Some(&22));

        let raw = json!({
            "version": 1,
            "sequence": 9,
            "nodes": [
                {"id": "ws", "class_name": "Workspace", "properties": {}},
                {"id": "sidecar", "class_name": "Part", "name": "Spawn", "parent": "ws",
                 "properties": {"size": {"$vector3": [2.0, 3.0, 4.0]}},
                 "attributes": {"tag_id": 7}},
                {"id": "default_name", "class_name": "Part", "parent": "ws", "properties": {}},
                {"id": "hex_name", "class_name": "Part", "properties": {"Name": {"$bytes_hex": "4142"}}}
            ]
        });
        let store = WorldStore::from_snapshot(&raw).unwrap();
        let view = SharedWorldView::projected(store.view(), context);

        let ws = view.lookup_node("ws").unwrap();
        assert!(matches!(ws.name_str().unwrap(), Cow::Borrowed("Workspace")));
        assert_eq!(ws.parent_str(), ReadOnlyField::Value("game"));
        assert!(ws.parent_matches("game"));

        let sidecar = view.lookup_node("sidecar").unwrap();
        assert!(matches!(sidecar.name_str().unwrap(), Cow::Borrowed("Spawn")));
        assert!(sidecar.name_matches("Spawn").unwrap());
        assert_eq!(sidecar.parent_str(), ReadOnlyField::Value("ws"));
        assert_eq!(sidecar.class_property_type("size"), Some(22));
        assert_eq!(sidecar.attribute("tag_id"), Some(json!(7)));
        assert_eq!(
            sidecar.section("properties").unwrap(),
            ReadOnlyField::Value(json!({
                "size": {"$vector3": [2.0, 3.0, 4.0]},
                "Size": {"$vector3": [2.0, 3.0, 4.0]}
            }))
        );
        assert_eq!(sidecar.section_len("properties").unwrap(), Some(2));
        assert_eq!(sidecar.section_len("origins").unwrap(), Some(1));

        let default_node = view.lookup_node("default_name").unwrap();
        assert!(matches!(default_node.name_str().unwrap(), Cow::Borrowed("Part")));

        let hex_node = view.lookup_node("hex_name").unwrap();
        assert_eq!(hex_node.name_str().unwrap().as_ref(), "AB");
    }

    #[test]
    fn from_normalizer_shares_service_roots_arc_and_typed_projected_getters_match_json() {
        let schema = schema();
        let mut normalizer = RuntimeDeltaNormalizer::new(&schema).unwrap();
        normalizer
            .bind_snapshot_services(&json!({
                "nodes": [
                    {"id": "game", "class_name": "DataModel", "name": "Game"},
                    {"id": "ws", "class_name": "Workspace", "name": "Workspace", "parent": "game"}
                ],
                "services": {"Workspace": "ws"}
            }))
            .unwrap();
        let context = ProjectionContext::from_normalizer(&normalizer);
        assert!(Arc::ptr_eq(
            context.property_types(),
            normalizer.class_property_types()
        ));
        assert!(Arc::ptr_eq(
            context.service_roots(),
            normalizer.shared_service_roots()
        ));

        let raw = json!({
            "version": 1,
            "sequence": 4,
            "nodes": [
                {
                    "id": "p_pv",
                    "class_name": "Part",
                    "properties": {
                        "Name": "InlineName",
                        "Anchored": true,
                        "Transparency": 0.25,
                        "Reflectance": 3,
                        "Material": "SmoothPlastic",
                        "MeshId": "rbxassetid://123456",
                        "Color": {"$color3": [0.2, 0.4, 0.8]},
                        "size": {"$vector3": [4.0, 2.0, 6.0]},
                        "CFrame": {"position": [1.0, 2.0, 3.0], "rotation_id": 2},
                        "ReplicationPV": {"$cframe": {"position": [9.0, 8.0, 7.0], "rotation": [1.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 1.0]}}
                    },
                    "property_revisions": {"CFrame": 2, "ReplicationPV": 4}
                },
                {
                    "id": "p_pos_only",
                    "class_name": "Part",
                    "properties": {
                        "Position": {"$vector3": [-3.5, 1.25, 12.0]}
                    }
                }
            ]
        });
        let store = WorldStore::from_snapshot(&raw).unwrap();
        let view = SharedWorldView::projected(store.view(), context);

        let pv = view.lookup_node("p_pv").unwrap();
        assert_eq!(pv.name_str().unwrap().as_ref(), "InlineName");
        assert_eq!(pv.property_bool("Anchored"), Some(true));
        assert_eq!(pv.property_f64("Transparency"), Some(0.25));
        assert_eq!(pv.property_i64("Reflectance"), Some(3));
        assert_eq!(pv.property_cow_str("Material").as_deref(), Some("SmoothPlastic"));
        assert_eq!(pv.property_cow_str("MeshId").as_deref(), Some("rbxassetid://123456"));
        assert_eq!(pv.property_color3("Color"), Some([0.2, 0.4, 0.8]));
        assert_eq!(pv.projected_size_vec3(), Some([4.0, 2.0, 6.0]));
        assert_eq!(pv.projected_position_vec3(), Some([9.0, 8.0, 7.0]));
        assert_eq!(
            pv.projected_cframe(),
            Some(([9.0, 8.0, 7.0], [1.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 1.0]))
        );

        let pos_only = view.lookup_node("p_pos_only").unwrap();
        assert_eq!(pos_only.projected_position_vec3(), Some([-3.5, 1.25, 12.0]));
    }
}
