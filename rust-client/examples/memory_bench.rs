//! Memory benchmark for the live-session path, without a live server.
//!
//! Loads a world snapshot into the received-world store, projects it into the
//! Rust host exactly like `rove replay-stream` does (shared view + compacted
//! startup snapshot), runs a script, and prints process RSS after each stage.
//!
//! cargo run --release --example memory_bench -- (WORLD.json | PART_COUNT) SCRIPT.luau
//! ROVE_BENCH_DOCUMENT=1 measures the old whole-document startup path.
use headless_luau::engine_world_projection::ProjectionContext;
use headless_luau::engine_world_view::SharedWorldView;
use headless_luau::live_runtime::compact_snapshot;
use headless_luau::runtime_owner::Runtime as Driver;
use rove_client_core::{memory::current_process_rss_bytes, schema::Schema, world::WorldStore};
use serde_json::{json, Value};
use std::{collections::HashMap, sync::Arc};

fn rss(stage: &str, report: &mut Vec<(String, u64)>) {
    let bytes = current_process_rss_bytes().unwrap_or(0);
    report.push((stage.to_owned(), bytes));
}

fn synthesize(parts: usize) -> Result<(WorldStore, serde_json::Map<String, Value>, usize), String> {
    let header = json!({"version":1,"services":{"Workspace":"workspace"},
        "class_parents":{"Part":"BasePart","MeshPart":"BasePart","BasePart":"PVInstance","PVInstance":"Instance",
            "Folder":"Instance","Workspace":"WorldRoot","WorldRoot":"Model","Model":"PVInstance"}});
    let mut store = WorldStore::from_snapshot(&json!({"version":1,"sequence":0,"nodes":[
        {"id":"workspace","class_name":"Workspace","name":"Workspace","properties":{"Gravity":196.2}}]}))?;
    let materials = ["Plastic", "SmoothPlastic", "Wood", "Concrete", "Metal", "Grass"];
    // ROVE_BENCH_BARE=1 leaves part properties out, separating per-node cost from payload.
    let bare = std::env::var_os("ROVE_BENCH_BARE").is_some();
    let mut sequence = 0;
    let mut created = 1;
    let mut seed = 7_u64;
    let mut random = move |scale: f64| {
        seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
        (seed >> 11) as f64 / (1u64 << 53) as f64 * scale
    };
    for folder in 0..parts.div_ceil(100) {
        sequence += 1;
        let mut actions = vec![json!({"kind":"create","sequence":sequence,"node":{
            "id":format!("folder-{folder}"),"class_name":"Folder","name":format!("Block{folder}"),
            "parent":"workspace","properties":{}}})];
        for index in 0..100.min(parts - folder * 100) {
            let (x, y, z) = (random(4000.) - 2000., random(200.), random(4000.) - 2000.);
            sequence += 1;
            actions.push(json!({"kind":"create","sequence":sequence,"node":{
                "id":format!("p{folder}-{index}"),"class_name":if index % 4 == 0 {"MeshPart"} else {"Part"},
                "name":if index % 3 == 0 {format!("Wall{index}")} else {"Part".into()},
                "parent":format!("folder-{folder}"),"properties":{
                    "Anchored":true,"CanCollide":index % 5 != 0,"Transparency":if index % 7 == 0 {0.5} else {0.},
                    "Size":{"$vector3":[4,1,2]},"Position":{"$vector3":[x,y,z]},
                    "CFrame":{"$cframe":{"position":[x,y,z],"rotation":[1,0,0,0,1,0,0,0,1]}},
                    "Color":{"$color3":[0.6,0.6,0.6]},"Material":materials[index % 6]}}}));
        }
        if bare {
            for action in &mut actions[1..] {
                action["node"]["properties"] = json!({});
            }
        }
        // ROVE_BENCH_FOLDERS=1 makes every leaf a Folder, isolating part-only indexes.
        if std::env::var_os("ROVE_BENCH_FOLDERS").is_some() {
            for action in &mut actions[1..] {
                action["node"]["class_name"] = json!("Folder");
                action["node"]["properties"] = json!({});
            }
        }
        created += actions.len();
        store.apply_delta(&json!({"version":1,"delta":true,"sequence":sequence,"actions":actions}))?;
    }
    Ok((store, header.as_object().unwrap().clone(), created))
}

fn main() -> Result<(), String> {
    let args: Vec<String> = std::env::args().collect();
    let [_, world, script] = args.as_slice() else {
        return Err("usage: memory_bench (WORLD.json | PART_COUNT) SCRIPT.luau".into());
    };
    let mut report = Vec::new();
    rss("start", &mut report);
    // WORLD is a snapshot file, or a part count to synthesize. Synthesized
    // worlds arrive as batched create deltas, like live reception, so the
    // benchmark itself never holds the whole world as one JSON document.
    let (store, header, nodes) = if let Ok(parts) = world.parse::<usize>() {
        synthesize(parts)?
    } else {
        let snapshot: Value = serde_json::from_slice(&std::fs::read(world).map_err(|e| e.to_string())?)
            .map_err(|e| e.to_string())?;
        let nodes = snapshot["nodes"].as_array().map_or(0, Vec::len);
        rss("json parsed", &mut report);
        let store = WorldStore::from_snapshot(&snapshot)?;
        let header: serde_json::Map<String, Value> = snapshot.as_object().unwrap().iter()
            .filter(|(key, _)| key.as_str() != "nodes").map(|(k, v)| (k.clone(), v.clone())).collect();
        (store, header, nodes)
    };
    rss("received store", &mut report);
    let schema = Schema { version: 3, flags: 0, enums: vec![], classes: vec![], properties: vec![], events: vec![],
        strings: vec![], names: vec![], lr_types: vec![], parent_property_id: 0, decoded_bytes: 0 };
    let context = ProjectionContext::new(&schema, HashMap::new())?;
    let view = SharedWorldView::projected(store.view(), context);
    let mut startup = if std::env::var_os("ROVE_BENCH_DOCUMENT").is_some() {
        store.to_snapshot()
    } else {
        let metadata = rove_client_core::runtime_snapshot::RuntimeSnapshotMetadata::default();
        headless_luau::live_runtime::shared_startup_snapshot(&schema, &store.view(), &metadata)?
    };
    for key in ["services", "class_parents"] {
        if let Some(value) = header.get(key) { startup[key] = value.clone(); }
    }
    compact_snapshot(&mut startup, &view)?;
    rss("startup snapshot", &mut report);
    // ROVE_BENCH_WORLD_ONLY=1 also measures the host World alone, before VM init.
    if std::env::var_os("ROVE_BENCH_WORLD_ONLY").is_some() {
        let world = headless_luau::rust_host::world::World::from_snapshot(&startup, Some(&view))?;
        rss("host world only", &mut report);
        eprintln!("materialized after World::from_snapshot: {}", world.nodes.materialized_count());
        drop(world);
        rss("host world dropped", &mut report);
    }
    let animation = Arc::new(headless_luau::animation_assets::AnimationAssetBackend::local(None));
    let mut vm = Driver::with_services(startup, 256, None, animation, Some(&view))?;
    rss("host initialised", &mut report);
    let source = std::fs::read_to_string(script).map_err(|e| e.to_string())?;
    let mut command = json!({"op":"execute","timeout_ms":2000});
    command["source"] = Value::String(source);
    // ROVE_BENCH_REPEAT=N runs the script N times (each run pumps frames).
    let repeat = std::env::var("ROVE_BENCH_REPEAT").ok().and_then(|v| v.parse().ok()).unwrap_or(1usize);
    for _ in 1..repeat {
        vm.call_with_shared_world(command.clone(), &view)?;
    }
    let result = vm.call_with_shared_world(command, &view)?;
    rss("script finished", &mut report);
    let mut out = json!({"nodes": nodes, "ok": result["ok"], "values": result["values"], "stages": {}});
    let base = report[0].1;
    for (stage, bytes) in &report {
        out["stages"][stage] = json!({"rss_mib": (*bytes as f64 / 1048576.0 * 10.0).round() / 10.0,
            "per_node_bytes": if nodes > 0 { (bytes.saturating_sub(base)) / nodes as u64 } else { 0 }});
    }
    println!("{}", serde_json::to_string_pretty(&out).unwrap());
    if result["ok"] != json!(true) {
        eprintln!("{result}");
    }
    Ok(())
}
