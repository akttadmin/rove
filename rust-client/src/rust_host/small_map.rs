//! A tiny sorted map for per-node local overrides.
//!
//! `serde_json::Map` is a BTreeMap, and its first leaf is a full 11-slot node
//! (a 640-byte block) even for one entry. Most nodes that have local overrides
//! have one to a few (a script set `Transparency`, or `Name` and `Parent`).
//! `SmallMap` keeps the entries in one sorted, exactly sized boxed slice (one
//! entry is a 64-byte block plus its key), with the same lookup results,
//! sorted iteration and serialization as the `Map` it replaces. The slice
//! header is 16 bytes instead of a `Vec`'s 24, which keeps `NodeData` (three
//! of these maps) in the 128-byte allocation class. Adding a new key
//! reallocates; these maps hold a handful of entries.
use serde_json::{Map, Value};

type JsonMap = Map<String, Value>;

#[derive(Clone, Debug, PartialEq)]
pub struct SmallMap<V = Value> {
    entries: Box<[(String, V)]>,
}

impl<V> Default for SmallMap<V> {
    fn default() -> Self {
        Self { entries: Box::default() }
    }
}

impl<V> SmallMap<V> {
    pub fn new() -> Self {
        Self::default()
    }

    fn position(&self, key: &str) -> Result<usize, usize> {
        self.entries.binary_search_by(|(existing, _)| existing.as_str().cmp(key))
    }

    /// Run `edit` on the entries as a `Vec`, then store them exactly sized.
    fn edit<R>(&mut self, edit: impl FnOnce(&mut Vec<(String, V)>) -> R) -> R {
        let mut entries = std::mem::take(&mut self.entries).into_vec();
        let result = edit(&mut entries);
        self.entries = entries.into_boxed_slice();
        result
    }

    pub fn get(&self, key: &str) -> Option<&V> {
        self.position(key).ok().map(|index| &self.entries[index].1)
    }

    pub fn get_mut(&mut self, key: &str) -> Option<&mut V> {
        self.position(key).ok().map(move |index| &mut self.entries[index].1)
    }

    pub fn contains_key(&self, key: &str) -> bool {
        self.position(key).is_ok()
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Same return value as `Map::insert`: the previous value, if any.
    pub fn insert(&mut self, key: String, value: V) -> Option<V> {
        match self.position(&key) {
            Ok(index) => Some(std::mem::replace(&mut self.entries[index].1, value)),
            Err(index) => {
                self.edit(|entries| {
                    entries.reserve_exact(1);
                    entries.insert(index, (key, value));
                });
                None
            }
        }
    }

    pub fn remove(&mut self, key: &str) -> Option<V> {
        let index = self.position(key).ok()?;
        Some(self.edit(|entries| entries.remove(index).1))
    }

    pub fn clear(&mut self) {
        self.entries = Box::default();
    }

    /// Entries in sorted key order, like the BTreeMap it replaces.
    pub fn iter(&self) -> impl Iterator<Item = (&String, &V)> + '_ {
        self.entries.iter().map(|(key, value)| (key, value))
    }

    pub fn keys(&self) -> impl Iterator<Item = &String> + '_ {
        self.entries.iter().map(|(key, _)| key)
    }

    pub fn values(&self) -> impl Iterator<Item = &V> + '_ {
        self.entries.iter().map(|(_, value)| value)
    }

    pub fn retain(&mut self, mut keep: impl FnMut(&String, &mut V) -> bool) {
        let mut entries = std::mem::take(&mut self.entries).into_vec();
        entries.retain_mut(|(key, value)| keep(key, value));
        self.entries = entries.into_boxed_slice();
    }

    pub fn extend(&mut self, entries: impl IntoIterator<Item = (String, V)>) {
        for (key, value) in entries {
            self.insert(key, value);
        }
    }

    /// Always equal to `len()`: the entries are stored exactly sized.
    pub fn capacity(&self) -> usize {
        self.entries.len()
    }

    /// Already exactly sized; kept for callers written against `Vec`.
    pub fn shrink_to_fit(&mut self) {}
}

impl SmallMap<Value> {
    /// The full `Map`, for APIs that need one.
    pub fn to_map(&self) -> JsonMap {
        self.entries.iter().cloned().collect()
    }
}

impl<V> FromIterator<(String, V)> for SmallMap<V> {
    fn from_iter<I: IntoIterator<Item = (String, V)>>(entries: I) -> Self {
        // Sort once (keeping the last value for a repeated key, like
        // repeated inserts) instead of reallocating per entry.
        let mut entries: Vec<(String, V)> = entries.into_iter().collect();
        entries.reverse();
        entries.sort_by(|left, right| left.0.cmp(&right.0));
        entries.dedup_by(|later, earlier| later.0 == earlier.0);
        Self { entries: entries.into_boxed_slice() }
    }
}

impl From<JsonMap> for SmallMap {
    fn from(map: JsonMap) -> Self {
        // A Map iterates in sorted key order already, without duplicates.
        Self { entries: map.into_iter().collect() }
    }
}

impl<V> std::ops::Index<&str> for SmallMap<V> {
    type Output = V;
    /// Panics on a missing key, like `serde_json::Map`.
    fn index(&self, key: &str) -> &V {
        self.get(key).expect("no entry found for key")
    }
}

impl<'a, V> IntoIterator for &'a SmallMap<V> {
    type Item = (&'a String, &'a V);
    type IntoIter = std::iter::Map<std::slice::Iter<'a, (String, V)>, fn(&'a (String, V)) -> (&'a String, &'a V)>;
    fn into_iter(self) -> Self::IntoIter {
        self.entries.iter().map(|(key, value)| (key, value))
    }
}

impl<V: serde::Serialize> serde::Serialize for SmallMap<V> {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeMap;
        let mut map = serializer.serialize_map(Some(self.entries.len()))?;
        for (key, value) in self.entries.iter() {
            map.serialize_entry(key, value)?;
        }
        map.end()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn same(small: &SmallMap, map: &JsonMap) {
        assert_eq!(small.to_map(), *map);
        assert_eq!(small.len(), map.len());
        assert_eq!(small.is_empty(), map.is_empty());
        assert_eq!(small.keys().collect::<Vec<_>>(), map.keys().collect::<Vec<_>>());
        assert_eq!(serde_json::to_value(small).unwrap(), Value::Object(map.clone()));
        for key in ["Parent", "Name", "Transparency", "CFrame", "Missing", ""] {
            assert_eq!(small.get(key), map.get(key), "{key}");
            assert_eq!(small.contains_key(key), map.contains_key(key), "{key}");
        }
    }

    #[test]
    fn behaves_like_a_json_map() {
        let mut small = SmallMap::new();
        let mut map = JsonMap::new();
        same(&small, &map);
        for (key, value) in [
            ("Transparency", json!(0.5)),
            ("Name", json!("A")),
            ("Parent", json!({"$ref": "x"})),
            ("CFrame", json!(1)),
            ("Name", json!("B")),
        ] {
            assert_eq!(small.insert(key.into(), value.clone()), map.insert(key.into(), value));
            same(&small, &map);
        }
        assert_eq!(small.remove("Name"), map.remove("Name"));
        assert_eq!(small.remove("Name"), map.remove("Name"));
        same(&small, &map);
        *small.get_mut("CFrame").unwrap() = json!(2);
        *map.get_mut("CFrame").unwrap() = json!(2);
        same(&small, &map);
        small.retain(|key, _| key != "Parent");
        map.retain(|key, _| key != "Parent");
        same(&small, &map);
        small.extend([("Z".to_owned(), json!(1)), ("A".to_owned(), json!(2))]);
        map.extend([("Z".to_owned(), json!(1)), ("A".to_owned(), json!(2))]);
        same(&small, &map);
        assert_eq!(SmallMap::from(map.clone()), small);
        small.clear();
        map.clear();
        same(&small, &map);
    }

    #[test]
    fn storage_is_exactly_sized_and_the_header_is_two_words() {
        assert_eq!(std::mem::size_of::<SmallMap>(), 16);
        assert_eq!(std::mem::size_of::<SmallMap<u64>>(), 16);
        let mut small = SmallMap::new();
        for index in 0..5 {
            small.insert(format!("k{index}"), json!(index));
            assert_eq!(small.capacity(), index + 1);
        }
        small.insert("k0".into(), json!(9));
        small.remove("k3");
        assert_eq!(small.capacity(), 4);
    }

    #[test]
    fn collecting_keeps_the_last_value_for_a_repeated_key() {
        let collected: SmallMap<u64> =
            [("b".to_owned(), 1), ("a".to_owned(), 2), ("b".to_owned(), 3)].into_iter().collect();
        let mut inserted = SmallMap::new();
        for (key, value) in [("b", 1), ("a", 2), ("b", 3)] {
            inserted.insert(key.to_owned(), value);
        }
        assert_eq!(collected, inserted);
        assert_eq!(collected.get("b"), Some(&3));
    }

    #[test]
    fn revision_maps_insert_replace_and_remove_like_a_hash_map() {
        let mut small: SmallMap<u64> = [("b".to_owned(), 2), ("a".to_owned(), 1)].into_iter().collect();
        let mut hash: std::collections::HashMap<String, u64> = [("b".to_owned(), 2), ("a".to_owned(), 1)].into_iter().collect();
        assert_eq!(small.insert("a".into(), 5), hash.insert("a".into(), 5));
        assert_eq!(small.remove("b"), hash.remove("b"));
        assert_eq!(small.get("a"), hash.get("a"));
        assert_eq!(small.len(), hash.len());
        assert_eq!(small.keys().collect::<Vec<_>>(), ["a"]);
    }
}
