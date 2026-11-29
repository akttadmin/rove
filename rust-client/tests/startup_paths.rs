//! The VM can start from compact per-node headers plus a projected view, or
//! from the projected view alone (an empty `nodes` array). Both must expose
//! the same world to scripts.
use headless_luau::{
    engine_world_projection::ProjectionContext,
    engine_world_view::SharedWorldView,
    live_runtime::{compact_snapshot, shared_startup_snapshot},
    runtime_owner::Runtime,
};
use rove_client_core::{
    runtime_delta::RuntimeDeltaNormalizer,
    runtime_snapshot::{build_runtime_snapshot_from_view, RuntimeSnapshotMetadata},
    schema::{ClassDesc, Schema},
    world::WorldStore,
};
use serde_json::{json, Value};

fn schema() -> Schema {
    let classes = ["Workspace", "Players", "RunService", "Player", "Model", "Humanoid", "Part", "Folder", "DataModel"]
        .into_iter()
        .enumerate()
        .map(|(id, name)| ClassDesc {
            id,
            name: name.into(),
            properties: vec![],
            events: vec![],
            isr_properties: vec![],
            unknown_u16: 0,
        })
        .collect();
    Schema {
        version: 3, flags: 0, enums: vec![], classes, properties: vec![], events: vec![],
        strings: vec![], names: vec![], lr_types: vec![], parent_property_id: 0, decoded_bytes: 0,
    }
}

fn raw_world() -> Value {
    let mut raw: Value =
        serde_json::from_str(include_str!("../../tests/fixtures/world_snapshot.json")).unwrap();
    raw.as_object_mut().unwrap().retain(|key, _| ["version", "sequence", "nodes"].contains(&key.as_str()));
    let nodes = raw["nodes"].as_array_mut().unwrap();
    for node in nodes.iter_mut() {
        if ["scope:workspace", "scope:players", "scope:run-service"].contains(&node["id"].as_str().unwrap()) {
            node["top_container_flags"] = json!([false, false]);
        }
    }
    nodes.extend([
        json!({"id":"f","class_name":"Folder","name":"Bin","parent":"scope:workspace","properties":{},
            "attributes":{"Count":3,"Label":"crate"}}),
        json!({"id":"f-known","class_name":"Folder","name":"Known","parent":"scope:workspace","properties":{},
            "attributes":{"Flag":true},"attributes_known":true}),
        json!({"id":"tagged","class_name":"Part","name":"Tagged","parent":"f","properties":{"Anchored":true},
            "collection_tags":["Lava","Hot"]}),
        json!({"id":"named-by-property","class_name":"Part","parent":"f","properties":{"Name":"FromProperty"}}),
        json!({"id":"unnamed","class_name":"Part","parent":"f","properties":{}}),
        json!({"id":"second","class_name":"Part","name":"Twin","parent":"f","properties":{}}),
        json!({"id":"first","class_name":"Part","name":"Twin","parent":"f","properties":{}}),
        json!({"id":"orphan","class_name":"Folder","name":"Orphan","parent":"missing-parent","properties":{}}),
    ]);
    raw
}

const PROBE: &str = r#"
local CollectionService = game:GetService("CollectionService")
local lines = {}
local function describe(item)
    local attributes = {}
    local ok, values = pcall(item.GetAttributes, item)
    if ok then
        for key, value in values do table.insert(attributes, key .. "=" .. tostring(value)) end
        table.sort(attributes)
    else
        attributes = {"unknown"}
    end
    local tagged, tags = pcall(CollectionService.GetTags, CollectionService, item)
    if tagged then table.sort(tags) else tags = {"unknown"} end
    local children = {}
    for _, child in item:GetChildren() do table.insert(children, child.Name) end
    table.insert(lines, table.concat({item:GetFullName(), item.ClassName,
        item.Parent and item.Parent:GetFullName() or "nil", table.concat(attributes, ","),
        table.concat(tags, ","), table.concat(children, ",")}, " | "))
end
describe(game)
for _, item in game:GetDescendants() do describe(item) end
table.insert(lines, "lava=" .. #CollectionService:GetTagged("Lava"))
table.insert(lines, "player=" .. game:GetService("Players").LocalPlayer:GetFullName())
table.insert(lines, "byname=" .. tostring(workspace:FindFirstChild("Bin"):FindFirstChild("FromProperty") ~= nil))
return table.concat(lines, "\n")
"#;

fn start(view_only: bool) -> String {
    let schema = schema();
    let raw = raw_world();
    let store = WorldStore::from_snapshot(&raw).unwrap();
    let class_parents = json!({"Part":"BasePart","BasePart":"PVInstance","PVInstance":"Instance","Model":"PVInstance",
        "Folder":"Instance","Humanoid":"Instance","Players":"Instance","RunService":"Instance","Player":"Instance",
        "Workspace":"WorldRoot","WorldRoot":"Model"});
    let metadata = RuntimeSnapshotMetadata {
        local_player: Some("scope:player-1"),
        initial_replication_complete: Some(true),
        class_parents: Some(&class_parents),
        ..Default::default()
    };
    // The header arm is the earlier production startup: one compact header
    // per received node. The view arm is `shared_startup_snapshot`.
    let mut snapshot = if view_only {
        shared_startup_snapshot(&schema, &store.view(), &metadata).unwrap()
    } else {
        build_runtime_snapshot_from_view(&schema, &store.view(), &metadata, false, |node| {
            let object = node.as_object_mut().unwrap();
            for key in ["properties", "origins", "property_revisions"] {
                object.remove(key);
            }
            object.insert("_rust_shared_node".into(), json!(true));
            Ok(())
        })
        .unwrap()
    };
    let mut normalizer = RuntimeDeltaNormalizer::new(&schema).unwrap();
    normalizer.bind_snapshot_services(&snapshot).unwrap();
    let view = SharedWorldView::projected(store.view(), ProjectionContext::from_normalizer(&normalizer));
    let compacted = compact_snapshot(&mut snapshot, &view).unwrap();
    assert_eq!(compacted, store.len());
    assert_eq!(snapshot["nodes"].as_array().unwrap().is_empty(), view_only);
    assert!(snapshot.get("_rust_view_nodes").is_none());
    let mut runtime = Runtime::new_with_shared_world(snapshot, 32, &view).unwrap();
    let result = runtime
        .call_with_shared_world(json!({"op":"execute","timeout_ms":1000,"source":PROBE}), &view)
        .unwrap();
    assert_eq!(result["ok"], true, "{result}");
    result["values"][0].as_str().unwrap().to_owned()
}

#[test]
fn view_only_startup_exposes_the_same_world_as_compact_headers() {
    let headers = start(false);
    let view_only = start(true);
    for (left, right) in headers.lines().zip(view_only.lines()) {
        assert_eq!(left, right, "\nheaders:\n{headers}\n\nview only:\n{view_only}");
    }
    assert_eq!(headers.lines().count(), view_only.lines().count(), "\nheaders:\n{headers}\n\nview only:\n{view_only}");
    assert!(headers.contains("Workspace.Bin.Tagged"), "{headers}");
}
