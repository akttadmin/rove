use serde_json::{Map, Value};


fn current_usage() -> usize {
    use rove_client_core::memory;
    memory::current_process_rss_bytes().unwrap_or(0) as usize
}

#[test]
fn map_overhead_per_node() {
    // Representative shape of a received instance property map.
    let keys = ["Anchored", "CFrame", "Size", "Color", "Transparency", "CanCollide", "Material"];
    let base = current_usage();
    let mut maps: Vec<Map<String, Value>> = Vec::with_capacity(7000);
    for _ in 0..7000 {
        let mut m = Map::new();
        for k in keys {
            m.insert(k.to_string(), Value::Bool(true));
        }
        maps.push(m);
    }
    let used = current_usage().saturating_sub(base);
    println!("per-node bytes = {:.1}", used as f64 / 7000.0);
    println!("map struct = {}", std::mem::size_of::<Map<String, Value>>());
    drop(maps);
}

#[test]
fn prune_far_drops_only_pristine_far_parts() {
    use crate::{
        engine_world_projection::ProjectionContext,
        engine_world_view::SharedWorldView,
        rust_host::world::{World, WorldRef},
    };
    use rove_client_core::{schema::Schema, world::WorldStore};
    use std::{cell::RefCell, collections::HashMap, rc::Rc};
    let mut store = WorldStore::from_snapshot(&serde_json::json!({
        "version":1,"sequence":0,"nodes":[]
    }))
    .unwrap();
    store
        .apply_delta(&serde_json::json!({"version":1,"delta":true,"sequence":9,"actions":[
            {"kind":"create","sequence":6,"node":{"id":"near","class_name":"Part","name":"Near","parent":null,
             "properties":{"Size":{"$vector3":[4,1,4]},"CFrame":{"$cframe":{"position":[0,0,0],"rotation_id":2}}},"received_creation_complete":true}},
            {"kind":"create","sequence":7,"node":{"id":"far","class_name":"Part","name":"Far","parent":null,
             "properties":{"Size":{"$vector3":[4,1,4]},"CFrame":{"$cframe":{"position":[5000,0,0],"rotation_id":2}}},"received_creation_complete":true}},
            {"kind":"create","sequence":8,"node":{"id":"far_mesh","class_name":"MeshPart","name":"FarMesh","parent":null,
             "properties":{"Size":{"$vector3":[4,1,4]},"CFrame":{"$cframe":{"position":[5000,0,10],"rotation_id":2}}},"received_creation_complete":true}},
            {"kind":"create","sequence":9,"node":{"id":"far_folder","class_name":"Folder","name":"FarFolder","parent":null,
             "properties":{},"received_creation_complete":true}}
        ]}))
        .unwrap();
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
    let projection = ProjectionContext::new(&schema, HashMap::new()).unwrap();
    let view = SharedWorldView::projected(store.view(), projection);
    let snapshot = serde_json::json!({"version":1,"sequence":9,"nodes":[]});
    let world: WorldRef = Rc::new(RefCell::new(
        World::from_snapshot(&snapshot, Some(&view)).unwrap(),
    ));
    // Materialize nodes so pruning actually has wrappers to drop.
    for id in ["near", "far", "far_mesh", "far_folder"] {
        assert!(world.borrow().nodes.get(id).is_some());
        assert!(world.borrow().nodes.peek(id).is_some());
    }

    let pruned = world.borrow_mut().nodes.prune_far(Some([0., 0., 0.]), 512., 100);
    assert_eq!(pruned, 2);
    // Near and non-geometry Folder keep wrappers; far Part and MeshPart drop back to projected stubs.
    assert!(world.borrow().nodes.peek("near").is_some());
    assert!(world.borrow().nodes.peek("far_folder").is_some());
    assert!(world.borrow().nodes.peek("far").is_none());
    assert!(world.borrow().nodes.peek("far_mesh").is_none());
    // Second pass is a no-op.
    assert_eq!(world.borrow_mut().nodes.prune_far(Some([0., 0., 0.]), 512., 100), 0);
}

#[test]
fn hierarchy_queries_leave_non_matching_projected_stubs_unmaterialized() {
    use crate::{
        engine_world_projection::ProjectionContext,
        engine_world_view::SharedWorldView,
        rust_host::world::{self as host, World, WorldRef},
    };
    use rove_client_core::{schema::Schema, world::WorldStore};
    use std::{cell::RefCell, collections::HashMap, rc::Rc};

    let store = WorldStore::from_snapshot(&serde_json::json!({
        "version": 1,
        "sequence": 1,
        "nodes": [
            {"id": "game", "class_name": "DataModel", "name": "game", "parent": null},
            {"id": "ws", "class_name": "Workspace", "name": "Workspace", "parent": "game", "properties": {}},
            {"id": "actor", "class_name": "Actor", "name": "WorkerActor", "parent": "ws", "properties": {}},
            {"id": "outer", "class_name": "Model", "name": "OuterModel", "parent": "actor", "properties": {}},
            {"id": "mid", "class_name": "Folder", "name": "MidFolder", "parent": "outer", "properties": {}},
            {"id": "p1", "class_name": "Part", "name": "Alpha", "parent": "mid", "properties": {"Anchored": true}},
            {"id": "p2", "class_name": "WedgePart", "name": "Beta", "parent": "mid", "properties": {"Anchored": false}},
            {"id": "d1", "class_name": "Decal", "name": "Poster", "parent": "mid", "properties": {"Texture": "rbxassetid://42"}},
            {"id": "leaf", "class_name": "Part", "name": "Leaf", "parent": "p2", "properties": {"Anchored": true}}
        ]
    }))
    .unwrap();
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
    let projection = ProjectionContext::new(&schema, HashMap::new()).unwrap();
    let view = SharedWorldView::projected(store.view(), projection);
    let snapshot = serde_json::json!({"version": 1, "sequence": 1, "nodes": []});
    let world: WorldRef = Rc::new(RefCell::new(
        World::from_snapshot(&snapshot, Some(&view)).unwrap(),
    ));
    let lua = mlua::Lua::new();
    host::install(&lua, &world).unwrap();

    for id in ["ws", "actor", "outer", "mid", "p1", "p2", "d1", "leaf"] {
        assert!(
            world.borrow().nodes.peek(id).is_none(),
            "{id} should start as an unmaterialized ProjectedNode stub"
        );
    }

    lua.load(
        r#"
        local mid = workspace.WorkerActor.OuterModel.MidFolder
        assert(mid:FindFirstChild("Poster").ClassName == "Decal")
        assert(mid:FindFirstChild("Leaf", true).Name == "Leaf")
        assert(mid:FindFirstChildOfClass("Decal").Name == "Poster")
        assert(mid:FindFirstChildOfClass("WedgePart").Name == "Beta")
        assert(workspace:FindFirstChildOfClass("Decal", true).Name == "Poster")
        assert(mid:FindFirstChildWhichIsA("BasePart").Name == "Alpha")
        assert(mid:FindFirstChildWhichIsA("Decal").Name == "Poster")

        local leaf = mid:FindFirstChild("Leaf", true)
        assert(leaf:FindFirstAncestor("OuterModel").ClassName == "Model")
        assert(leaf:FindFirstAncestorOfClass("Model").Name == "OuterModel")
        assert(leaf:FindFirstAncestorWhichIsA("Actor").Name == "WorkerActor")
        assert(leaf:GetActor().Name == "WorkerActor")
        assert(leaf:IsDescendantOf(workspace))
        assert(workspace.WorkerActor.OuterModel:IsAncestorOf(leaf))
        assert(leaf:GetFullName() == "Workspace.WorkerActor.OuterModel.MidFolder.Beta.Leaf")

        local queried = workspace:QueryDescendants("Folder > Decal#Poster")
        assert(#queried == 1 and queried[1].Name == "Poster")
    "#,
    )
    .exec()
    .unwrap();

    // Every non-matching (and matched, until a property map read) stub stays unmaterialized.
    for id in ["ws", "actor", "outer", "mid", "p1", "p2", "d1", "leaf"] {
        assert!(
            world.borrow().nodes.peek(id).is_none(),
            "{id} was materialized by a header-only hierarchy/descendant query"
        );
    }

    // Reading a concrete property on the matched Decal uses a temporary Node,
    // so even the Decal stays a lazy entry.
    let tex: String = lua
        .load(r#"return workspace:FindFirstChildOfClass("Decal", true).Texture"#)
        .eval()
        .unwrap();
    assert_eq!(tex, "rbxassetid://42");
    assert!(world.borrow().nodes.peek("d1").is_none());
    for id in ["ws", "actor", "outer", "mid", "p1", "p2", "leaf"] {
        assert!(
            world.borrow().nodes.peek(id).is_none(),
            "non-matching stub {id} must stay unmaterialized"
        );
    }
}

#[test]
fn prune_far_drops_pristine_far_decal_and_special_mesh_wrappers_cleanly() {
    use crate::{
        engine_world_projection::ProjectionContext,
        engine_world_view::SharedWorldView,
        rust_host::world::{self as host, World, WorldRef},
    };
    use rove_client_core::{schema::Schema, world::WorldStore};
    use std::{cell::RefCell, collections::HashMap, rc::Rc};

    let mut store = WorldStore::from_snapshot(&serde_json::json!({
        "version": 1, "sequence": 0, "nodes": []
    }))
    .unwrap();
    store
        .apply_delta(&serde_json::json!({"version": 1, "delta": true, "sequence": 20, "actions": [
            {"kind": "create", "sequence": 1, "node": {
                "id": "near", "class_name": "Part", "name": "Near", "parent": null,
                "properties": {"Size": {"$vector3": [4, 1, 4]}, "CFrame": {"$cframe": {"position": [0, 0, 0], "rotation_id": 2}}},
                "received_creation_complete": true
            }},
            {"kind": "create", "sequence": 2, "node": {
                "id": "near_decal", "class_name": "Decal", "name": "NearDecal", "parent": "near",
                "properties": {"Texture": "rbxassetid://101", "Transparency": 0.1},
                "received_creation_complete": true
            }},
            {"kind": "create", "sequence": 3, "node": {
                "id": "far", "class_name": "Part", "name": "Far", "parent": null,
                "properties": {"Size": {"$vector3": [4, 1, 4]}, "CFrame": {"$cframe": {"position": [5000, 0, 0], "rotation_id": 2}}},
                "received_creation_complete": true
            }},
            {"kind": "create", "sequence": 4, "node": {
                "id": "far_decal", "class_name": "Decal", "name": "FarDecal", "parent": "far",
                "properties": {"Texture": "rbxassetid://202", "Transparency": 0.25},
                "received_creation_complete": true
            }},
            {"kind": "create", "sequence": 5, "node": {
                "id": "far_dirty_decal", "class_name": "Decal", "name": "FarDirtyDecal", "parent": "far",
                "properties": {"Texture": "rbxassetid://303", "Transparency": 0.25},
                "received_creation_complete": true
            }},
            {"kind": "create", "sequence": 6, "node": {
                "id": "far_mesh_host", "class_name": "Part", "name": "FarMeshHost", "parent": null,
                "properties": {"Size": {"$vector3": [4, 1, 4]}, "CFrame": {"$cframe": {"position": [5000, 0, 20], "rotation_id": 2}}},
                "received_creation_complete": true
            }},
            {"kind": "create", "sequence": 7, "node": {
                "id": "far_special_mesh", "class_name": "SpecialMesh", "name": "Mesh", "parent": "far_mesh_host",
                "properties": {"MeshId": "rbxassetid://404", "Scale": {"$vector3": [2, 3, 4]}},
                "received_creation_complete": true
            }},
            {"kind": "create", "sequence": 8, "node": {
                "id": "already_stub_part", "class_name": "Part", "name": "AlreadyStubPart", "parent": null,
                "properties": {"Size": {"$vector3": [4, 1, 4]}, "CFrame": {"$cframe": {"position": [6000, 0, 0], "rotation_id": 2}}},
                "received_creation_complete": true
            }},
            {"kind": "create", "sequence": 9, "node": {
                "id": "stub_parent_decal", "class_name": "Decal", "name": "StubParentDecal", "parent": "already_stub_part",
                "properties": {"Texture": "rbxassetid://505"},
                "received_creation_complete": true
            }}
        ]}))
        .unwrap();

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
    let projection = ProjectionContext::new(&schema, HashMap::new()).unwrap();
    let view = SharedWorldView::projected(store.view(), projection);
    let snapshot = serde_json::json!({"version": 1, "sequence": 20, "nodes": []});
    let world: WorldRef = Rc::new(RefCell::new(
        World::from_snapshot(&snapshot, Some(&view)).unwrap(),
    ));

    // Materialize everything except `already_stub_part`, and locally override `far_dirty_decal`.
    for id in [
        "near",
        "near_decal",
        "far",
        "far_decal",
        "far_dirty_decal",
        "far_mesh_host",
        "far_special_mesh",
        "stub_parent_decal",
    ] {
        assert!(world.borrow().nodes.get(id).is_some());
        assert!(world.borrow().nodes.peek(id).is_some());
    }
    assert!(world.borrow().nodes.peek("already_stub_part").is_none());
    world
        .borrow_mut()
        .nodes
        .get_mut("far_dirty_decal")
        .unwrap()
        .local_overrides
        .insert("Transparency".into(), serde_json::json!(0.75));

    // Prune `far`, `far_decal`, `far_mesh_host`, `far_special_mesh`, and `stub_parent_decal`.
    let pruned = world
        .borrow_mut()
        .nodes
        .prune_far(Some([0., 0., 0.]), 512., 100);
    assert_eq!(pruned, 5);

    for id in [
        "far",
        "far_decal",
        "far_mesh_host",
        "far_special_mesh",
        "stub_parent_decal",
        "already_stub_part",
    ] {
        assert!(
            world.borrow().nodes.peek(id).is_none(),
            "{id} should be a ProjectedNode stub after prune_far"
        );
    }
    for id in ["near", "near_decal", "far_dirty_decal"] {
        assert!(
            world.borrow().nodes.peek(id).is_some(),
            "{id} must retain its wrapper"
        );
    }

    // Re-materializing pruned Decal and SpecialMesh wrappers restores all projected properties.
    assert_eq!(
        host::get_property(&world, "far_decal", "Texture").unwrap(),
        serde_json::json!("rbxassetid://202")
    );
    assert_eq!(
        host::get_property(&world, "far_decal", "Transparency").unwrap(),
        serde_json::json!(0.25)
    );
    assert_eq!(
        host::get_property(&world, "far_special_mesh", "MeshId").unwrap(),
        serde_json::json!("rbxassetid://404")
    );
    assert_eq!(
        host::get_property(&world, "far_special_mesh", "Scale").unwrap(),
        serde_json::json!({"$vector3": [2, 3, 4]})
    );
    assert_eq!(
        host::get_property(&world, "far_dirty_decal", "Transparency").unwrap(),
        serde_json::json!(0.75)
    );
}

#[test]
fn stub_fast_paths_preserve_hidden_property_scriptability_and_projected_metadata() {
    use crate::{
        engine_world_projection::ProjectionContext,
        engine_world_view::SharedWorldView,
        rust_host::{
            instance_helpers,
            world::{self as host, World, WorldRef},
        },
    };
    use rove_client_core::{schema::Schema, world::WorldStore};
    use std::{cell::RefCell, collections::HashMap, rc::Rc};

    let mut store = WorldStore::from_snapshot(&serde_json::json!({
        "version": 1,
        "sequence": 1,
        "nodes": [
            {"id": "game", "class_name": "DataModel", "name": "game", "parent": null},
            {"id": "ws", "class_name": "Workspace", "name": "Workspace", "parent": "game", "properties": {}},
            {"id": "schema_stub", "class_name": "Part", "name": "SchemaStub", "parent": "ws", "properties": {}},
            {"id": "decoy_schema", "class_name": "Folder", "name": "SecretBlob", "parent": "schema_stub", "properties": {}},
            {"id": "cap_stub", "class_name": "Folder", "name": "CapStub", "parent": "ws", "properties": {}, "received_creation_complete": true},
            {"id": "decoy_cap", "class_name": "Folder", "name": "DefinesCapabilities", "parent": "cap_stub", "properties": {}},
            {"id": "ff_stub", "class_name": "Part", "name": "FormFactorStub", "parent": "ws", "properties": {}, "received_creation_complete": true},
            {"id": "decoy_ff", "class_name": "Folder", "name": "formFactorRaw", "parent": "ff_stub", "properties": {}},
            {"id": "script_stub", "class_name": "LocalScript", "name": "ScriptStub", "parent": "ws", "properties": {}},
            {"id": "decoy_script", "class_name": "Folder", "name": "isPlayerScript", "parent": "script_stub", "properties": {}}
        ]
    }))
    .unwrap();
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
    let projection = ProjectionContext::new(&schema, HashMap::new()).unwrap();
    let view = SharedWorldView::projected(store.view(), projection.clone());
    let snapshot = serde_json::json!({
        "version": 1,
        "sequence": 1,
        "class_property_types": {
            "Instance": { "DefinesCapabilities": 1 },
            "Part": { "SecretBlob": 8 }
        },
        "nodes": []
    });
    let world: WorldRef = Rc::new(RefCell::new(
        World::from_snapshot(&snapshot, Some(&view)).unwrap(),
    ));
    let lua = mlua::Lua::new();
    host::install(&lua, &world).unwrap();
    instance_helpers::install(&lua, &world).unwrap();

    for id in ["schema_stub", "cap_stub", "ff_stub", "script_stub"] {
        assert!(world.borrow().nodes.peek(id).is_none());
    }

    // Schema-hidden (`SecretBlob`, type 8 in `class_property_types`) and reflected-hidden
    // (`DefinesCapabilities`, `formFactorRaw`, `isPlayerScript`) properties on fresh
    // unmaterialized stubs must still raise "property is not scriptable", never falling
    // through to same-named decoy children.
    lua.load(
        r#"
        local cases = {
            {workspace.SchemaStub, "SecretBlob"},
            {workspace.CapStub, "DefinesCapabilities"},
            {workspace.FormFactorStub, "formFactorRaw"},
            {workspace.ScriptStub, "isPlayerScript"},
        }
        for _, pair in ipairs(cases) do
            local inst, prop = pair[1], pair[2]
            local ok, err = pcall(function() return inst[prop] end)
            assert(not ok and string.find(tostring(err), "not scriptable", 1, true),
                "expected not-scriptable error for " .. prop .. ", got: " .. tostring(err))
        end
    "#,
    )
    .exec()
    .unwrap();

    // Now test projected-only `attributes` and `collection_tags` on an unmaterialized stub
    // created via `apply_delta` where the worker delta omits `attributes`/`collection_tags`.
    store
        .apply_delta(&serde_json::json!({
            "version": 1,
            "delta": true,
            "sequence": 2,
            "actions": [{
                "kind": "create",
                "sequence": 2,
                "node": {
                    "id": "tagged_stub",
                    "class_name": "Part",
                    "name": "TaggedStub",
                    "parent": "ws",
                    "properties": {},
                    "attributes": {"score": 9},
                    "attributes_known": true,
                    "collection_tags": ["quest"],
                    "collection_tags_known": true
                }
            }]
        }))
        .unwrap();
    let view2 = SharedWorldView::projected(store.view(), projection);
    let worker_delta = serde_json::json!({
        "version": 1,
        "delta": true,
        "sequence": 2,
        "actions": [{
            "kind": "create",
            "sequence": 2,
            "node": {
                "id": "tagged_stub",
                "class_name": "Part",
                "name": "TaggedStub",
                "parent": "ws",
                "properties": {},
                "attributes_known": true,
                "collection_tags_known": true
            }
        }]
    });
    host::apply_delta_with_lua(&lua, &world, &worker_delta, Some(&view2)).unwrap();
    assert!(
        world.borrow().nodes.peek("tagged_stub").is_none(),
        "tagged_stub must start as an unmaterialized ProjectedNode stub"
    );

    lua.load(
        r#"
        local hits = workspace:QueryDescendants("Part.quest[$score=9]")
        assert(#hits == 1 and hits[1].Name == "TaggedStub")
    "#,
    )
    .exec()
    .unwrap();
    assert!(
        world.borrow().nodes.peek("tagged_stub").is_none(),
        "QueryDescendants over projected tags and attributes must keep tagged_stub unmaterialized"
    );

    let holder_val: i64 = lua
        .load(r#"return workspace.TaggedStub:FindFirstChild("$Attributescore").Value"#)
        .eval()
        .unwrap();
    assert_eq!(holder_val, 9);
}
