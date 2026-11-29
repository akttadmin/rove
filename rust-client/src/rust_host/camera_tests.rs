use super::*;
use crate::rust_host::{actor_shadow, scheduler};
use std::{
    cell::RefCell,
    rc::Rc,
    time::{Duration, Instant},
};

struct Vm {
    lua: Lua,
    world: WorldRef,
    scheduler: scheduler::SchedulerRef,
}
impl Vm {
    fn new(world: world::World) -> Self {
        let lua = Lua::new();
        let scheduler = Rc::new(RefCell::new(scheduler::Scheduler::new()));
        scheduler::install(&lua, &scheduler).unwrap();
        let world = Rc::new(RefCell::new(world));
        crate::rust_host::install_bindings(&lua, &world).unwrap();
        Self {
            lua,
            world,
            scheduler,
        }
    }
    fn run(&self, source: &str) {
        self.lua.load(source).exec().unwrap();
    }
    fn drain(&self) {
        scheduler::step(
            &self.lua,
            &self.scheduler,
            Instant::now(),
            Duration::from_millis(30),
        );
        assert!(scheduler::drain_errors(&self.scheduler).is_empty());
    }
    fn journal(&self) -> Vec<Json> {
        self.world
            .borrow()
            .effects
            .get("mutations")
            .and_then(Json::as_array)
            .cloned()
            .unwrap_or_default()
    }
    fn sync(&self, root: &Vm, journal: &[Json]) {
        world::sync_actor_fork_with_lua(&self.lua, &self.world, &root.world, journal).unwrap();
        self.drain();
    }
    fn resize(&self, sequence: u64) {
        world::apply_delta_with_lua(&self.lua,&self.world,&json!({"version":1,"delta":true,"sequence":sequence,"display":{"size":[1000,500]},"actions":[]}),None).unwrap();
        self.drain();
    }
}
fn setup() -> (Vm, Vm) {
    let root=Vm::new(world::World::from_snapshot(&json!({"version":1,"sequence":1,"display":{"size":[800,600]},"services":{"Workspace":"ws"},"nodes":[{"id":"ws","class_name":"Workspace","name":"Workspace","parent":null,"properties":{}}]}),None).unwrap());
    root.run("c=Instance.new('Camera',workspace);c.Name='TestCamera';c.CFrame=CFrame.new();c.FieldOfView=90;workspace.CurrentCamera=c;other=Instance.new('Camera',workspace);other.Name='Other'");
    let actor = Vm::new(root.world.borrow().fork_for_actor("worker"));
    actor.run("c=workspace.CurrentCamera");
    root.world.borrow_mut().effects.clear();
    actor.world.borrow_mut().effects.clear();
    (root, actor)
}

#[test]
fn client_camera_is_created_once_and_shared_with_actor() {
    let root = Vm::new(world::World::from_snapshot(&json!({"version":1,"sequence":1,
        "services":{"Workspace":"ws"},"nodes":[{"id":"ws","class_name":"Workspace",
        "name":"Workspace","parent":null,"properties":{}}]}), None).unwrap());
    root.run("c=workspace.CurrentCamera;assert(c:IsA('Camera'));assert(c.Parent==workspace);assert(typeof(c.ViewportSize)=='Vector2');assert(typeof(c.CFrame)=='CFrame')");
    refresh(&root.lua, &root.world).unwrap();
    root.run("assert(workspace.CurrentCamera==c);local n=0;for _,v in workspace:GetChildren() do if v:IsA('Camera') then n+=1 end end;assert(n==1)");
    let actor = Vm::new(root.world.borrow().fork_for_actor("camera-reader"));
    assert_eq!(current(&actor.world), current(&root.world));
    actor.run("assert(workspace.CurrentCamera:IsA('Camera'))");
}

#[test]
fn client_camera_bootstrap_preserves_explicit_reference() {
    let root = Vm::new(world::World::from_snapshot(&json!({"version":1,"sequence":1,
        "services":{"Workspace":"ws"},"nodes":[{"id":"ws","class_name":"Workspace",
        "name":"Workspace","parent":null,"properties":{"CurrentCamera":{"$ref":"later"}}}]}), None).unwrap());
    assert_eq!(current(&root.world).as_deref(), Some("later"));
    assert!(!root.world.borrow().nodes.values().any(|node| node.class_name == "Camera"));
}

#[test]
fn client_camera_is_initialized_when_workspace_arrives_later() {
    let root = Vm::new(world::World::from_snapshot(&json!({"version":1,"sequence":1,
        "services":{},"nodes":[]}), None).unwrap());
    world::apply_delta_with_lua(&root.lua, &root.world, &json!({"version":1,"delta":true,
        "sequence":2,"services":{"Workspace":"ws"},"actions":[{"kind":"create","sequence":2,
        "node":{"id":"ws","class_name":"Workspace","name":"Workspace","parent":null,"properties":{}}}]}), None).unwrap();
    root.run("assert(workspace.CurrentCamera:IsA('Camera'));assert(workspace.CurrentCamera.Parent==workspace)");
}

#[test]
fn actor_camera_lens_and_pose_use_atomic_revision_fenced_batches() {
    let (root, actor) = setup();
    actor.run("c.CoordinateFrame=CFrame.new(3,4,5);c.DiagonalFieldOfView=90;c.FieldOfViewMode=Enum.FieldOfViewMode.Diagonal");
    let journal = actor.journal();
    assert_eq!(journal.len(), 3);
    assert!(journal.iter().all(|row| row["kind"] == "pose_batch"));
    let report =
        actor_shadow::merge_actor_journal(&root.lua, &root.world, &actor.world, "worker", &journal)
            .unwrap();
    assert_eq!(report.applied, 3);
    assert!(report.conflicts.is_empty());
    root.run("assert(c.CFrame==CFrame.new(3,4,5) and c.CoordinateFrame==c.CFrame);assert(math.abs(c.DiagonalFieldOfView-90)<.0001);assert(c.FieldOfViewMode==Enum.FieldOfViewMode.Diagonal)");
}

#[test]
fn stale_actor_lens_batch_cannot_partially_overwrite_root_angles() {
    let (root, actor) = setup();
    actor.run("c.DiagonalFieldOfView=90");
    root.run("c.FieldOfView=75;diagonal=c.DiagonalFieldOfView;maximum=c.MaxAxisFieldOfView");
    let report = actor_shadow::merge_actor_journal(
        &root.lua,
        &root.world,
        &actor.world,
        "worker",
        &actor.journal(),
    )
    .unwrap();
    assert_eq!(report.applied, 0);
    assert_eq!(report.conflicts.len(), 1);
    root.run("assert(c.FieldOfView==75 and c.DiagonalFieldOfView==diagonal and c.MaxAxisFieldOfView==maximum)");
}

#[test]
fn actor_receives_viewport_and_derived_lens_events_once() {
    let (root, actor) = setup();
    actor.run("seen=0;diagonal=0;c:GetPropertyChangedSignal('ViewportSize'):Connect(function() seen+=1;assert(c.ViewportSize==Vector2.new(1000,500)) end);c:GetPropertyChangedSignal('DiagonalFieldOfView'):Connect(function() diagonal+=1 end)");
    root.resize(2);
    actor.sync(&root, &[]);
    actor.run("assert(seen==1 and diagonal==1)");
    actor.sync(&root, &[]);
    actor.run("assert(seen==1 and diagonal==1)");
}

#[test]
fn actor_local_camera_refresh_does_not_duplicate_resize_events() {
    let (root, actor) = setup();
    actor.run("c=Instance.new('Camera',workspace);c.CFrame=CFrame.new();c.FieldOfView=90;workspace.CurrentCamera=c;seen=0;diagonal=0;c:GetPropertyChangedSignal('ViewportSize'):Connect(function() seen+=1 end);c:GetPropertyChangedSignal('DiagonalFieldOfView'):Connect(function() diagonal+=1 end)");
    root.resize(2);
    actor.sync(&root, &[]);
    actor.run("assert(workspace.CurrentCamera==c);assert(c.ViewportSize==Vector2.new(1000,500));assert(seen==1 and diagonal==1)");
}

#[test]
fn switching_root_camera_notifies_a_peer_that_watched_the_inactive_camera() {
    let (root, actor) = setup();
    actor.run("other=workspace.Other;seen=0;other:GetPropertyChangedSignal('ViewportSize'):Connect(function() seen+=1;assert(other.ViewportSize==Vector2.new(800,600)) end)");
    root.run("workspace.CurrentCamera=other");
    actor.sync(&root, &root.journal());
    actor.run("assert(workspace.CurrentCamera==other and seen==1)");
}

#[test]
fn destroyed_cameras_are_removed_from_retained_surfaces() {
    let (root, _) = setup();
    let camera = current(&root.world).unwrap();
    let before = root.world.borrow().camera_state.surfaces.len();
    assert!(root.world.borrow().camera_state.surfaces.contains_key(&camera));
    root.run("c:Destroy()");
    refresh(&root.lua, &root.world).unwrap();
    assert!(!root.world.borrow().camera_state.surfaces.contains_key(&camera));
    assert_eq!(root.world.borrow().camera_state.surfaces.len(), before - 1);
}

#[test]
fn surface_sync_prefers_adopted_root_state_and_keeps_only_its_own_local_namespace() {
    let old = Surface {
        size: [800., 600.],
        ..Surface::default()
    };
    let next = Surface {
        size: [1000., 500.],
        ..Surface::default()
    };
    let mut actor = CameraState {
        surfaces: HashMap::from([
            ("local:actor:77:1".into(), old),
            ("local:actor:77:2".into(), old),
            ("local:actor:7730:1".into(), old),
        ]),
        ..Default::default()
    };
    let root = CameraState {
        surfaces: HashMap::from([("local:actor:77:1".into(), next)]),
        ..Default::default()
    };
    actor.sync_from_root(&root, "local:actor:77");
    assert_eq!(actor.surfaces["local:actor:77:1"], next);
    assert_eq!(actor.surfaces["local:actor:77:2"], old);
    assert!(!actor.surfaces.contains_key("local:actor:7730:1"));
}

#[test]
fn camera_properties_provide_non_intrusive_fallbacks_and_validate_writes() {
    let vm = Vm::new(
        world::World::from_snapshot(
            &json!({
                "version": 1,
                "sequence": 1,
                "services": {"Workspace": "ws"},
                "nodes": [
                    {"id": "ws", "class_name": "Workspace", "name": "Workspace", "parent": null, "properties": {"CurrentCamera": {"$ref": "cam"}}},
                    {"id": "cam", "class_name": "Camera", "name": "Camera", "parent": "ws", "properties": {
                        "CFrame": {"$cframe": {"position": [0, 5, 10], "rotation": [1, 0, 0, 0, 1, 0, 0, 0, 1]}},
                        "FieldOfView": 70.0
                    }}
                ]
            }),
            None,
        )
        .unwrap(),
    );
    vm.world.borrow_mut().effects.clear();
    vm.run(
        r#"
        local c = workspace.CurrentCamera
        assert(c.Focus == CFrame.new(0, 0, -20))
        assert(c.focus == CFrame.new(0, 0, -20))
        assert(c.CameraType == Enum.CameraType.Custom)
        assert(c.HeadScale == 1.0)
        assert(c.HeadLocked == true)
        assert(c.VRTiltAndRollEnabled == false)
    "#,
    );
    assert!(
        vm.journal().is_empty(),
        "fallback reads must not mutate or journal Camera properties"
    );

    vm.run(
        r#"
        local c = workspace.CurrentCamera
        local focus_changes = 0
        local type_changes = 0
        c:GetPropertyChangedSignal("Focus"):Connect(function() focus_changes += 1 end)
        c:GetPropertyChangedSignal("CameraType"):Connect(function() type_changes += 1 end)

        c.Focus = CFrame.new(3, 4, -8)
        c.CameraType = Enum.CameraType.Scriptable
        c.HeadScale = 2.25
        c.HeadLocked = false
        c.VRTiltAndRollEnabled = true

        assert(c.Focus == CFrame.new(3, 4, -8))
        assert(c.focus == CFrame.new(3, 4, -8))
        assert(c.CameraType == Enum.CameraType.Scriptable)
        assert(c.HeadScale == 2.25)
        assert(c.HeadLocked == false)
        assert(c.VRTiltAndRollEnabled == true)

        assert(not pcall(function() c.HeadScale = 0 end))
        assert(not pcall(function() c.HeadScale = -1 end))
        assert(not pcall(function() c.HeadScale = 0/0 end))
        assert(c.HeadScale == 2.25)
        assert(not pcall(function() c.CameraType = Enum.FieldOfViewMode.Vertical end))
        assert(not pcall(function() c.CameraType = 99 end))
        assert(c.CameraType == Enum.CameraType.Scriptable)
        assert(not pcall(function() c.Focus = Vector3.zero end))
        assert(not pcall(function() c.HeadLocked = 1 end))
        assert(not pcall(function() c.VRTiltAndRollEnabled = "no" end))

        local fresh = Instance.new("Camera")
        assert(fresh.CameraType == Enum.CameraType.Custom)
        assert(fresh.HeadScale == 1.0)
        assert(fresh.HeadLocked == true)
        assert(fresh.VRTiltAndRollEnabled == false)
    "#,
    );
    vm.drain();
    vm.run("assert(true)");
}

#[test]
fn get_parts_obscuring_target_handles_multipoint_ancestors_rotated_obb_and_shapes() {
    let vm = Vm::new(
        world::World::from_snapshot(
            &json!({
                "version": 1,
                "sequence": 1,
                "services": {"Workspace": "ws"},
                "nodes": [
                    {"id": "ws", "class_name": "Workspace", "name": "Workspace", "parent": null, "properties": {}},
                    {"id": "terrain", "class_name": "Terrain", "name": "Terrain", "parent": "ws", "properties": {}}
                ]
            }),
            None,
        )
        .unwrap(),
    );
    vm.run(
        r#"
        local cam = workspace.CurrentCamera
        cam.CFrame = CFrame.new(0, 5, 20)

        -- Shared wall hit by two castPoints (must be deduplicated) and non-collidable/transparent (still obscures!).
        local wall = Instance.new("Part", workspace)
        wall.Name = "SharedGhostWall"
        wall.Size = Vector3.new(20, 20, 2)
        wall.CFrame = CFrame.new(0, 5, 10)
        wall.CanCollide = false
        wall.Transparency = 1

        -- Rotated 45-degree thin OBB wall: world AABB covers (-6..6, 5, -1..1),
        -- but at x = 4, y = 5, the rotated slab sits around z = +4, while at x = 4, z = -4 it misses!
        -- Specifically, place a thin plank rotated 45 deg around Z at z = 0:
        -- Plank size (14, 0.4, 2) at (0, 5, 0) rotated 45 deg around Z spans AABB x in [-5.1, 5.1], y in [-0.1, 10.1].
        -- Ray through (0, 5, -10) hits center (0, 5, 0); ray through (-4, 9, -10) passes through AABB corner but misses OBB!
        local obb = Instance.new("Part", workspace)
        obb.Name = "RotatedPlank"
        obb.Size = Vector3.new(14, 0.4, 2)
        obb.CFrame = CFrame.new(0, 5, 0) * CFrame.Angles(0, 0, math.rad(45))

        -- Sphere at (-15, 5, 0) radius 3: ray to (-15, 5, -10) hits, ray to (-12.2, 7.8, -10) hits AABB corner but misses sphere!
        local ball = Instance.new("Part", workspace)
        ball.Name = "SphereWall"
        ball.Shape = Enum.PartType.Ball
        ball.Size = Vector3.new(6, 6, 6)
        ball.CFrame = CFrame.new(-15, 5, 0)

        -- Part behind target (z = -25) and part behind camera (z = 35) must NOT be returned.
        local behind_target = Instance.new("Part", workspace)
        behind_target.Name = "BehindTarget"
        behind_target.Size = Vector3.new(20, 20, 2)
        behind_target.CFrame = CFrame.new(0, 5, -25)

        local behind_cam = Instance.new("Part", workspace)
        behind_cam.Name = "BehindCamera"
        behind_cam.Size = Vector3.new(20, 20, 2)
        behind_cam.CFrame = CFrame.new(0, 5, 35)

        -- Model with nested Folder -> Part in path: ignoring the Model must ignore all descendants!
        local rig = Instance.new("Model", workspace)
        rig.Name = "IgnoredRig"
        local sub = Instance.new("Folder", rig)
        local rig_part = Instance.new("Part", sub)
        rig_part.Name = "RigTorso"
        rig_part.Size = Vector3.new(8, 8, 2)
        rig_part.CFrame = CFrame.new(0, 5, 15)

        -- 1. Check rotated OBB corner miss (ignoring wall & rig):
        -- Line from (0, 5, 20) to (-8, 13, -20) crosses z = 0 at (-4, 9, 0), inside AABB [-5.1..5.1, -0.1..10.1] but far off the y-5 == x diagonal!
        local miss_obb = cam:GetPartsObscuringTarget({Vector3.new(-8, 13, -20)}, {wall, rig})
        assert(#miss_obb == 0, "AABB corner miss should not hit rotated OBB")

        -- 2. Check sphere AABB corner miss:
        -- Line from (0, 5, 20) to (-25.6, 10.6, -20) crosses z = 0 at (-12.8, 7.8, 0): dx=2.2, dy=2.8 -> r^2 = 12.68 > 9 (outside r=3 sphere, inside 6x6x6 AABB)!
        local miss_ball = cam:GetPartsObscuringTarget({Vector3.new(-25.6, 10.6, -20)}, {wall, rig})
        assert(#miss_ball == 0, "AABB corner miss should not hit sphere")

        -- 3. Multi-point cast hitting wall twice, obb once, ball once, while ignoring ancestor Model `rig`:
        local hits = cam:GetPartsObscuringTarget({
            Vector3.new(0, 5, -10),
            Vector3.new(2, 5, -10),
            Vector3.new(-30, 5, -20), -- crosses z = 0 at (-15, 5, 0) -> center of ball!
        }, {rig})

        local seen = {}
        for i, inst in ipairs(hits) do
            assert(not seen[inst.Name], "duplicate hit returned: " .. inst.Name)
            seen[inst.Name] = i
        end
        assert(#hits == 3, "expected exactly 3 deduplicated obscuring parts, got " .. tostring(#hits))
        assert(seen["SharedGhostWall"] ~= nil)
        assert(seen["RotatedPlank"] ~= nil)
        assert(seen["SphereWall"] ~= nil)
        assert(seen["RigTorso"] == nil)
        assert(seen["Terrain"] == nil)
        assert(seen["BehindTarget"] == nil)
        assert(seen["BehindCamera"] == nil)

        -- Validation checks: empty table -> {}, > 1024 points -> error, invalid types -> error
        assert(#cam:GetPartsObscuringTarget({}) == 0)
        assert(not pcall(function() cam:GetPartsObscuringTarget("bad") end))
        assert(not pcall(function() cam:GetPartsObscuringTarget({Vector3.new(0/0, 0, 0)}) end))
        local huge = table.create(1025, Vector3.zero)
        assert(not pcall(function() cam:GetPartsObscuringTarget(huge) end))
    "#,
    );
}

#[test]
fn wallcheck_and_cutoff_preserve_zero_projected_stub_materialization() {
    use crate::{
        engine_world_projection::ProjectionContext,
        engine_world_view::SharedWorldView,
    };
    use rove_client_core::{schema::Schema, world::WorldStore};

    let s = 0.7071067811865476_f64;
    let mut nodes = vec![
        json!({"id": "game", "class_name": "DataModel", "name": "game", "parent": null}),
        json!({"id": "ws", "class_name": "Workspace", "name": "Workspace", "parent": "game", "properties": {"CurrentCamera": {"$ref": "cam"}}}),
        json!({"id": "terrain", "class_name": "Terrain", "name": "Terrain", "parent": "ws", "properties": {}, "received_creation_complete": true}),
        json!({"id": "cam", "class_name": "Camera", "name": "Camera", "parent": "ws", "properties": {
            "CFrame": {"$cframe": {"position": [0.0, 5.0, 20.0], "rotation": [1.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 1.0]}},
            "Focus": {"$cframe": {"position": [0.0, 5.0, 0.0], "rotation": [1.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 1.0]}},
            "FieldOfView": 70.0
        }}),
        json!({"id": "char_model", "class_name": "Model", "name": "LocalRig", "parent": "ws", "properties": {}}),
        json!({"id": "char_part", "class_name": "Part", "name": "HumanoidRootPart", "parent": "char_model", "properties": {
            "Size": {"$vector3": [2.0, 2.0, 1.0]},
            "CFrame": {"$cframe": {"position": [0.0, 5.0, 2.0], "rotation_id": 2}},
            "CanCollide": true,
            "Transparency": 0.0
        }, "received_creation_complete": true}),
        json!({"id": "glass_wall", "class_name": "Part", "name": "Glass", "parent": "ws", "properties": {
            "Size": {"$vector3": [16.0, 16.0, 1.0]},
            "CFrame": {"$cframe": {"position": [0.0, 5.0, 6.0], "rotation_id": 2}},
            "CanCollide": true,
            "Transparency": 0.95
        }, "received_creation_complete": true}),
        json!({"id": "ghost_wall", "class_name": "Part", "name": "Ghost", "parent": "ws", "properties": {
            "Size": {"$vector3": [16.0, 16.0, 1.0]},
            "CFrame": {"$cframe": {"position": [0.0, 5.0, 8.0], "rotation_id": 2}},
            "CanCollide": false,
            "Transparency": 0.0
        }, "received_creation_complete": true}),
        json!({"id": "solid_obb", "class_name": "Part", "name": "SolidObb", "parent": "ws", "properties": {
            "Size": {"$vector3": [16.0, 16.0, 2.0]},
            "CFrame": {"$cframe": {"position": [0.0, 5.0, 12.0], "rotation": [s, -s, 0.0, s, s, 0.0, 0.0, 0.0, 1.0]}},
            "CanCollide": true,
            "Transparency": 0.2
        }, "received_creation_complete": true}),
        json!({"id": "wedge_hit", "class_name": "WedgePart", "name": "Ramp", "parent": "ws", "properties": {
            "Size": {"$vector3": [10.0, 10.0, 4.0]},
            "CFrame": {"$cframe": {"position": [0.0, 2.0, 16.0], "rotation_id": 2}},
            "CanCollide": true,
            "Transparency": 0.0
        }, "received_creation_complete": true}),
    ];
    for idx in 0..200 {
        nodes.push(json!({
            "id": format!("far_{idx}"),
            "class_name": "Part",
            "name": "Scenery",
            "parent": "ws",
            "properties": {
                "Size": {"$vector3": [4.0, 4.0, 4.0]},
                "CFrame": {"$cframe": {"position": [500.0 + idx as f64 * 10.0, 5.0, 0.0], "rotation_id": 2}},
                "CanCollide": true,
                "Transparency": 0.0
            },
            "received_creation_complete": true
        }));
    }

    let store = WorldStore::from_snapshot(&json!({
        "version": 1,
        "sequence": 1,
        "nodes": nodes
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
    let mut roots = HashMap::new();
    roots.insert("ws".into(), ("Workspace".into(), "game".into()));
    let projection = ProjectionContext::new(&schema, roots).unwrap();
    let view = SharedWorldView::projected(store.view(), projection);
    let snapshot = json!({"version": 1, "sequence": 1, "services": {"Workspace": "ws"}, "nodes": []});
    let vm = Vm::new(world::World::from_snapshot(&snapshot, Some(&view)).unwrap());

    // Only the client's own objects (game and its local services) exist up
    // front; no record from the snapshot is materialized yet.
    let materialized: Vec<String> = {
        let w = vm.world.borrow();
        w.nodes
            .ids()
            .filter(|id| w.nodes.is_materialized(id) && *id != "game" && !id.starts_with("local:"))
            .map(str::to_owned)
            .collect()
    };
    assert!(
        materialized.is_empty(),
        "all projected snapshot records must start as unmaterialized stubs: {materialized:?}"
    );

    vm.run(
        r#"
        local cam = workspace.CurrentCamera
        local rig = workspace:FindFirstChild("LocalRig")
        local hits = cam:GetPartsObscuringTarget({Vector3.new(0, 5, 0), Vector3.new(0, 3, 0)}, {rig})
        local names = {}
        for _, h in ipairs(hits) do
            names[h.Name] = true
        end
        assert(names["Glass"] and names["Ghost"] and names["SolidObb"] and names["Ramp"])
        assert(not names["HumanoidRootPart"] and not names["Scenery"] and not names["Terrain"])

        -- Popper cutoff from Focus (0, 5, 0) to Camera (0, 5, 20), fullDist = 20:
        -- Ignores LocalRig, Glass (Transparency == 0.95), Ghost (CanCollide == false).
        -- Hits SolidObb front face at z = 11 (hitDist = 11) -> cutoff = 20 - 11 = 9!
        local cutoff = cam:GetLargestCutoffDistance({rig})
        assert(math.abs(cutoff - 9.0) < 1e-4, "expected cutoff 9.0, got " .. tostring(cutoff))

        -- Ignoring SolidObb & Ramp as well leaves path completely clear -> 0.0!
        local clear = cam:GetLargestCutoffDistance({
            rig,
            workspace:FindFirstChild("SolidObb"),
            workspace:FindFirstChild("Ramp"),
        })
        assert(clear == 0.0)
    "#,
    );

    let materialized: Vec<String> = {
        let w = vm.world.borrow();
        w.nodes
            .ids()
            .filter(|id| w.nodes.is_materialized(id) && *id != "game" && !id.starts_with("local:"))
            .map(str::to_owned)
            .collect()
    };
    assert!(
        materialized.is_empty(),
        "GetPartsObscuringTarget and GetLargestCutoffDistance must materialize zero ProjectedNode stubs: {materialized:?}"
    );
}

#[test]
fn render_cframe_pan_tilt_and_zoom_update_camera_pose_accurately() {
    let (root, _) = setup();
    root.run(
        r#"
        c.Focus = CFrame.new(0, 0, 0)
        c.CFrame = CFrame.new(0, 0, 10)
        assert(c:GetRenderCFrame() == c.CFrame)

        -- PanUnits(2) rotates 90 degrees around world Y about Focus: (0, 0, 10) -> (10, 0, 0), facing (-1, 0, 0)
        c:PanUnits(2)
        assert((c.CFrame.Position - Vector3.new(10, 0, 0)).Magnitude < 1e-4)
        assert((c.CFrame.LookVector - Vector3.new(-1, 0, 0)).Magnitude < 1e-4)
        assert(c.CoordinateFrame == c.CFrame)
        assert(c:GetRenderCFrame() == c.CFrame)

        -- Return back to (0, 0, 10) via PanUnits(-2)
        c:PanUnits(-2)
        assert((c.CFrame.Position - Vector3.new(0, 0, 10)).Magnitude < 1e-4)

        -- TiltUnits(3) pitches +30 degrees about Focus at radius 10 -> y = 5, z = 10*cos(30deg)
        c:TiltUnits(3)
        assert(math.abs(c.CFrame.Position.Y - 5.0) < 1e-4)
        assert(math.abs(c.CFrame.Position.Z - 10.0 * math.cos(math.rad(30))) < 1e-4)
        assert(math.abs((c.CFrame.Position - c.Focus.Position).Magnitude - 10.0) < 1e-4)

        -- Extreme TiltUnits clamps strictly at +80 deg and -80 deg without flipping
        c:TiltUnits(50)
        local up_elev = math.deg(math.atan2(c.CFrame.Position.Y, math.sqrt(c.CFrame.Position.X ^ 2 + c.CFrame.Position.Z ^ 2)))
        assert(math.abs(up_elev - 80.0) < 1e-3, "expected +80 deg clamp, got " .. tostring(up_elev))

        c:TiltUnits(-100)
        local down_elev = math.deg(math.atan2(c.CFrame.Position.Y, math.sqrt(c.CFrame.Position.X ^ 2 + c.CFrame.Position.Z ^ 2)))
        assert(math.abs(down_elev + 80.0) < 1e-3, "expected -80 deg clamp, got " .. tostring(down_elev))

        -- Zoom clamps to 0.5..=400 along (CFrame.Position - Focus.Position).Unit and returns true
        c.CFrame = CFrame.new(0, 0, 10)
        assert(c:Zoom(25) == true)
        assert((c.CFrame.Position - Vector3.new(0, 0, 25)).Magnitude < 1e-4)
        assert(c:Zoom(0.01) == true)
        assert((c.CFrame.Position - Vector3.new(0, 0, 0.5)).Magnitude < 1e-4)
        assert(c:Zoom(9999) == true)
        assert((c.CFrame.Position - Vector3.new(0, 0, 400)).Magnitude < 1e-3)
    "#,
    );
}

#[test]
fn interpolate_updates_pose_and_fires_interpolation_finished_sync_and_delayed() {
    let (root, _) = setup();
    root.run(
        r#"
        finished = 0
        c.InterpolationFinished:Connect(function()
            finished += 1
        end)

        -- Immediate fire when duration <= 0
        local target_pos = CFrame.new(4, 8, 12)
        local target_focus = CFrame.new(1, 2, 3)
        c:Interpolate(target_pos, target_focus, 0)
        assert(c.CFrame == target_pos and c.CoordinateFrame == target_pos)
        assert(c.Focus == target_focus)
    "#,
    );
    root.drain();
    root.run(
        r#"
        assert(finished == 1)

        -- Delayed fire via scheduler: superseded first call does not double-fire
        c:Interpolate(CFrame.new(10, 10, 10), CFrame.new(0, 0, 0), 0.05)
        c:Interpolate(CFrame.new(20, 25, 30), CFrame.new(2, 3, 4), 0.02)
        assert(c.CFrame == CFrame.new(20, 25, 30))
        assert(c.Focus == CFrame.new(2, 3, 4))
        assert(finished == 1, "InterpolationFinished should wait for duration > 0")
    "#,
    );
    scheduler::step(
        &root.lua,
        &root.scheduler,
        Instant::now() + Duration::from_millis(60),
        Duration::from_millis(30),
    );
    assert!(scheduler::drain_errors(&root.scheduler).is_empty());
    root.run("assert(finished == 2)");
}
