//! AttributesReplicate snapshots, shared by the canonical store and VM adapter.
//! A bad explicit blob invalidates the map; it is never a known empty map.
use crate::{replication::read_attribute_value, wire::{Reader, WireError}};
use serde_json::{Map, Value};
use std::borrow::Cow;

fn hex_nibble(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

fn decode(value: &Value) -> Result<Map<String, Value>, WireError> {
    let bytes: Cow<'_, [u8]> = if let Some(text) = value.as_str() {
        if text.len() > 1024 * 1024 { return Err(WireError::new("Attribute blob exceeds limit")); }
        Cow::Borrowed(text.as_bytes())
    } else {
        let text = value.get("$bytes_hex").and_then(Value::as_str)
            .filter(|s| s.len() <= 2 * 1024 * 1024 && s.len() % 2 == 0)
            .ok_or_else(|| WireError::new("Invalid attribute blob"))?;
        let mut decoded = Vec::with_capacity(text.len() / 2);
        for c in text.as_bytes().chunks_exact(2) {
            let (Some(a), Some(b)) = (hex_nibble(c[0]), hex_nibble(c[1])) else {
                return Err(WireError::new("Invalid attribute hex"));
            };
            decoded.push((a << 4) | b);
        }
        Cow::Owned(decoded)
    };
    if bytes.is_empty() { return Ok(Map::new()); }
    let mut reader = Reader::new(&bytes);
    let count = reader.u32()?;
    if count > 1024 { return Err(WireError::new("Attribute count exceeds limit")); }
    let mut result = Map::with_capacity(count as usize);
    for _ in 0..count {
        let len = reader.u32()? as usize;
        if !(1..=100).contains(&len) { return Err(WireError::new("Invalid attribute name")); }
        let name = std::str::from_utf8(reader.take(len)?)
            .map_err(|_| WireError::new("Invalid attribute name"))?;
        if name.contains('\0') || result.contains_key(name) {
            return Err(WireError::new("Invalid attribute name"));
        }
        result.insert(name.to_owned(), read_attribute_value(&mut reader)?);
    }
    reader.finish()?;
    Ok(result)
}

pub(crate) fn snapshot(blob: &Value) -> Map<String, Value> {
    let mut map = Map::with_capacity(2);
    match decode(blob) {
        Ok(values) => {
            map.insert("attributes".to_owned(), Value::Object(values));
            map.insert("attributes_known".to_owned(), Value::Bool(true));
        }
        Err(_) => {
            map.insert("attributes".to_owned(), Value::Object(Map::new()));
            map.insert("attributes_known".to_owned(), Value::Bool(false));
        }
    }
    map
}

pub(crate) fn creation(blob: Option<&Value>, fresh_complete: bool) -> Map<String, Value> {
    if let Some(blob) = blob { return snapshot(blob); }
    if fresh_complete {
        let mut map = Map::with_capacity(3);
        map.insert("attributes".to_owned(), Value::Object(Map::new()));
        map.insert("attributes_known".to_owned(), Value::Bool(true));
        map.insert(
            "attributes_origin".to_owned(),
            Value::String("constructor_default".to_owned()),
        );
        return map;
    }
    Map::new()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::world::WorldStore;
    use serde_json::json;
    fn blob(bytes: &[u8]) -> Value {
        json!({"$bytes_hex":bytes.iter().map(|b| format!("{b:02x}")).collect::<String>()})
    }
    #[test]
    fn fixed_length_strings_and_binary_values_match_python_layout() {
        // Two named values: a UTF-8 string and a binary string.
        let raw = [2,0,0,0, 1,0,0,0,b'a', 2,3,0,0,0,b'h',b'e',b'y',
                   1,0,0,0,b'b', 2,2,0,0,0,255,0];
        let map = snapshot(&blob(&raw));
        assert_eq!(map["attributes_known"], true);
        assert_eq!(map["attributes"], json!({"a":"hey","b":{"$bytes_hex":"ff00"}}));
        for raw in [&raw[..raw.len()-1], &[1,0,0,0,1,0,0,0,b'x',255][..], &[0,0,0,0,1][..]] {
            assert_eq!(snapshot(&blob(raw))["attributes_known"], false);
        }
        assert!(creation(None, false).is_empty());
        assert_eq!(
            Value::Object(creation(None, true)),
            json!({"attributes":{},"attributes_known":true,"attributes_origin":"constructor_default"})
        );
        assert_eq!(creation(Some(&Value::Null), true)["attributes_known"], false);
        // Borrowed string blobs decode losslessly without hex wrapping.
        let empty_str = Value::String(String::new());
        assert_eq!(
            Value::Object(snapshot(&empty_str)),
            json!({"attributes":{},"attributes_known":true})
        );
        let inline_raw = [1,0,0,0, 2,0,0,0,b'h',b'i', 2,2,0,0,0,b'o',b'k'];
        let inline_str = Value::String(std::str::from_utf8(&inline_raw).unwrap().to_owned());
        assert_eq!(
            Value::Object(snapshot(&inline_str)),
            json!({"attributes":{"hi":"ok"},"attributes_known":true})
        );
        // Uppercase hex is accepted identically.
        assert_eq!(
            Value::Object(snapshot(&json!({"$bytes_hex":"0100000001000000780202000000FF0A"}))),
            json!({"attributes":{"x":{"$bytes_hex":"ff0a"}},"attributes_known":true})
        );
    }
    #[test]
    fn canonical_creation_updates_and_bad_blobs_preserve_knowledge() {
        let mut store = WorldStore::from_snapshot(&json!({"version":1,"sequence":0,"nodes":[]})).unwrap();
        let create = |sequence| json!({"sequence":sequence,"kind":"create","id":"p","node":{
            "id":"p","class_name":"LocalScript","received_creation_complete":true,"properties":{}}});
        let apply = |store: &mut WorldStore, action: Value| {
            store.apply_delta(&json!({"version":1,"delta":true,"sequence":action["sequence"],"actions":[action]})).unwrap();
        };
        apply(&mut store, create(1));
        let before = store.view();
        assert_eq!(before.read_only_node("p").unwrap().record_field("attributes_known"),Some(json!(true)));
        apply(&mut store, json!({"sequence":2,"kind":"attribute","id":"p","attribute_update":{"name":"x","known":true,"value":4}}));
        assert_eq!(store.view().read_only_node("p").unwrap().metadata_field("attributes","x"),Some(json!(4)));
        apply(&mut store, json!({"sequence":3,"kind":"set","id":"p","fields":{"AttributesReplicate":blob(&[255])}}));
        let bad = store.view().read_only_node("p").unwrap();
        assert_eq!(bad.record_field("attributes_known"),Some(json!(false)));
        assert!(bad.metadata_field("attributes","x").is_none());
        apply(&mut store, json!({"sequence":4,"kind":"set","id":"p","fields":{"AttributesReplicate":blob(&[])}}));
        assert_eq!(store.view().read_only_node("p").unwrap().record_field("attributes_known"),Some(json!(true)));
        // A repeated create does not prove the instance was freshly constructed.
        apply(&mut store, create(5));
        assert_eq!(store.view().read_only_node("p").unwrap().record_field("attributes_known"),None);
        assert_eq!(before.read_only_node("p").unwrap().record_field("attributes_known"),Some(json!(true)));
    }
}
