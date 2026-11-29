//! Per-session code preparation on the VM owner thread. No historical payloads.
use crate::{
    bytecode_format,
    engine_world_view::SharedProjectedWorldView,
    program_check::{unpack_container, PublicTrust},
};
use serde::Serialize;
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeSet, HashMap},
    io,
    path::Path,
};
const MAX_CODE: usize = crate::bytecode_format::MAX_BYTES;
const MAX_CATALOG: usize = 16 * 1024 * 1024;

struct ByteCount(usize);

impl io::Write for ByteCount {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0 += buf.len();
        Ok(buf.len())
    }

    fn write_all(&mut self, buf: &[u8]) -> io::Result<()> {
        self.0 += buf.len();
        Ok(())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

fn json_byte_len(v: &Value) -> usize {
    let mut counter = ByteCount(0);
    serde_json::to_writer(&mut counter, v).expect("Value serialization to ByteCount is infallible");
    counter.0
}

struct HashWriter(Sha256);

impl io::Write for HashWriter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0.update(buf);
        Ok(buf.len())
    }

    fn write_all(&mut self, buf: &[u8]) -> io::Result<()> {
        self.0.update(buf);
        Ok(())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

fn json_sha256<T: Serialize>(value: &T) -> Result<[u8; 32], serde_json::Error> {
    let mut writer = HashWriter(Sha256::new());
    serde_json::to_writer(&mut writer, value)?;
    Ok(writer.0.finalize().into())
}

fn hash(b: &[u8]) -> String {
    hex(&Sha256::digest(b))
}

fn hex(b: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(b.len() * 2);
    for &byte in b {
        out.push(HEX[(byte >> 4) as usize] as char);
        out.push(HEX[(byte & 0x0f) as usize] as char);
    }
    out
}
fn bytes(v: &Value) -> Option<Vec<u8>> {
    let h = v.get("$bytes_hex")?.as_str()?;
    if h.len() > MAX_CODE * 2 || h.len() % 2 != 0 {
        return None;
    }
    h.as_bytes()
        .chunks_exact(2)
        .map(|p| Some(((p[0] as char).to_digit(16)? * 16 + (p[1] as char).to_digit(16)?) as u8))
        .collect()
}
fn candidates(v: &Value, out: &mut Vec<Vec<u8>>, depth: usize) {
    if depth > 3 || out.len() >= 8 {
        return;
    }
    if let Some(b) = bytes(v) {
        if !b.is_empty() {
            out.push(b);
        }
        return;
    }
    if let Some(a) = v.as_array() {
        let blocks: Vec<_> = a
            .iter()
            .filter_map(bytes)
            .filter(|b| !b.is_empty())
            .collect();
        if blocks.len() == 2 && blocks.iter().map(Vec::len).sum::<usize>() <= MAX_CODE {
            out.push(blocks.concat());
        }
        for item in a {
            candidates(item, out, depth + 1);
        }
    }
}
fn prepared(
    original: &[u8],
    raw: &[u8],
    field: &str,
    trust: Option<&PublicTrust>,
    small: bool,
) -> Result<Value, String> {
    let short = small && original.len() < 256;
    if !short {
        trust
            .ok_or("public_trust_unavailable")?
            .verify(original)
            .map_err(|e| e.to_string())?;
    }
    let normalized = bytecode_format::normalize(original, Some(203)).map_err(|e| e.to_string())?;
    let m = &normalized.metadata;
    if short
        && (!(m["bytecode_version"] == 13 || m["bytecode_version"] == 14)
            || m["type_version"] != 3
            || m["trailer_bytes"] != 0
            || m["prototype_extension_bytes"] != 0
            || normalized.bytes.len() != original.len())
    {
        return Err("invalid_short_script_bytecode".into());
    }
    let original_hash = hash(original);
    let input_hash = if std::ptr::eq(raw.as_ptr(), original.as_ptr()) && raw.len() == original.len()
    {
        original_hash.clone()
    } else {
        hash(raw)
    };
    let normalized_hash = hash(&normalized.bytes);
    let mut entry = json!({
        "signature_verified": !short,
        "provenance": if short { "session_small_bytecode" } else { "verified_bytecode" },
        "origin": field,
        "input_field": field,
        "bytecode_version": m["bytecode_version"],
        "type_version": m["type_version"]
    });
    entry["bytecode_hex"] = Value::String(hex(&normalized.bytes));
    entry["original_bytecode_hex"] = Value::String(hex(original));
    entry["input_sha256"] = Value::String(input_hash);
    entry["original_sha256"] = Value::String(original_hash.clone());
    entry["normalized_sha256"] = Value::String(normalized_hash);
    entry["digest"] = Value::String(original_hash);
    if short {
        entry["admission"] = json!("pinned_session_rsb_luau13_14_no_trailer_under_256");
    }
    Ok(entry)
}
fn prepare(props: &Value, trust: Option<&PublicTrust>, allow_small: bool) -> Value {
    let source = &props["Source"];
    let text = if let Some(s) = source.as_str() {
        if s.len() > MAX_CODE {
            return json!({"reason":"source_size_limit"});
        }
        Some(s.to_owned())
    } else {
        bytes(source).and_then(|v| {
            let s = String::from_utf8(v).ok()?;
            s.chars()
                .all(|c| c >= ' ' || matches!(c, '\n' | '\r' | '\t'))
                .then_some(s)
        })
    };
    if let Some(s) = text {
        if s.len() > MAX_CODE {
            return json!({"reason":"source_size_limit"});
        }
        let source_hash = hash(s.as_bytes());
        let mut entry = json!({
            "provenance": "source",
            "origin": "Source",
            "input_field": "Source",
        });
        entry["source"] = Value::String(s);
        entry["input_sha256"] = Value::String(source_hash.clone());
        entry["source_sha256"] = Value::String(source_hash);
        return entry;
    }
    let mut failure = json!({"reason":"code_unavailable"});
    let mut count = 0;
    for field in ["Source", "Bytecode", "ScriptBytecode"] {
        let mut list = Vec::new();
        candidates(&props[field], &mut list, 0);
        for raw in list {
            if count >= 8 {
                break;
            }
            count += 1;
            if let Ok(unpacked) = unpack_container(&raw) {
                if let Ok(v) = prepared(&unpacked, &raw, field, trust, allow_small) {
                    return v;
                }
            }
            match prepared(&raw, &raw, field, trust, false) {
                Ok(v) => return v,
                Err(e) => failure = json!({"reason":e,"origin":field,"input_sha256":hash(&raw)}),
            }
        }
    }
    failure
}

pub(crate) struct Catalog {
    trust: Option<PublicTrust>,
    allow_small: bool,
    entries: Map<String, Value>,
    digests: HashMap<String, [u8; 32]>,
    bytes: usize,
    preparations: u64,
}
impl Catalog {
    pub fn new(root: &Path, allow_small: bool) -> Self {
        Self {
            trust: PublicTrust::from_files(
                &root.join("inputs/bytecode-signature-v1-public.bin"),
                &root.join("inputs/bytecode-signature-v1-public.json"),
            )
            .ok(),
            allow_small,
            entries: Map::new(),
            digests: HashMap::new(),
            bytes: 0,
            preparations: 0,
        }
    }
    // Only the current frame's raw nodes are read. No WorldView survives this call.
    pub fn update(
        &mut self,
        view: &SharedProjectedWorldView,
        header: &Value,
        initial: bool,
    ) -> Result<Option<Value>, String> {
        let mut ids = BTreeSet::new();
        if initial {
            view.for_each_node(|n| {
                if matches!(n.class_name(), "Script" | "LocalScript" | "ModuleScript") {
                    ids.insert(n.id().to_owned());
                }
            });
        } else if let Some(actions) = header["actions"].as_array() {
            for a in actions {
                let id = a["id"].as_str().or_else(|| a["node"]["id"].as_str());
                if let Some(id) = id {
                    if !ids.contains(id)
                        && (matches!(a["kind"].as_str(), Some("create" | "remove"))
                            || ["Source", "Bytecode", "ScriptBytecode", "Name"]
                                .iter()
                                .any(|f| a["fields"].get(*f).is_some()))
                        && (self.entries.contains_key(id)
                            || view.lookup_node(id).is_some_and(|n| {
                                matches!(n.class_name(), "Script" | "LocalScript" | "ModuleScript")
                            }))
                    {
                        ids.insert(id.to_owned());
                    }
                }
            }
        }
        let mut changed = initial;
        let mut removed = 0usize;
        for id in ids {
            let node = view
                .lookup_node(&id)
                .filter(|n| matches!(n.class_name(), "Script" | "LocalScript" | "ModuleScript"));
            let Some(node) = node else {
                if let Some(v) = self.entries.remove(&id) {
                    self.bytes -= json_byte_len(&v);
                    self.digests.remove(&id);
                    removed += 1;
                    changed = true;
                }
                continue;
            };
            let raw = node.raw();
            let mut props_map = Map::new();
            for field in ["Source", "Bytecode", "ScriptBytecode"] {
                props_map.insert(field.into(), raw.property(field).unwrap_or(Value::Null));
            }
            let props = Value::Object(props_map);
            let digest = json_sha256(&(raw.created_sequence(), &props, node.name().ok()))
                .map_err(|e| e.to_string())?;
            if self.digests.get(&id) == Some(&digest) {
                continue;
            }
            if !self.entries.contains_key(&id) && self.entries.len() >= 16384 {
                return Err("script catalog exceeds 16384 entries".into());
            }
            let mut entry = prepare(&props, self.trust.as_ref(), self.allow_small);
            self.preparations += 1;
            entry["class_name"] = json!(node.class_name());
            let old = self
                .entries
                .remove(&id)
                .map_or(0, |v| json_byte_len(&v));
            self.bytes -= old;
            let mut size = json_byte_len(&entry);
            if self.bytes + size > MAX_CATALOG - 16384 * 64 {
                entry = json!({"reason":"catalog_size_limit","class_name":node.class_name()});
                size = json_byte_len(&entry);
            }
            self.bytes += size;
            self.entries.insert(id.clone(), entry);
            self.digests.insert(id, digest);
            changed = true;
        }
        if removed > 0 {
            if self.entries.is_empty() {
                self.entries = Map::new();
                self.digests = HashMap::new();
            } else if self.digests.capacity() > 64
                && self.digests.capacity() > self.digests.len().saturating_mul(4)
            {
                self.digests
                    .shrink_to(self.digests.len().saturating_mul(2).max(32));
            }
        }
        Ok(changed.then(|| Value::Object(self.entries.clone())))
    }
    pub fn report(&self) -> Value {
        let mut reasons = Map::new();
        let mut admitted = 0;
        for e in self.entries.values() {
            if let Some(r) = e["reason"].as_str() {
                let n = reasons.get(r).and_then(Value::as_u64).unwrap_or(0);
                reasons.insert(r.into(), json!(n + 1));
            } else {
                admitted += 1;
            }
        }
        json!({"entries":self.entries.len(),"admitted":admitted,"bytes":self.bytes,"preparations":self.preparations,"blocked":reasons})
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn catalog_plain_source_and_binary_text_are_bounded() {
        for v in [json!("return 42"), json!({"$bytes_hex":hex(b"return 42")})] {
            assert_eq!(
                prepare(&json!({"Source":v}), None, false)["source"],
                "return 42"
            );
        }
        assert_eq!(
            prepare(&json!({"Source":"x".repeat(MAX_CODE+1)}), None, false)["reason"],
            "source_size_limit"
        );
    }
    #[test]
    fn catalog_untrusted_bytes_never_get_an_admission_label() {
        let e = prepare(
            &json!({"Source":[{"$bytes_hex":"0e0300"},{"$bytes_hex":"0000"}]}),
            None,
            true,
        );
        assert!(e.get("bytecode_hex").is_none());
        assert!(e.get("signature_verified").is_none());
    }
    #[test]
    fn streaming_json_byte_len_and_sha256_match_serialized_vec() {
        for sample in [
            json!({}),
            json!([1, {"Source": "print('hi\n')", "Bytecode": null, "ScriptBytecode": null}, "Main"]),
            json!({"unicode": "αβγ\u{1f680}", "nested": [true, false, -42.5, "escaped\"\\/\t"]}),
        ] {
            let encoded = serde_json::to_vec(&sample).unwrap();
            assert_eq!(json_byte_len(&sample), encoded.len());
            let streamed = json_sha256(&sample).unwrap();
            assert_eq!(hex(&streamed), hash(&encoded));
        }
    }
}

#[cfg(test)]
mod integration_tests {
    use super::*;
    use crate::{engine_world_projection::ProjectionContext, engine_world_view::SharedWorldView};
    use rove_client_core::{schema::Schema, world::WorldStore};
    fn view(store: &WorldStore) -> SharedProjectedWorldView {
        let schema = Schema {
            version: 3,
            flags: 0,
            enums: vec![],
            classes: vec![],
            properties: vec![],
            events: vec![],
            strings: vec![],
            names: vec![],
            lr_types: vec![],
            parent_property_id: 0,
            decoded_bytes: 0,
        };
        SharedWorldView::projected(
            store.view(),
            ProjectionContext::new(&schema, HashMap::new()).unwrap(),
        )
    }
    #[test]
    fn catalog_current_receipts_update_remove_and_cache_without_retaining_world() {
        let mut store=WorldStore::from_snapshot(&json!({"version":1,"nodes":[{"id":"m","class_name":"ModuleScript","properties":{"Source":"return 42"}}]})).unwrap();
        let mut catalog = Catalog::new(Path::new("/nonexistent"), false);
        let first = catalog
            .update(&view(&store), &json!({}), true)
            .unwrap()
            .unwrap();
        assert_eq!(first["m"]["source"], "return 42");
        let unrelated = json!({"version":1,"delta":true,"sequence":1,"actions":[{"kind":"set","sequence":1,"id":"m","fields":{"Name":"Renamed"}}]});
        store.apply_delta(&unrelated).unwrap();
        catalog.update(&view(&store), &unrelated, false).unwrap();
        let count = catalog.preparations;
        assert!(catalog
            .update(&view(&store), &unrelated, false)
            .unwrap()
            .is_none());
        assert_eq!(catalog.preparations, count);
        let change = json!({"version":1,"delta":true,"sequence":2,"actions":[{"kind":"set","sequence":2,"id":"m","fields":{"Source":"return 99"}}]});
        store.apply_delta(&change).unwrap();
        assert_eq!(
            catalog
                .update(&view(&store), &change, false)
                .unwrap()
                .unwrap()["m"]["source"],
            "return 99"
        );
        let remove = json!({"version":1,"delta":true,"sequence":3,"actions":[{"kind":"remove","sequence":3,"id":"m"}]});
        store.apply_delta(&remove).unwrap();
        assert_eq!(
            catalog.update(&view(&store), &remove, false).unwrap(),
            Some(json!({}))
        );
        assert_eq!(catalog.bytes, 0);
        assert_eq!(catalog.digests.capacity(), 0);
    }
    #[test]
    fn mass_script_despawn_shrinks_digest_map_capacity_and_ignores_non_script_churn() {
        let nodes: Vec<_> = (0..256)
            .map(|i| json!({"id":format!("s{i}"),"class_name":"ModuleScript","name":format!("S{i}"),"properties":{"Source":format!("return {i}")}}))
            .collect();
        let mut store = WorldStore::from_snapshot(&json!({"version":1,"nodes":nodes})).unwrap();
        let mut catalog = Catalog::new(Path::new("/nonexistent"), false);
        catalog.update(&view(&store), &json!({}), true).unwrap();
        assert_eq!(catalog.entries.len(), 256);
        let peak_cap = catalog.digests.capacity();
        assert!(peak_cap >= 256);

        let mut seq = 0u64;
        let remove_actions: Vec<_> = (8..256)
            .map(|i| {
                seq += 1;
                json!({"kind":"remove","sequence":seq,"id":format!("s{i}")})
            })
            .collect();
        let remove_delta = json!({"version":1,"delta":true,"sequence":seq,"actions":remove_actions});
        store.apply_delta(&remove_delta).unwrap();
        catalog.update(&view(&store), &remove_delta, false).unwrap();
        assert_eq!(catalog.entries.len(), 8);
        assert!(
            catalog.digests.capacity() < peak_cap / 2,
            "expected digest capacity to shrink from {peak_cap}, got {}",
            catalog.digests.capacity()
        );

        let part_delta = json!({"version":1,"delta":true,"sequence":seq + 1,"actions":[
            {"kind":"create","sequence":seq + 1,"node":{"id":"p1","class_name":"Part","name":"Part","properties":{}}}
        ]});
        store.apply_delta(&part_delta).unwrap();
        let non_script_remove = json!({"version":1,"delta":true,"sequence":seq + 2,"actions":[
            {"kind":"remove","sequence":seq + 2,"id":"p1"}
        ]});
        store.apply_delta(&non_script_remove).unwrap();
        assert!(catalog.update(&view(&store), &part_delta, false).unwrap().is_none());
        assert!(catalog.update(&view(&store), &non_script_remove, false).unwrap().is_none());
    }
    #[test]
    fn catalog_admitted_source_runs_in_official_vm() {
        let store=WorldStore::from_snapshot(&json!({"version":1,"nodes":[{"id":"m","class_name":"ModuleScript","name":"Probe","parent":"workspace","properties":{"Source":"return {answer=42}"}},{"id":"workspace","class_name":"Workspace","name":"Workspace","properties":{}}]})).unwrap();
        let mut catalog = Catalog::new(Path::new("/nonexistent"), false);
        let mut snapshot = store.to_snapshot();
        snapshot["services"] = json!({"Workspace":"workspace"});
        snapshot["script_sources"] = catalog
            .update(&view(&store), &json!({}), true)
            .unwrap()
            .unwrap();
        let mut vm = crate::runtime_owner::Runtime::new(snapshot, 32).unwrap();
        let result = vm
            .execute_control("return require(workspace.Probe).answer".into(), 2000)
            .unwrap();
        crate::runtime_owner::successful(&result).unwrap();
        assert_eq!(result["values"][0].as_f64(), Some(42.0), "{result}");
    }
}
