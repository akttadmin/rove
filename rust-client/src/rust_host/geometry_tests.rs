use super::world::{World, WorldRef};
use super::{
    add3, box_support, boxes_overlap, cast_convex, closest_primitive, primitive_world_support,
    ray_box, ray_primitive, sphere_box, sweep_box_box, CFrameValue,
};
use serde_json::json;
use std::{cell::RefCell, rc::Rc};

fn identity() -> CFrameValue {
    CFrameValue::new(
        [0.0, 0.0, 0.0],
        [1.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 1.0],
    )
}

#[test]
fn raycast_result_exposes_the_engine_type_name() {
    let lua = mlua::Lua::new();
    let hit = lua
        .create_userdata(super::Hit {
            world: std::rc::Weak::new(),
            id: "part".into(),
            position: [0.0, 0.0, 1.0],
            normal: [0.0, 0.0, -1.0],
            distance: 4.0,
            material: json!(256),
        })
        .unwrap();
    lua.globals().set("hit", hit).unwrap();
    assert_eq!(
        lua.load("return typeof(hit), hit.Distance")
            .eval::<(String, f64)>()
            .unwrap(),
        ("RaycastResult".into(), 4.0)
    );
}

#[test]
fn ray_hits_box_at_nearest_face_and_returns_normal() {
    let hit = ray_box(
        [0.0, 0.0, -5.0],
        [0.0, 0.0, 1.0],
        &identity(),
        [1.0; 3],
        10.0,
    )
    .unwrap();
    assert!((hit.0 - 4.0).abs() < 1e-9);
    assert_eq!(hit.1, [0.0, 0.0, -1.0]);
}

#[test]
fn ray_misses_when_parallel_outside_a_slab() {
    assert!(ray_box(
        [0.0, 2.0, -5.0],
        [0.0, 0.0, 1.0],
        &identity(),
        [1.0; 3],
        10.0
    )
    .is_none());
}

#[test]
fn ray_starting_inside_uses_exit_face() {
    let hit = ray_box([0.0; 3], [1.0, 0.0, 0.0], &identity(), [1.0; 3], 10.0).unwrap();
    assert!((hit.0 - 1.0).abs() < 1e-9);
    assert_eq!(hit.1, [1.0, 0.0, 0.0]);
}

#[test]
fn ray_respects_maximum_distance() {
    assert!(ray_box(
        [0.0, 0.0, -5.0],
        [0.0, 0.0, 1.0],
        &identity(),
        [1.0; 3],
        3.9
    )
    .is_none());
}

#[test]
fn ray_uses_part_rotation_for_oriented_box() {
    // 90 degrees around Y: the local X face is reached along world Z.
    let frame = CFrameValue::new(
        [0.0, 0.0, 0.0],
        [0.0, 0.0, 1.0, 0.0, 1.0, 0.0, -1.0, 0.0, 0.0],
    );
    let hit = ray_box(
        [0.0, 0.0, -5.0],
        [0.0, 0.0, 1.0],
        &frame,
        [2.0, 1.0, 0.5],
        10.0,
    )
    .unwrap();
    assert!((hit.0 - 3.0).abs() < 1e-9);
    assert!((hit.1[2] + 1.0).abs() < 1e-9);
}

#[test]
fn ray_hits_ellipsoid_and_cylinder_sides() {
    let sphere = ray_primitive([0.0, 0.0, -5.0], [0.0, 0.0, 1.0], [1.0; 3], 0, 10.0).unwrap();
    assert!((sphere.0 - 4.0).abs() < 1e-9);
    assert_eq!(sphere.1, [0.0, 0.0, -1.0]);
    let cylinder =
        ray_primitive([0.0, 0.0, -5.0], [0.0, 0.0, 1.0], [2.0, 1.0, 1.0], 2, 10.0).unwrap();
    assert!((cylinder.0 - 4.0).abs() < 1e-9);
    assert_eq!(cylinder.1, [0.0, 0.0, -1.0]);
}

#[test]
fn ray_hits_wedge_and_corner_wedge_clipping_planes() {
    assert!(ray_primitive([0.0, 0.0, -5.0], [0.0, 0.0, 1.0], [1.0; 3], 3, 10.0).is_some());
    assert!(ray_primitive([0.0, 0.0, -5.0], [0.0, 0.0, 1.0], [1.0; 3], 4, 10.0).is_some());
}

#[test]
fn overlap_bounds_use_oriented_sat_and_sphere_distance() {
    let a = identity();
    let mut b = identity();
    b.position = [2.1, 0.0, 0.0];
    assert!(!boxes_overlap(&a, [1.0; 3], &b, [1.0; 3]));
    b.position = [1.9, 0.0, 0.0];
    assert!(boxes_overlap(&a, [1.0; 3], &b, [1.0; 3]));
    assert!(sphere_box([0.0, 0.0, 0.0], 0.0, &a, [1.0; 3]));
    assert!(!sphere_box([2.0, 2.0, 0.0], 1.0, &a, [1.0; 3]));
}

#[test]
fn closest_point_projects_to_ellipsoid_and_wedge_surface() {
    let ellipse = closest_primitive([3.0, 0.0, 0.0], [2.0, 1.0, 1.0], 0).unwrap();
    // Along the major axis the closest ellipsoid surface point is the tip.
    assert!((ellipse[0] - 2.0).abs() < 1e-9);
    assert_eq!(ellipse[1..], [0.0, 0.0]);
    let inside = closest_primitive([0.0; 3], [1.0; 3], 3).unwrap();
    assert_eq!(inside, [0.0; 3]);
    let wedge = closest_primitive([0.0, 2.0, -2.0], [1.0; 3], 3).unwrap();
    assert!(wedge.iter().all(|v| v.is_finite()));
}

#[test]
fn swept_oriented_box_reports_first_contact_and_surface_normal() {
    let start = identity();
    let mut target = identity();
    target.position = [5.0, 0.0, 0.0];
    let hit = sweep_box_box(&start, [1.0; 3], [1.0, 0.0, 0.0], 10.0, &target, [1.0; 3]).unwrap();
    assert!((hit.0 - 3.0).abs() < 1e-9);
    assert_eq!(hit.1, [-1.0, 0.0, 0.0]);
    assert!((hit.2[0] - 4.0).abs() < 1e-9);
    assert!(sweep_box_box(&start, [1.0; 3], [1.0, 0.0, 0.0], 2.99, &target, [1.0; 3]).is_none());
}

#[test]
fn gjk_block_sweep_hits_sphere_target_at_exact_axis_contact() {
    let moving = identity();
    let mut target = identity();
    target.position = [5.0, 0.0, 0.0];
    let moving_axes = super::axes(&moving);
    let hit = cast_convex(
        [1.0, 0.0, 0.0],
        10.0,
        |axis| add3(moving.position, box_support(moving_axes, [1.0; 3], axis)),
        |axis| primitive_world_support(&target, [1.0; 3], 0, axis),
        &mut 0,
    )
    .unwrap()
    .unwrap();
    assert!((hit.distance - 3.0).abs() < 1e-7);
    assert!((hit.point[0] - 4.0).abs() < 1e-7);
    assert!(hit.normal[0] < -0.99);
}

#[test]
fn gjk_sphere_sweep_hits_decoded_triangle_surface() {
    let triangle = [[5.0, -2.0, -2.0], [5.0, 2.0, -2.0], [5.0, 0.0, 2.0]];
    let origin = [0.0, 0.0, 0.0];
    let radius = 1.0;
    let hit = cast_convex(
        [1.0, 0.0, 0.0],
        10.0,
        |axis| add3(origin, super::scale3(axis, radius)),
        |axis| {
            *triangle
                .iter()
                .max_by(|a, b| super::dot3(**a, axis).total_cmp(&super::dot3(**b, axis)))
                .unwrap()
        },
        &mut 0,
    )
    .unwrap()
    .unwrap();
    assert!((hit.distance - 4.0).abs() < 1e-7);
    assert!((hit.point[0] - 5.0).abs() < 1e-7);
    assert!(hit.normal[0] < -0.99);
}

#[test]
fn gjk_sphere_sweep_hits_occupied_terrain_cell_and_skips_water() {
    let grid = json!({
        "origin":[0,0,0],
        "cell_size":[2,2,2],
        "dimensions":[1,1,1],
        "occupancy":[true],
        "materials":[{"$enum":{"type":"Material","value":256}}]
    });
    let origin = [-5.0, 1.0, 1.0];
    let hit = super::cast_voxels(
        &grid,
        [1.0, 0.0, 0.0],
        10.0,
        |axis| add3(origin, super::scale3(axis, 1.0)),
        false,
        &mut 0,
    )
    .unwrap()
    .unwrap();
    assert!((hit.0.distance - 4.0).abs() < 1e-7);
    assert_eq!(hit.1.unwrap()["$enum"]["value"], 256);

    let water = json!({
        "origin":[0,0,0],
        "cell_size":[2,2,2],
        "dimensions":[1,1,1],
        "occupancy":[true],
        "materials":[{"$enum":{"type":"Material","value":2048}}]
    });
    assert!(super::cast_voxels(
        &water,
        [1.0, 0.0, 0.0],
        10.0,
        |axis| add3(origin, super::scale3(axis, 1.0)),
        true,
        &mut 0,
    )
    .unwrap()
    .is_none());
}

fn assembly_snapshot() -> serde_json::Value {
    let frame = |x: i32| json!({"$cframe":{"position":[x,0,0],"rotation":[1,0,0,0,1,0,0,0,1]}});
    let part =
        |id: &str, name: &str, size: [i32; 3], x: i32, root_priority: i32, massless: bool| {
            json!({
                "id":id,
                "class_name":"Part",
                "name":name,
                "parent":"ws",
                "server_owned":false,
                "properties":{
                    "Size":{"$vector3":size},
                    "CFrame":frame(x),
                    "Shape":{"$enum":{"type":"PartType","value":1}},
                    "Material":{"$enum":{"type":"Material","value":256}},
                    "CustomPhysicalProperties":{"$physical_properties":[1.0,0.3,0.5,1.0,1.0]},
                    "Anchored":false,
                    "Massless":massless,
                    "RootPriority":root_priority,
                    "CanQuery":true,
                    "CanCollide":true
                }
            })
        };
    json!({
        "version":1,
        "sequence":0,
        "nodes":[
            {"id":"ws","class_name":"Workspace","name":"Workspace","parent":null},
            part("p1","root candidate",[2,2,2],0,0,false),
            part("p2","massless candidate",[1,1,1],4,10,true),
            part("p3","separate",[3,3,3],20,0,false),
            {
                "id":"weld",
                "class_name":"WeldConstraint",
                "name":"WeldConstraint",
                "parent":"ws",
                "server_owned":false,
                "properties":{"Part0":{"$ref":"p1"},"Part1":{"$ref":"p2"},"Enabled":true}
            }
        ]
    })
}

#[test]
fn assembly_queries_follow_connections_disconnection_and_massless_root_rules() {
    let snapshot = assembly_snapshot();
    let world = World::from_snapshot(&snapshot, None).unwrap();
    let world: WorldRef = Rc::new(RefCell::new(world));

    // The non-massless p1 wins before RootPriority is considered, so p2 is
    // excluded from the assembly total.
    let mass = super::mass_assembly_value(&world, "p1", "AssemblyMass").unwrap();
    assert_eq!(mass, json!(8.0));
    let center = super::mass_assembly_value(&world, "p1", "AssemblyCenterOfMass").unwrap();
    assert_eq!(center, json!({"$vector3":[0.0, 0.0, 0.0]}));

    // If every member is Massless, RootPriority picks p2. The root remains
    // included even though it is Massless; the other member is excluded.
    world
        .borrow_mut()
        .nodes
        .get_mut("p1")
        .unwrap()
        .properties
        .insert("Massless".into(), json!(true));
    assert_eq!(
        super::mass_assembly_value(&world, "p1", "AssemblyMass").unwrap(),
        json!(1.0)
    );
    assert_eq!(
        super::mass_assembly_value(&world, "p1", "AssemblyCenterOfMass").unwrap(),
        json!({"$vector3":[4.0, 0.0, 0.0]})
    );

    // Two contributing bodies use the mass-weighted center, independent of
    // which member supplied the property lookup.
    for id in ["p1", "p2"] {
        world
            .borrow_mut()
            .nodes
            .get_mut(id)
            .unwrap()
            .properties
            .insert("Massless".into(), json!(false));
    }
    assert_eq!(
        super::mass_assembly_value(&world, "p2", "AssemblyMass").unwrap(),
        json!(9.0)
    );
    let weighted = super::mass_assembly_value(&world, "p2", "AssemblyCenterOfMass").unwrap();
    assert!((weighted["$vector3"][0].as_f64().unwrap() - 4.0 / 9.0).abs() < 1e-6);

    // The unrelated p3 is its own assembly and the now-disabled joint no
    // longer contributes p2 to p1's assembly.
    assert_eq!(
        super::mass_assembly_value(&world, "p3", "AssemblyMass").unwrap(),
        json!(27.0)
    );
    // Use the real mutation boundary so connectivity observers and caches see
    // the edit, just as they do for a script property assignment.
    let lua = mlua::Lua::new();
    crate::rust_host::install_bindings(&lua, &world).unwrap();
    crate::rust_host::world::set_property(&lua, &world, "weld", "Enabled", json!(false)).unwrap();
    assert_eq!(
        super::mass_assembly_value(&world, "p1", "AssemblyMass").unwrap(),
        json!(8.0)
    );
}

#[test]
fn assembly_query_reports_an_invalidated_joint_endpoint() {
    let snapshot = assembly_snapshot();
    let world = World::from_snapshot(&snapshot, None).unwrap();
    let world: WorldRef = Rc::new(RefCell::new(world));
    world
        .borrow_mut()
        .nodes
        .get_mut("weld")
        .unwrap()
        .properties
        .insert("Part1".into(), json!({"$ref":"missing-part"}));
    let error = super::mass_assembly_value(&world, "p1", "AssemblyMass")
        .unwrap_err()
        .to_string();
    assert!(error.contains("joint endpoint is unresolved"));
}

#[test]
fn anchored_assembly_has_infinite_mass_and_anchored_member_center() {
    let snapshot = assembly_snapshot();
    let world = World::from_snapshot(&snapshot, None).unwrap();
    let world: WorldRef = Rc::new(RefCell::new(world));
    world
        .borrow_mut()
        .nodes
        .get_mut("p2")
        .unwrap()
        .properties
        .insert("Anchored".into(), json!(true));
    assert_eq!(
        super::mass_assembly_value(&world, "p1", "AssemblyMass").unwrap(),
        json!({"$number":"inf"})
    );
    assert_eq!(
        super::mass_assembly_value(&world, "p1", "AssemblyCenterOfMass").unwrap(),
        json!({"$vector3":[4.0, 0.0, 0.0]})
    );
}

#[test]
fn instance_new_part_mass_uses_typed_shape_and_material_defaults() {
    let snapshot = json!({
        "version":1,
        "sequence":0,
        "services":{"Workspace":"ws"},
        "nodes":[
            {"id":"game","class_name":"DataModel","name":"game","parent":null},
            {"id":"ws","class_name":"Workspace","name":"Workspace","parent":"game"}
        ]
    });
    let world = World::from_snapshot(&snapshot, None).unwrap();
    let world: WorldRef = Rc::new(RefCell::new(world));
    let lua = mlua::Lua::new();
    super::super::numeric::install(&lua).unwrap();
    super::super::enums::install(&lua).unwrap();
    super::super::signals::install(&lua, &world).unwrap();
    super::world::install(&lua, &world).unwrap();
    super::install(&lua, &world).unwrap();

    let result: bool = lua
        .load(
            r#"
        local part=Instance.new("Part", workspace)
        part.Size=Vector3.new(2,2,2)
        assert(part.Shape==Enum.PartType.Block)
        assert(part.Material==Enum.Material.Plastic)
        assert(math.abs(part:GetMass()-5.6)<1e-5)

        part.Shape=Enum.PartType.Ball
        assert(math.abs(part:GetMass()-(math.pi*8/6*0.7))<1e-5)
        part.Shape=Enum.PartType.Block
        part.Material=Enum.Material.Metal
        assert(math.abs(part:GetMass()-62.8)<1e-5)

        part:ResetPropertyToDefault("Shape")
        part:ResetPropertyToDefault("Material")
        assert(part.Shape==Enum.PartType.Block)
        assert(part.Material==Enum.Material.Plastic)
        assert(math.abs(part:GetMass()-5.6)<1e-5)
        return true
    "#,
        )
        .eval()
        .unwrap();
    assert!(result);
}

#[test]
fn voxel_ray_returns_cell_face_and_material_and_ignore_water_skips() {
    let grid = json!({"origin":[0,0,0],"cell_size":[2,2,2],"dimensions":[1,1,1],"occupancy":[true],"materials":[{"$enum":{"type":"Material","value":256}}]});
    let mut work = 0;
    let hit = super::ray_voxel_grid(
        &grid,
        [-5.0, 1.0, 1.0],
        [1.0, 0.0, 0.0],
        10.0,
        false,
        &mut work,
    )
    .unwrap()
    .unwrap();
    assert!((hit.0 - 5.0).abs() < 1e-9);
    assert_eq!(hit.1, [-1.0, 0.0, 0.0]);
    assert_eq!(hit.2["$enum"]["value"], 256);

    let water = json!({"origin":[0,0,0],"cell_size":[2,2,2],"dimensions":[1,1,1],"occupancy":[true],"materials":[{"$enum":{"type":"Material","value":2048}}]});
    assert!(super::ray_voxel_grid(
        &water,
        [-5.0, 1.0, 1.0],
        [1.0, 0.0, 0.0],
        10.0,
        true,
        &mut work
    )
    .unwrap()
    .is_none());
}

#[test]
fn mesh_vertices_follow_local_part_pose_and_size_edits() {
    let snapshot = json!({"version":1,"sequence":0,"nodes":[{"id":"ws","class_name":"Workspace","name":"Workspace","parent":null},{"id":"mesh","class_name":"MeshPart","name":"MeshPart","parent":"ws"}]});
    let mut world = World::from_snapshot(&snapshot, None).unwrap();
    let identity_cf = json!({"$cframe":{"position":[0,0,0],"rotation":[1,0,0,0,1,0,0,0,1]}});
    let node = world.nodes.get_mut("mesh").unwrap();
    node.properties.insert("CFrame".into(), identity_cf);
    node.properties
        .insert("Size".into(), json!({"$vector3":[2,2,2]}));
    node.local_overrides.insert(
        "CFrame".into(),
        json!({"$cframe":{"position":[10,0,0],"rotation":[1,0,0,0,1,0,0,0,1]}}),
    );
    node.local_overrides
        .insert("Size".into(), json!({"$vector3":[4,2,2]}));
    let world: WorldRef = Rc::new(RefCell::new(world));
    let points = super::mesh_world_points(&world, "mesh", &[json!([1, 0, 0])]).unwrap();
    assert_eq!(points, vec![[12.0, 0.0, 0.0]]);
}

#[test]
fn legacy_ray_apis_return_hit_part_position_and_normal() -> mlua::Result<()> {
    let lua = mlua::Lua::new();
    let snapshot = json!({"version":1,"sequence":0,"services":{"Workspace":"ws"},"nodes":[
        {"id":"game","class_name":"DataModel","name":"game"},
        {"id":"ws","class_name":"Workspace","name":"Workspace","parent":"game","properties":{},"server_owned":true},
        {"id":"floor","class_name":"Part","name":"Floor","parent":"ws","properties":{
            "CFrame":{"$cframe":{"position":[0,0,0],"rotation":[1,0,0,0,1,0,0,0,1]}},
            "Size":{"$vector3":[100,1,100]},"Material":{"$enum":{"type":"Material","name":"Plastic","value":256}}},"server_owned":true}
    ]});
    let world: WorldRef = Rc::new(RefCell::new(World::from_snapshot(&snapshot, None).unwrap()));
    super::super::install_bindings(&lua, &world)?;
    lua.globals().set("ws", super::world::instance(&lua, &world, "ws")?)?;
    let (part, pos, normal): (mlua::Value, mlua::Value, mlua::Value) = lua
        .load(
            r#"
            local ray = Ray.new(Vector3.new(0, 10, 0), Vector3.new(0, -20, 0))
            return ws:FindPartOnRay(ray)
        "#,
        )
        .eval()?;
    let mlua::Value::UserData(part) = part else {
        panic!("expected a hit part");
    };
    assert_eq!(
        super::world::instance_id(&mlua::Value::UserData(part)).unwrap(),
        "floor"
    );
    let mlua::Value::Vector(pos) = pos else {
        panic!("expected a hit position");
    };
    assert!((pos.y() - 0.5).abs() < 1e-3, "{pos:?}");
    let mlua::Value::Vector(normal) = normal else {
        panic!("expected a hit normal");
    };
    assert!((normal.y() - 1.0).abs() < 1e-3, "{normal:?}");
    Ok(())
}

fn spatial_test_world(extra_nodes: Vec<serde_json::Value>) -> (mlua::Lua, WorldRef) {
    let mut nodes = vec![
        json!({"id":"game","class_name":"DataModel","name":"game","parent":null}),
        json!({
            "id":"ws",
            "class_name":"Workspace",
            "name":"Workspace",
            "parent":"game",
            "server_owned":true,
            "properties":{
                "CollisionGroups":"Default^0^1\\Ghost^1^2"
            }
        }),
        json!({
            "id":"rs",
            "class_name":"ReplicatedStorage",
            "name":"ReplicatedStorage",
            "parent":"game",
            "server_owned":true,
            "properties":{}
        }),
    ];
    nodes.extend(extra_nodes);
    let snapshot = json!({
        "version":1,
        "sequence":0,
        "services":{"Workspace":"ws","ReplicatedStorage":"rs"},
        "nodes":nodes
    });
    let world: WorldRef = Rc::new(RefCell::new(World::from_snapshot(&snapshot, None).unwrap()));
    let lua = mlua::Lua::new();
    super::super::install_bindings(&lua, &world).unwrap();
    (lua, world)
}

#[test]
fn blockcast_sweeps_oriented_boxes_against_primitives_meshes_and_terrain() -> mlua::Result<()> {
    let cube_vertices = [
        [-1.0, -1.0, -1.0],
        [1.0, -1.0, -1.0],
        [1.0, 1.0, -1.0],
        [-1.0, 1.0, -1.0],
        [-1.0, -1.0, 1.0],
        [1.0, -1.0, 1.0],
        [1.0, 1.0, 1.0],
        [-1.0, 1.0, 1.0],
    ]
    .map(|v| [20.0 + v[0] * 2.0, v[1] * 2.0, v[2] * 2.0])
    .to_vec();
    let cube_faces = vec![
        [0, 2, 1],
        [0, 3, 2],
        [4, 5, 6],
        [4, 6, 7],
        [0, 1, 5],
        [0, 5, 4],
        [3, 7, 6],
        [3, 6, 2],
        [0, 4, 7],
        [0, 7, 3],
        [1, 2, 6],
        [1, 6, 5],
    ];
    let (lua, _world) = spatial_test_world(vec![
        json!({
            "id":"mesh",
            "class_name":"MeshPart",
            "name":"MeshWall",
            "parent":"ws",
            "server_owned":true,
            "properties":{
                "CFrame":{"$cframe":{"position":[20,0,0],"rotation":[1,0,0,0,1,0,0,0,1]}},
                "Size":{"$vector3":[4,4,4]},
                "Material":{"$enum":{"type":"Material","name":"Metal","value":1088}},
                "CanCollide":true,
                "CanQuery":true,
                "Anchored":true,
                "CollisionGeometry":{"kind":"triangle_mesh","vertices":cube_vertices,"triangles":cube_faces}
            }
        }),
        json!({
            "id":"terrain",
            "class_name":"Terrain",
            "name":"Terrain",
            "parent":"ws",
            "server_owned":true,
            "properties":{
                "CollisionGeometry":{
                    "kind":"voxel_grid",
                    "origin":[30,-2,-2],
                    "cell_size":[2,4,4],
                    "dimensions":[2,1,1],
                    "occupancy":[true,true],
                    "materials":[2048,256]
                }
            }
        }),
    ]);

    let ok: bool = lua
        .load(
            r#"
            local function near(a, b, eps)
                assert(math.abs(a - b) < (eps or 1e-4), tostring(a) .. " ~= " .. tostring(b))
            end

            local box = Instance.new("Part", workspace)
            box.Anchored = true
            box.Size = Vector3.new(2, 6, 6)
            box.CFrame = CFrame.new(10, 0, 0)
            box.Material = Enum.Material.Concrete

            -- Axis-aligned OBB sweep
            local hit = workspace:Blockcast(CFrame.new(0, 0, 0), Vector3.new(2, 2, 2), Vector3.new(15, 0, 0))
            assert(hit ~= nil and typeof(hit) == "RaycastResult")
            assert(hit.Instance == box)
            near(hit.Distance, 8.0)
            near(hit.Position.X, 9.0)
            near(hit.Normal.X, -1.0)
            assert(hit.Material == Enum.Material.Concrete)

            -- 45-degree rotated OBB sweep extends further along X by sqrt(2)*half
            local angle = math.pi / 4
            local rotHit = workspace:Blockcast(
                CFrame.Angles(0, 0, angle),
                Vector3.new(4, 2, 2),
                Vector3.new(15, 0, 0)
            )
            assert(rotHit ~= nil and rotHit.Instance == box)
            local expectedRot = 9.0 - (2.0 * math.cos(angle) + 1.0 * math.sin(angle))
            near(rotHit.Distance, expectedRot, 1e-4)
            near(rotHit.Normal.X, -1.0, 1e-4)

            -- Zero-length direction and miss return nil
            assert(workspace:Blockcast(CFrame.new(0, 0, 0), Vector3.new(2, 2, 2), Vector3.zero) == nil)
            assert(workspace:Blockcast(CFrame.new(0, 0, 0), Vector3.new(2, 2, 2), Vector3.new(-10, 0, 0)) == nil)

            -- Initial overlap with box is ignored, continuing on to hit MeshWall at x=18 (center 20, half 2)
            local pastBox = workspace:Blockcast(CFrame.new(10, 0, 0), Vector3.new(2, 2, 2), Vector3.new(20, 0, 0))
            assert(pastBox ~= nil and pastBox.Instance == workspace.MeshWall)
            near(pastBox.Distance, 7.0)
            assert(pastBox.Material == Enum.Material.Metal)

            -- Starting inside closed MeshWall ignores its exit faces and hits Terrain water at x=30 (or solid at x=32 with IgnoreWater)
            local waterHit = workspace:Blockcast(CFrame.new(20, 0, 0), Vector3.new(2, 2, 2), Vector3.new(20, 0, 0))
            assert(waterHit ~= nil and waterHit.Instance == workspace.Terrain)
            near(waterHit.Distance, 9.0)
            assert(waterHit.Material == Enum.Material.Water)

            local ignoreWater = RaycastParams.new()
            ignoreWater.IgnoreWater = true
            local solidHit = workspace:Blockcast(CFrame.new(20, 0, 0), Vector3.new(2, 2, 2), Vector3.new(20, 0, 0), ignoreWater)
            assert(solidHit ~= nil and solidHit.Instance == workspace.Terrain)
            near(solidHit.Distance, 11.0)
            assert(solidHit.Material == Enum.Material.Plastic)

            -- Argument validation
            assert(not pcall(function() workspace:Blockcast(Vector3.zero, Vector3.one, Vector3.xAxis) end))
            assert(not pcall(function() workspace:Blockcast(CFrame.identity, Vector3.new(-1, 2, 2), Vector3.xAxis) end))
            assert(not pcall(function() workspace:Blockcast(CFrame.identity, Vector3.new(513, 2, 2), Vector3.xAxis) end))
            assert(not pcall(function() workspace:Blockcast(CFrame.identity, Vector3.one, Vector3.new(1025, 0, 0)) end))
            assert(not pcall(function() workspace:Blockcast(CFrame.identity, Vector3.one, Vector3.xAxis, OverlapParams.new()) end))
            return true
        "#,
        )
        .eval()?;
    assert!(ok);
    Ok(())
}

#[test]
fn spherecast_supports_zero_and_positive_radii_oblique_contacts_and_terrain() -> mlua::Result<()> {
    let (lua, _world) = spatial_test_world(vec![json!({
        "id":"terrain",
        "class_name":"Terrain",
        "name":"Terrain",
        "parent":"ws",
        "server_owned":true,
        "properties":{
            "CollisionGeometry":{
                "kind":"voxel_grid",
                "origin":[20,-2,-2],
                "cell_size":[2,4,4],
                "dimensions":[2,1,1],
                "occupancy":[true,true],
                "materials":[2048,1280]
            }
        }
    })]);

    let ok: bool = lua
        .load(
            r#"
            local function near(a, b, eps)
                assert(math.abs(a - b) < (eps or 1e-4), tostring(a) .. " ~= " .. tostring(b))
            end

            local wall = Instance.new("Part", workspace)
            wall.Anchored = true
            wall.Size = Vector3.new(2, 8, 8)
            wall.CFrame = CFrame.new(10, 0, 0)
            wall.Material = Enum.Material.Glass

            -- Zero radius (radius == 0) is valid and acts as an exact point sweep with true surface normal
            local zeroHit = workspace:Spherecast(Vector3.new(0, 1.5, -1.0), 0, Vector3.new(15, 0, 0))
            assert(zeroHit ~= nil and zeroHit.Instance == wall)
            near(zeroHit.Distance, 9.0)
            near(zeroHit.Position.X, 9.0)
            near(zeroHit.Position.Y, 1.5)
            near(zeroHit.Position.Z, -1.0)
            near(zeroHit.Normal.X, -1.0)
            near(zeroHit.Normal.Y, 0.0)
            assert(zeroHit.Material == Enum.Material.Glass)

            -- Positive radius hits earlier by radius along normal
            local sphereHit = workspace:Spherecast(Vector3.new(0, 0, 0), 1.5, Vector3.new(15, 0, 0))
            assert(sphereHit ~= nil and sphereHit.Instance == wall)
            near(sphereHit.Distance, 7.5)
            near(sphereHit.Position.X, 9.0)
            near(sphereHit.Normal.X, -1.0)

            -- Oblique sphere-vs-sphere contact matches analytical quadratic distance
            wall:Destroy()
            local ball = Instance.new("Part", workspace)
            ball.Anchored = true
            ball.Shape = Enum.PartType.Ball
            ball.Size = Vector3.new(4, 4, 4) -- radius 2
            ball.CFrame = CFrame.new(10, 1.8, 0)
            -- Moving sphere radius 1 along +X from origin: (t - 10)^2 + 1.8^2 = (1 + 2)^2 = 9
            local expected = 10.0 - math.sqrt(9.0 - 1.8 * 1.8)
            local oblique = workspace:Spherecast(Vector3.zero, 1.0, Vector3.new(15, 0, 0))
            assert(oblique ~= nil and oblique.Instance == ball)
            near(oblique.Distance, expected, 1e-4)
            near(oblique.Normal.Magnitude, 1.0, 1e-4)

            -- Initial overlap is skipped; Terrain water vs IgnoreWater works
            local p = RaycastParams.new()
            p.FilterType = Enum.RaycastFilterType.Exclude
            p.FilterDescendantsInstances = {ball}
            local wHit = workspace:Spherecast(Vector3.new(15, 0, 0), 1.0, Vector3.new(15, 0, 0), p)
            assert(wHit ~= nil and wHit.Instance == workspace.Terrain)
            near(wHit.Distance, 4.0)
            assert(wHit.Material == Enum.Material.Water)

            p.IgnoreWater = true
            local sHit = workspace:Spherecast(Vector3.new(15, 0, 0), 1.0, Vector3.new(15, 0, 0), p)
            assert(sHit ~= nil and sHit.Instance == workspace.Terrain)
            near(sHit.Distance, 6.0)

            -- Validation rejects negative, NaN, infinite, >256 radii and wrong param types
            assert(not pcall(function() workspace:Spherecast(Vector3.zero, -0.001, Vector3.xAxis) end))
            assert(not pcall(function() workspace:Spherecast(Vector3.zero, 256.1, Vector3.xAxis) end))
            assert(not pcall(function() workspace:Spherecast(Vector3.zero, 0/0, Vector3.xAxis) end))
            assert(not pcall(function() workspace:Spherecast(Vector3.zero, math.huge, Vector3.xAxis) end))
            assert(not pcall(function() workspace:Spherecast(Vector3.zero, "1", Vector3.xAxis) end))
            assert(not pcall(function() workspace:Spherecast(Vector3.zero, 1, Vector3.xAxis, OverlapParams.new()) end))
            return true
        "#,
        )
        .eval()?;
    assert!(ok);
    Ok(())
}

#[test]
fn raycast_params_filtering_applies_to_blockcast_spherecast_and_raycast() -> mlua::Result<()> {
    let (lua, _world) = spatial_test_world(vec![]);
    let ok: bool = lua
        .load(
            r#"
            local folder = Instance.new("Folder", workspace)
            local first = Instance.new("Part", folder)
            first.Anchored = true
            first.Size = Vector3.new(2, 4, 4)
            first.CFrame = CFrame.new(6, 0, 0)

            local nonCollide = Instance.new("Part", workspace)
            nonCollide.Anchored = true
            nonCollide.Size = Vector3.new(2, 4, 4)
            nonCollide.CFrame = CFrame.new(10, 0, 0)
            nonCollide.CanCollide = false
            nonCollide.CanQuery = true

            local queryOff = Instance.new("Part", workspace)
            queryOff.Anchored = true
            queryOff.Size = Vector3.new(2, 4, 4)
            queryOff.CFrame = CFrame.new(14, 0, 0)
            queryOff.CanCollide = false
            queryOff.CanQuery = false

            local ghost = Instance.new("Part", workspace)
            ghost.Anchored = true
            ghost.Size = Vector3.new(2, 4, 4)
            ghost.CFrame = CFrame.new(18, 0, 0)
            ghost.CollisionGroup = "Ghost"

            local dir = Vector3.new(25, 0, 0)
            local function castAll(params)
                local r = workspace:Raycast(Vector3.zero, dir, params)
                local b = workspace:Blockcast(CFrame.identity, Vector3.new(1, 1, 1), dir, params)
                local s = workspace:Spherecast(Vector3.zero, 0.5, dir, params)
                assert((r and r.Instance) == (b and b.Instance))
                assert((r and r.Instance) == (s and s.Instance))
                return r and r.Instance or nil
            end

            -- Default hits `first`
            assert(castAll(nil) == first)

            -- Exclude folder skips `first` and hits `nonCollide` (CanQuery=true, RespectCanCollide=false)
            local p = RaycastParams.new()
            p.FilterType = Enum.RaycastFilterType.Exclude
            p.FilterDescendantsInstances = {folder}
            assert(castAll(p) == nonCollide)

            -- RespectCanCollide=true skips `nonCollide` (CanCollide=false) and `queryOff`, and `ghost` doesn't collide with Default -> nil
            p.RespectCanCollide = true
            assert(castAll(p) == nil)

            -- CollisionGroup="Ghost" hits `ghost`
            p.RespectCanCollide = false
            p:AddToFilter(nonCollide)
            p.CollisionGroup = "Ghost"
            assert(castAll(p) == ghost)

            -- BruteForceAllSlow=true hits `queryOff` despite CanCollide=false, CanQuery=false, and CollisionGroup mismatch, while still honoring Exclude filter!
            p.CollisionGroup = "Default"
            p.BruteForceAllSlow = true
            assert(castAll(p) == queryOff)

            -- FilterType.Include restricts strictly to descendants of FilterDescendantsInstances
            local inc = RaycastParams.new()
            inc.FilterType = Enum.RaycastFilterType.Include
            inc.FilterDescendantsInstances = {nonCollide}
            assert(castAll(inc) == nonCollide)
            return true
        "#,
        )
        .eval()?;
    assert!(ok);
    Ok(())
}

#[test]
fn are_parts_touching_others_handles_flush_contacts_tolerance_and_part_list() -> mlua::Result<()> {
    let (lua, _world) = spatial_test_world(vec![]);
    let ok: bool = lua
        .load(
            r#"
            local a = Instance.new("Part", workspace)
            a.Anchored = true
            a.Size = Vector3.new(2, 2, 2)
            a.CFrame = CFrame.new(0, 0, 0)

            local b = Instance.new("Part", workspace)
            b.Anchored = true
            b.Size = Vector3.new(2, 2, 2)
            b.CFrame = CFrame.new(5, 0, 0)

            -- Separated parts do not touch
            assert(workspace:ArePartsTouchingOthers({}) == false)
            assert(workspace:ArePartsTouchingOthers({a}) == false)

            -- Flush face-resting parts (x in [-1,1] and [1,3]) are NOT counted with default 1e-4 tolerance
            b.CFrame = CFrame.new(2, 0, 0)
            assert(workspace:ArePartsTouchingOthers({a}) == false)

            -- Micro-overlap of 5e-5 (< 1e-4 default) is ignored by default, but detected when overlapIgnored = 1e-5 or 0
            b.CFrame = CFrame.new(2 - 5e-5, 0, 0)
            assert(workspace:ArePartsTouchingOthers({a}) == false)
            assert(workspace:ArePartsTouchingOthers({a}, 1e-5) == true)
            assert(workspace:ArePartsTouchingOthers({a}, 0) == true)

            -- Deeper overlap of 0.05 (> 1e-4) is detected by default, but ignored when overlapIgnored = 0.1
            b.CFrame = CFrame.new(1.95, 0, 0)
            assert(workspace:ArePartsTouchingOthers({a}) == true)
            assert(workspace:ArePartsTouchingOthers({a}, 0.1) == false)

            -- Mutual overlap strictly inside partList is NOT touching "others"
            assert(workspace:ArePartsTouchingOthers({a, b}) == false)

            -- Adding an outside overlapping part c makes {a, b} return true (even if CanCollide=false)
            local c = Instance.new("Part", workspace)
            c.Anchored = true
            c.CanCollide = false
            c.CanQuery = false
            c.Size = Vector3.new(2, 2, 2)
            c.CFrame = CFrame.new(2.9, 0, 0) -- overlaps b at [0.95, 2.95] vs [1.9, 3.9] by 1.05 studs
            assert(workspace:ArePartsTouchingOthers({a, b}) == true)
            c:Destroy()

            -- Two WedgeParts kissing flush along their 45-degree sloped hypotenuse are not falsely counted
            a:Destroy()
            b:Destroy()
            local w1 = Instance.new("WedgePart", workspace)
            w1.Anchored = true
            w1.Size = Vector3.new(2, 2, 2)
            w1.CFrame = CFrame.identity
            local w2 = Instance.new("WedgePart", workspace)
            w2.Anchored = true
            w2.Size = Vector3.new(2, 2, 2)
            -- Rotate 180 degrees around X so its sloped face kisses w1's sloped face along y = z
            w2.CFrame = CFrame.Angles(math.pi, 0, 0)
            assert(workspace:ArePartsTouchingOthers({w1}) == false)
            w2.CFrame = CFrame.new(0, -0.05, 0.05) * CFrame.Angles(math.pi, 0, 0)
            assert(workspace:ArePartsTouchingOthers({w1}) == true)

            -- Non-BasePart instances in partList are ignored; invalid arguments error
            local folder = Instance.new("Folder", workspace)
            assert(workspace:ArePartsTouchingOthers({folder}) == false)
            assert(not pcall(function() workspace:ArePartsTouchingOthers("bad") end))
            assert(not pcall(function() workspace:ArePartsTouchingOthers({w1}, -0.01) end))
            assert(not pcall(function() workspace:ArePartsTouchingOthers({w1}, 0/0) end))
            assert(not pcall(function() workspace:ArePartsTouchingOthers({[1] = w1, [3] = w2}) end))
            return true
        "#,
        )
        .eval()?;
    assert!(ok);
    Ok(())
}

#[test]
fn world_model_spatial_queries_are_isolated_across_all_world_root_methods() -> mlua::Result<()> {
    let (lua, _world) = spatial_test_world(vec![]);
    let ok: bool = lua
        .load(
            r#"
            -- Populate Workspace and ReplicatedStorage with parts at the exact same coordinates
            local wsPart = Instance.new("Part", workspace)
            wsPart.Anchored = true
            wsPart.Size = Vector3.new(4, 4, 4)
            wsPart.CFrame = CFrame.new(8, 0, 0)

            local rsPart = Instance.new("Part", game:GetService("ReplicatedStorage"))
            rsPart.Anchored = true
            rsPart.Size = Vector3.new(4, 4, 4)
            rsPart.CFrame = CFrame.new(8, 0, 0)

            -- 1) Unparented WorldModel (`Instance.new("WorldModel")`)
            local wm = Instance.new("WorldModel")
            local wmSource = Instance.new("Part", wm)
            wmSource.Anchored = true
            wmSource.Size = Vector3.new(2, 2, 2)
            wmSource.CFrame = CFrame.new(0, 0, 0)

            local subFolder = Instance.new("Folder", wm)
            local wmTarget = Instance.new("Part", subFolder)
            wmTarget.Anchored = true
            wmTarget.Size = Vector3.new(2, 2, 2)
            wmTarget.CFrame = CFrame.new(8, 0, 0)

            -- Nested WorldModel inside `wm`: its descendants belong ONLY to `nested`, NOT `wm`!
            local nested = Instance.new("WorldModel", wm)
            local nestedPart = Instance.new("Part", nested)
            nestedPart.Anchored = true
            nestedPart.Size = Vector3.new(2, 2, 2)
            nestedPart.CFrame = CFrame.new(4, 0, 0)

            -- Raycast, Blockcast, Spherecast, Shapecast on `wm` hit `wmTarget` at x=8 (ignoring `nestedPart` at x=4 and `wsPart`)
            local exclSource = RaycastParams.new()
            exclSource.FilterType = Enum.RaycastFilterType.Exclude
            exclSource.FilterDescendantsInstances = {wmSource}

            local rayHit = wm:Raycast(Vector3.zero, Vector3.new(20, 0, 0), exclSource)
            assert(rayHit ~= nil and rayHit.Instance == wmTarget)

            local blockHit = wm:Blockcast(CFrame.identity, Vector3.new(2, 2, 2), Vector3.new(20, 0, 0), exclSource)
            assert(blockHit ~= nil and blockHit.Instance == wmTarget and math.abs(blockHit.Distance - 6.0) < 1e-4)

            local sphereHit = wm:Spherecast(Vector3.zero, 1.0, Vector3.new(20, 0, 0), exclSource)
            assert(sphereHit ~= nil and sphereHit.Instance == wmTarget and math.abs(sphereHit.Distance - 6.0) < 1e-4)

            local shapeHit = wm:Shapecast(wmSource, Vector3.new(20, 0, 0))
            assert(shapeHit ~= nil and shapeHit.Instance == wmTarget and math.abs(shapeHit.Distance - 6.0) < 1e-4)

            -- Meanwhile `nested` queries see ONLY `nestedPart`
            local nestedHit = nested:Blockcast(CFrame.identity, Vector3.new(1, 1, 1), Vector3.new(20, 0, 0))
            assert(nestedHit ~= nil and nestedHit.Instance == nestedPart)
            assert(#nested:GetPartBoundsInRadius(Vector3.new(6, 0, 0), 10) == 1)

            -- GetPartBoundsInBox and GetPartBoundsInRadius on `wm` return ONLY `wmSource` and `wmTarget`
            local inBox = wm:GetPartBoundsInBox(CFrame.new(4, 0, 0), Vector3.new(20, 10, 10))
            assert(#inBox == 2 and table.find(inBox, wmSource) ~= nil and table.find(inBox, wmTarget) ~= nil)

            local inRadius = wm:GetPartBoundsInRadius(Vector3.new(8, 0, 0), 3.0)
            assert(#inRadius == 1 and inRadius[1] == wmTarget)

            -- Move `wmTarget` to overlap `wmSource` (and note `wsPart` at x=8 does NOT touch anything in `wm`)
            assert(wm:ArePartsTouchingOthers({wmTarget}) == false)
            wmTarget.CFrame = CFrame.new(1.0, 0, 0)
            local inPart = wm:GetPartsInPart(wmSource)
            assert(#inPart == 1 and inPart[1] == wmTarget)
            assert(wm:ArePartsTouchingOthers({wmSource}) == true)
            assert(wm:ArePartsTouchingOthers({wmSource, wmTarget}) == false)
            assert(workspace:ArePartsTouchingOthers({wsPart}) == false)

            -- Legacy FindPartOnRayWithWhitelist & FindPartsInRegion3 on WorldModel stay scoped to `wm`
            local wlHit = wm:FindPartOnRayWithWhitelist(Ray.new(Vector3.new(-5, 0, 0), Vector3.new(20, 0, 0)), {wmTarget})
            assert(wlHit == wmTarget)
            local regionHits = wm:FindPartsInRegion3(Region3.new(Vector3.new(-5, -5, -5), Vector3.new(15, 5, 5)))
            assert(#regionHits == 2)

            -- WorldModel inherits Workspace collision groups so Ghost parts work inside WorldModel
            wmTarget.CollisionGroup = "Ghost"
            wmTarget.CFrame = CFrame.new(8, 0, 0)
            assert(wm:Spherecast(Vector3.zero, 0.5, Vector3.new(20, 0, 0), exclSource) == nil)
            exclSource.CollisionGroup = "Ghost"
            local ghostHit = wm:Spherecast(Vector3.zero, 0.5, Vector3.new(20, 0, 0), exclSource)
            assert(ghostHit ~= nil and ghostHit.Instance == wmTarget)

            -- Destroyed WorldModel rejects spatial queries
            wm:Destroy()
            assert(not pcall(function() wm:Raycast(Vector3.zero, Vector3.xAxis) end))
            assert(not pcall(function() wm:Blockcast(CFrame.identity, Vector3.one, Vector3.xAxis) end))
            assert(not pcall(function() wm:Spherecast(Vector3.zero, 1, Vector3.xAxis) end))
            assert(not pcall(function() wm:GetPartBoundsInBox(CFrame.identity, Vector3.one) end))
            assert(not pcall(function() wm:ArePartsTouchingOthers({}) end))
            return true
        "#,
        )
        .eval()?;
    assert!(ok);
    Ok(())
}

#[test]
fn terrain_coordinate_methods_prefer_solid_and_empty_boundary_cells() -> mlua::Result<()> {
    let (lua, world) = spatial_test_world(vec![]);
    let baseline_worlds = super::terrain_voxels::debug_store_world_count();
    let ok: bool = lua
        .load(
            r#"
            local terrain = workspace.Terrain
            assert(terrain ~= nil and terrain.ClassName == "Terrain" and terrain.Parent == workspace)
            assert(terrain:CountCells() == 0)

            -- Coordinate conversions on empty terrain allocate 0 sparse store entries
            assert(terrain:WorldToCell(Vector3.new(0, 0, 0)) == Vector3.new(0, 0, 0))
            assert(terrain:WorldToCell(Vector3.new(3.99, -0.01, 8.5)) == Vector3.new(0, -1, 2))
            assert(terrain:CellToWorld(2, -3, 4) == Vector3.new(8, -12, 16))
            assert(terrain:CellCenterToWorld(0, 0, 0) == Vector3.new(2, 2, 2))
            assert(terrain:CellCenterToWorld(2, -3, 4) == Vector3.new(10, -10, 18))

            -- Fill single cell (0, 0, 0) covering [0..4, 0..4, 0..4]
            terrain:FillBlock(CFrame.new(2, 2, 2), Vector3.new(4, 4, 4), Enum.Material.Grass)
            assert(terrain:CountCells() == 1)

            -- On +X boundary x = 4: exact cell is (1, 0, 0) [Air], boundary neighbor (0, 0, 0) is Solid
            assert(terrain:WorldToCell(Vector3.new(4, 2, 2)) == Vector3.new(1, 0, 0))
            assert(terrain:WorldToCellPreferSolid(Vector3.new(4, 2, 2)) == Vector3.new(0, 0, 0))
            assert(terrain:WorldToCellPreferEmpty(Vector3.new(4, 2, 2)) == Vector3.new(1, 0, 0))

            -- On -X boundary x = 0: exact cell is (0, 0, 0) [Solid], boundary neighbor (-1, 0, 0) is Empty
            assert(terrain:WorldToCell(Vector3.new(0, 2, 2)) == Vector3.new(0, 0, 0))
            assert(terrain:WorldToCellPreferSolid(Vector3.new(0, 2, 2)) == Vector3.new(0, 0, 0))
            assert(terrain:WorldToCellPreferEmpty(Vector3.new(0, 2, 2)) == Vector3.new(-1, 0, 0))

            -- Near +Y boundary y = 3.95 inside solid cell (0, 0, 0): PreferEmpty picks (0, 1, 0)
            assert(terrain:WorldToCellPreferEmpty(Vector3.new(2, 3.95, 2)) == Vector3.new(0, 1, 0))
            -- Deep interior (2, 2, 2) stays (0, 0, 0)
            assert(terrain:WorldToCellPreferEmpty(Vector3.new(2, 2, 2)) == Vector3.new(0, 0, 0))

            terrain:Clear()
            assert(terrain:CountCells() == 0)
            return true
        "#,
        )
        .eval()?;
    assert!(ok);
    assert_eq!(
        super::terrain_voxels::debug_store_world_count(),
        baseline_worlds,
        "Clear() must release the sparse world entry back to 0 B"
    );
    assert!(!super::terrain_has_sparse_voxels(&world, "__terrain__:ws"));
    Ok(())
}

#[test]
fn terrain_fill_shapes_read_write_voxels_replace_material_and_air_carving() -> mlua::Result<()> {
    let (lua, world) = spatial_test_world(vec![]);
    let ok: bool = lua
        .load(
            r#"
            local terrain = workspace.Terrain

            -- 1. FillBlock (grid-aligned 8x4x8 = 2x1x2 = 4 cells) + Air carving
            terrain:FillBlock(CFrame.new(4, 2, 4), Vector3.new(8, 4, 8), Enum.Material.Rock)
            assert(terrain:CountCells() == 4)
            terrain:FillBlock(CFrame.new(2, 2, 2), Vector3.new(4, 4, 4), Enum.Material.Air)
            assert(terrain:CountCells() == 3)

            -- 2. ReadVoxels returns 3D tables with .Size and exact materials/occupancies
            local region = Region3.new(Vector3.new(0, 0, 0), Vector3.new(8, 4, 8))
            local mats, occs = terrain:ReadVoxels(region, 4)
            assert(mats.Size == Vector3.new(2, 1, 2))
            assert(occs.Size == Vector3.new(2, 1, 2))
            assert(mats[1][1][1] == Enum.Material.Air and occs[1][1][1] == 0)
            assert(mats[2][1][1] == Enum.Material.Rock and math.abs(occs[2][1][1] - 1) < 1e-6)
            assert(mats[1][1][2] == Enum.Material.Rock and math.abs(occs[1][1][2] - 1) < 1e-6)
            assert(mats[2][1][2] == Enum.Material.Rock and math.abs(occs[2][1][2] - 1) < 1e-6)

            -- 3. WriteVoxels writes fractional occupancy & clears cells when Air or occupancy == 0
            mats[1][1][1] = Enum.Material.Sand
            occs[1][1][1] = 0.5
            mats[2][1][1] = Enum.Material.Air
            occs[2][1][1] = 1.0
            occs[1][1][2] = 0.0
            terrain:WriteVoxels(region, 4, mats, occs)
            assert(terrain:CountCells() == 2)

            local mats2, occs2 = terrain:ReadVoxels(region, 4)
            assert(mats2[1][1][1] == Enum.Material.Sand)
            assert(math.abs(occs2[1][1][1] - 0.5) < 0.01)
            assert(mats2[2][1][1] == Enum.Material.Air and occs2[2][1][1] == 0)
            assert(mats2[1][1][2] == Enum.Material.Air and occs2[1][1][2] == 0)
            assert(mats2[2][1][2] == Enum.Material.Rock and math.abs(occs2[2][1][2] - 1) < 1e-6)

            -- 4. ReplaceMaterial swaps Rock -> Grass, then Grass -> Air, and Air -> Slate
            terrain:ReplaceMaterial(region, 4, Enum.Material.Rock, Enum.Material.Grass)
            local mats3, _ = terrain:ReadVoxels(region, 4)
            assert(mats3[2][1][2] == Enum.Material.Grass)
            assert(mats3[1][1][1] == Enum.Material.Sand)

            terrain:ReplaceMaterial(region, 4, Enum.Material.Grass, Enum.Material.Air)
            assert(terrain:CountCells() == 1)

            terrain:Clear()
            assert(terrain:CountCells() == 0)

            -- 5. FillBall, FillCylinder, FillWedge, FillRegion
            terrain:FillBall(Vector3.new(20, 20, 20), 6, Enum.Material.Snow)
            local ballCells = terrain:CountCells()
            assert(ballCells > 4)
            local bm, bo = terrain:ReadVoxels(Region3.new(Vector3.new(20, 20, 20), Vector3.new(24, 24, 24)), 4)
            assert(bm[1][1][1] == Enum.Material.Snow and bo[1][1][1] > 0.9)

            terrain:Clear()
            terrain:FillCylinder(CFrame.new(2, 6, 2), 8, 2, Enum.Material.Concrete)
            assert(terrain:CountCells() >= 2)

            terrain:Clear()
            terrain:FillWedge(CFrame.new(2, 2, 2), Vector3.new(4, 4, 4), Enum.Material.Brick)
            assert(terrain:CountCells() == 1)
            local wm, wo = terrain:ReadVoxels(Region3.new(Vector3.zero, Vector3.new(4, 4, 4)), 4)
            assert(wm[1][1][1] == Enum.Material.Brick and wo[1][1][1] > 0.3 and wo[1][1][1] < 0.7)

            terrain:Clear()
            terrain:FillRegion(Region3.new(Vector3.new(0, 0, 0), Vector3.new(8, 8, 4)), 4, Enum.Material.Mud)
            assert(terrain:CountCells() == 4)

            -- Resolution != 4 and oversize ReadVoxels (> 32768 cells) error cleanly
            assert(not pcall(function() terrain:ReadVoxels(region, 2) end))
            assert(not pcall(function() terrain:WriteVoxels(region, 8, mats2, occs2) end))
            assert(not pcall(function() terrain:FillRegion(region, 1, Enum.Material.Mud) end))
            assert(not pcall(function() terrain:ReplaceMaterial(region, 2, Enum.Material.Mud, Enum.Material.Grass) end))
            local huge = Region3.new(Vector3.new(0, 0, 0), Vector3.new(160, 160, 160)) -- 40^3 = 64000 > 32768
            assert(not pcall(function() terrain:ReadVoxels(huge, 4) end))
            return true
        "#,
        )
        .eval()?;
    assert!(ok);
    let near = super::terrain_solid_aabb_near(&world, None, [0.0, 0.0, 0.0], [8.0, 8.0, 4.0], 8);
    assert_eq!(near.len(), 4);
    Ok(())
}

#[test]
fn raycast_sweeps_and_part_bounds_queries_hit_sparse_terrain_and_respect_ignore_water(
) -> mlua::Result<()> {
    let (lua, _world) = spatial_test_world(vec![]);
    let ok: bool = lua
        .load(
            r#"
            local function near(a, b, eps)
                assert(math.abs(a - b) < (eps or 1e-4), tostring(a) .. " ~= " .. tostring(b))
            end

            local terrain = workspace.Terrain
            -- Water layer at y in [0..4] (cell y = 0), Grass floor at y in [-4..0] (cell y = -1)
            terrain:FillBlock(CFrame.new(0, 2, 0), Vector3.new(16, 4, 16), Enum.Material.Water)
            terrain:FillBlock(CFrame.new(0, -2, 0), Vector3.new(16, 4, 16), Enum.Material.Grass)

            -- Default Raycast hits Water surface at y = 4
            local hitWater = workspace:Raycast(Vector3.new(2, 10, 2), Vector3.new(0, -20, 0))
            assert(hitWater ~= nil)
            assert(hitWater.Instance == terrain)
            assert(hitWater.Material == Enum.Material.Water)
            near(hitWater.Distance, 6.0)
            near(hitWater.Position.X, 2.0)
            near(hitWater.Position.Y, 4.0)
            near(hitWater.Position.Z, 2.0)
            near(hitWater.Normal.Y, 1.0)

            -- IgnoreWater = true skips Water voxels and hits Grass floor at y = 0
            local params = RaycastParams.new()
            params.IgnoreWater = true
            local hitGrass = workspace:Raycast(Vector3.new(2, 10, 2), Vector3.new(0, -20, 0), params)
            assert(hitGrass ~= nil)
            assert(hitGrass.Instance == terrain)
            assert(hitGrass.Material == Enum.Material.Grass)
            near(hitGrass.Distance, 10.0)
            near(hitGrass.Position.Y, 0.0)
            near(hitGrass.Normal.Y, 1.0)

            -- Blockcast & Spherecast & Shapecast also hit sparse Terrain and respect IgnoreWater
            local blockWater = workspace:Blockcast(CFrame.new(2, 10, 2), Vector3.new(2, 2, 2), Vector3.new(0, -20, 0))
            assert(blockWater ~= nil and blockWater.Instance == terrain and blockWater.Material == Enum.Material.Water)
            near(blockWater.Distance, 5.0)

            local blockGrass = workspace:Blockcast(CFrame.new(2, 10, 2), Vector3.new(2, 2, 2), Vector3.new(0, -20, 0), params)
            assert(blockGrass ~= nil and blockGrass.Instance == terrain and blockGrass.Material == Enum.Material.Grass)
            near(blockGrass.Distance, 9.0)

            local sphereGrass = workspace:Spherecast(Vector3.new(2, 10, 2), 1.0, Vector3.new(0, -20, 0), params)
            assert(sphereGrass ~= nil and sphereGrass.Instance == terrain and sphereGrass.Material == Enum.Material.Grass)
            near(sphereGrass.Distance, 9.0)

            local probe = Instance.new("Part", workspace)
            probe.Anchored = true
            probe.Size = Vector3.new(2, 2, 2)
            probe.CFrame = CFrame.new(2, 10, 2)
            local shapeGrass = workspace:Shapecast(probe, Vector3.new(0, -20, 0), params)
            assert(shapeGrass ~= nil and shapeGrass.Instance == terrain and shapeGrass.Material == Enum.Material.Grass)
            near(shapeGrass.Distance, 9.0)
            probe:Destroy()

            -- GetPartBoundsInBox & GetPartBoundsInRadius include Terrain ONLY where solid voxels overlap!
            local inSolidBox = workspace:GetPartBoundsInBox(CFrame.new(2, -2, 2), Vector3.new(2, 2, 2))
            assert(#inSolidBox == 1 and inSolidBox[1] == terrain)

            local inWaterOnlyBox = workspace:GetPartBoundsInBox(CFrame.new(2, 2, 2), Vector3.new(2, 2, 2))
            assert(#inWaterOnlyBox == 0)

            local inFarBox = workspace:GetPartBoundsInBox(CFrame.new(100, 0, 0), Vector3.new(4, 4, 4))
            assert(#inFarBox == 0)

            local inSolidRadius = workspace:GetPartBoundsInRadius(Vector3.new(2, 0.5, 2), 1.0)
            assert(#inSolidRadius == 1 and inSolidRadius[1] == terrain)

            local inFarRadius = workspace:GetPartBoundsInRadius(Vector3.new(2, 6.0, 2), 1.0)
            assert(#inFarRadius == 0)

            -- Clearing Terrain removes all raycast and overlap hits
            terrain:Clear()
            assert(workspace:Raycast(Vector3.new(2, 10, 2), Vector3.new(0, -20, 0)) == nil)
            assert(#workspace:GetPartBoundsInBox(CFrame.new(2, -2, 2), Vector3.new(2, 2, 2)) == 0)
            return true
        "#,
        )
        .eval()?;
    assert!(ok);
    Ok(())
}
