//! A node's property values, with constructor defaults shared instead of copied.
//!
//! `Instance.new` used to copy every constructor default into each node. As
//! `serde_json` values, a typical Part's ~56 defaults cost 20-45 KiB: every
//! tiny nested object (`{"$vector3":[..]}`, `{"$enum":{..}}`) is a full
//! 11-slot BTreeMap leaf. A `PropertyMap` keeps only the node's own values and
//! reads the class's static catalog records for everything else. It behaves
//! exactly like the previously copied map: same keys, values and sorted order.
use serde_json::{Map, Value};

type JsonMap = Map<String, Value>;

#[derive(Clone, Default, Debug)]
pub struct PropertyMap {
    own: JsonMap,
    /// Constructor catalog records (`{key: {"value": ..}}`). A record without
    /// a `value` was never copied, so it is not part of the map.
    defaults: Option<&'static JsonMap>,
    /// Default keys that were removed (or cleared) and must stay hidden.
    /// Exactly sized: a boxed slice header is 8 bytes smaller than a `Vec`.
    hidden: Box<[String]>,
}

impl PropertyMap {
    pub fn new() -> Self {
        Self::default()
    }

    /// A map whose initial contents are the `value` of each catalog record.
    pub fn with_defaults(defaults: &'static JsonMap) -> Self {
        Self { own: JsonMap::new(), defaults: Some(defaults), hidden: Box::default() }
    }

    /// The shared constructor records, if this map uses any.
    pub fn defaults(&self) -> Option<&'static JsonMap> {
        self.defaults
    }

    /// Store a complete map against `defaults`: values equal to their default
    /// are not copied, and missing defaults become hidden. `to_map()` of the
    /// result is exactly `full`.
    pub fn from_full(full: JsonMap, defaults: Option<&'static JsonMap>) -> Self {
        let Some(defaults) = defaults else {
            return full.into();
        };
        let mut hidden = Vec::new();
        for (key, record) in defaults {
            if record.get("value").is_some() && !full.contains_key(key) {
                hidden.push(key.clone());
            }
        }
        let own = full
            .into_iter()
            .filter(|(key, value)| defaults.get(key).and_then(|record| record.get("value")) != Some(value))
            .collect();
        Self { own, defaults: Some(defaults), hidden: hidden.into_boxed_slice() }
    }

    fn push_hidden(&mut self, key: &str) {
        let mut hidden = std::mem::take(&mut self.hidden).into_vec();
        hidden.reserve_exact(1);
        hidden.push(key.to_owned());
        self.hidden = hidden.into_boxed_slice();
    }

    fn default_value(&self, key: &str) -> Option<&'static Value> {
        let defaults = self.defaults?;
        if self.hidden.iter().any(|hidden| hidden == key) {
            return None;
        }
        defaults.get(key)?.get("value")
    }

    fn default_entries(&self) -> impl Iterator<Item = (&'static String, &'static Value)> + '_ {
        self.defaults
            .into_iter()
            .flat_map(|defaults| defaults.iter())
            .filter_map(move |(key, record)| {
                let value = record.get("value")?;
                (!self.own.contains_key(key) && !self.hidden.iter().any(|hidden| hidden == key))
                    .then_some((key, value))
            })
    }

    /// Values set on this node, without the shared defaults.
    pub fn own(&self) -> &JsonMap {
        &self.own
    }

    /// Default keys removed from this map.
    pub fn hidden(&self) -> &[String] {
        &self.hidden
    }

    /// Hide a default as if it had been removed (used to rebuild a map).
    pub fn hide(&mut self, key: &str) {
        if self.default_value(key).is_some() && !self.own.contains_key(key) {
            self.push_hidden(key);
        }
    }

    pub fn get(&self, key: &str) -> Option<&Value> {
        self.own.get(key).or_else(|| self.default_value(key))
    }

    pub fn contains_key(&self, key: &str) -> bool {
        self.get(key).is_some()
    }

    pub fn len(&self) -> usize {
        self.own.len() + self.default_entries().count()
    }

    pub fn is_empty(&self) -> bool {
        self.own.is_empty() && self.default_entries().next().is_none()
    }

    /// Same return value as `Map::insert`: the previous value, if any.
    pub fn insert(&mut self, key: String, value: Value) -> Option<Value> {
        let previous_default = if self.own.contains_key(&key) {
            None
        } else {
            self.default_value(&key).cloned()
        };
        if self.hidden.iter().any(|hidden| hidden == &key) {
            let hidden = std::mem::take(&mut self.hidden).into_vec();
            self.hidden = hidden.into_iter().filter(|hidden| hidden != &key).collect();
        }
        self.own.insert(key, value).or(previous_default)
    }

    pub fn remove(&mut self, key: &str) -> Option<Value> {
        let own = self.own.remove(key);
        let default = self.default_value(key).cloned();
        if default.is_some() {
            self.push_hidden(key);
        }
        own.or(default)
    }

    /// Copy-on-write: a default becomes the node's own value before mutation.
    pub fn get_mut(&mut self, key: &str) -> Option<&mut Value> {
        if !self.own.contains_key(key) {
            let default = self.default_value(key)?.clone();
            self.own.insert(key.to_owned(), default);
        }
        self.own.get_mut(key)
    }

    pub fn clear(&mut self) {
        self.own.clear();
        self.hidden = Box::default();
        self.defaults = None;
    }

    /// Entries in sorted key order, like the copied `BTreeMap`.
    pub fn iter(&self) -> impl Iterator<Item = (&String, &Value)> + '_ {
        let mut entries: Vec<(&String, &Value)> = self.own.iter().collect();
        entries.extend(self.default_entries().map(|(key, value)| (key as &String, value as &Value)));
        entries.sort_unstable_by(|left, right| left.0.cmp(right.0));
        entries.into_iter()
    }

    pub fn keys(&self) -> impl Iterator<Item = &String> + '_ {
        self.iter().map(|(key, _)| key)
    }

    /// The full map, for serialization and APIs that need a `Map`.
    pub fn to_map(&self) -> JsonMap {
        self.iter().map(|(key, value)| (key.clone(), value.clone())).collect()
    }

    /// Release spare storage when nothing of the node's own remains.
    pub fn shrink(&mut self) {
        if self.own.is_empty() {
            self.own = JsonMap::new();
        }
        if self.hidden.is_empty() {
            self.hidden = Box::default();
        }
    }
}

impl std::ops::Index<&str> for PropertyMap {
    type Output = Value;
    /// Panics on a missing key, like `serde_json::Map`.
    fn index(&self, key: &str) -> &Value {
        self.get(key).expect("no entry found for key")
    }
}

impl From<JsonMap> for PropertyMap {
    fn from(own: JsonMap) -> Self {
        Self { own, defaults: None, hidden: Box::default() }
    }
}

impl PartialEq for PropertyMap {
    fn eq(&self, other: &Self) -> bool {
        self.len() == other.len() && self.iter().all(|(key, value)| other.get(key) == Some(value))
    }
}

impl serde::Serialize for PropertyMap {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeMap;
        let mut map = serializer.serialize_map(Some(self.len()))?;
        for (key, value) in self.iter() {
            map.serialize_entry(key, value)?;
        }
        map.end()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn defaults() -> &'static JsonMap {
        Box::leak(Box::new(
            json!({
                "Anchored": {"value": false},
                "Size": {"value": {"$vector3": [4, 1, 2]}},
                "NoValue": {"writable": true},
                "Transparency": {"value": 0}
            })
            .as_object()
            .unwrap()
            .clone(),
        ))
    }

    fn copied(defaults: &JsonMap) -> JsonMap {
        defaults
            .iter()
            .filter_map(|(key, record)| Some((key.clone(), record.get("value")?.clone())))
            .collect()
    }

    fn same(lazy: &PropertyMap, eager: &JsonMap) {
        assert_eq!(lazy.to_map(), *eager);
        assert_eq!(lazy.len(), eager.len());
        assert_eq!(lazy.is_empty(), eager.is_empty());
        assert_eq!(lazy.keys().cloned().collect::<Vec<_>>(), eager.keys().cloned().collect::<Vec<_>>());
        for key in ["Anchored", "Size", "NoValue", "Transparency", "Color", "Name"] {
            assert_eq!(lazy.get(key), eager.get(key), "{key}");
            assert_eq!(lazy.contains_key(key), eager.contains_key(key), "{key}");
        }
        assert_eq!(serde_json::to_value(lazy).unwrap(), Value::Object(eager.clone()));
    }

    #[test]
    fn behaves_exactly_like_the_copied_constructor_map() {
        let defaults = defaults();
        let mut lazy = PropertyMap::with_defaults(defaults);
        let mut eager = copied(defaults);
        same(&lazy, &eager);
        assert_eq!(lazy.insert("Anchored".into(), json!(true)), eager.insert("Anchored".into(), json!(true)));
        assert_eq!(lazy.insert("Color".into(), json!(1)), eager.insert("Color".into(), json!(1)));
        same(&lazy, &eager);
        assert_eq!(lazy.remove("Size"), eager.remove("Size"));
        assert_eq!(lazy.remove("Size"), eager.remove("Size"));
        assert_eq!(lazy.remove("Missing"), eager.remove("Missing"));
        same(&lazy, &eager);
        assert_eq!(lazy.insert("Size".into(), json!(2)), eager.insert("Size".into(), json!(2)));
        same(&lazy, &eager);
        *lazy.get_mut("Transparency").unwrap() = json!(0.5);
        *eager.get_mut("Transparency").unwrap() = json!(0.5);
        assert_eq!(lazy.get_mut("Missing").is_none(), eager.get_mut("Missing").is_none());
        same(&lazy, &eager);
        let cloned = lazy.clone();
        assert!(cloned == lazy);
        lazy.clear();
        eager.clear();
        same(&lazy, &eager);
        assert!(cloned != lazy);
        // Defaults are shared, not copied.
        let fresh = PropertyMap::with_defaults(defaults);
        assert_eq!(fresh.own.len(), 0);
        assert_eq!(fresh.len(), 3);
    }

    #[test]
    fn from_full_round_trips_any_map_against_defaults() {
        let defaults = defaults();
        let mut full = copied(defaults);
        let unchanged = PropertyMap::from_full(full.clone(), Some(defaults));
        assert!(unchanged.own.is_empty() && unchanged.hidden.is_empty());
        same(&unchanged, &full);
        // Changed, removed, added and type-changed (0 vs 0.0) values.
        full.insert("Anchored".into(), json!(true));
        full.remove("Size");
        full.insert("Color".into(), json!([1, 2, 3]));
        full.insert("Transparency".into(), json!(0.0));
        let compact = PropertyMap::from_full(full.clone(), Some(defaults));
        same(&compact, &full);
        assert_eq!(&*compact.hidden, ["Size"]);
        assert!(!compact.own.contains_key("NoValue"));
        same(&PropertyMap::from_full(full.clone(), None), &full);
    }
}
