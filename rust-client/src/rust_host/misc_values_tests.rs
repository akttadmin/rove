use super::*;
use std::{cell::RefCell, rc::Rc};

fn runtime() -> (Lua, WorldRef) {
    let lua = Lua::new();
    crate::rust_host::numeric::install(&lua).unwrap();
    crate::rust_host::enums::install(&lua).unwrap();
    crate::rust_host::cframe::install(&lua).unwrap();
    let world = Rc::new(RefCell::new(
        World::from_snapshot(&json!({"version":1,"sequence":0,"nodes":[]}), None).unwrap(),
    ));
    install(&lua, &world).unwrap();
    (lua, world)
}

#[test]
fn region3_and_ray_match_tagged_json_and_geometry() {
    let (lua, _) = runtime();
    lua.load(
        r#"
        local r=Region3.new(Vector3.new(-1,2,3),Vector3.new(4,6,8))
        assert(r.Size == Vector3.new(5,4,5))
        assert(r:ExpandToGrid(2).Size == Vector3.new(6,4,6))
        local ray=Ray.new(Vector3.new(0,0,0),Vector3.new(0,1,0))
        assert(ray:ClosestPoint(Vector3.new(4,3,1)) == Vector3.new(0,3,0))
        assert(ray:Distance(Vector3.new(4,3,1)) == math.sqrt(17))
        region_value=r; ray_value=ray
    "#,
    )
    .exec()
    .unwrap();
    let region: AnyUserData = lua.globals().get("region_value").unwrap();
    assert_eq!(
        enc_region(&region).unwrap().unwrap()["$region3"][0],
        json!([-1.0, 2.0, 3.0])
    );
    let ray: AnyUserData = lua.globals().get("ray_value").unwrap();
    assert_eq!(
        enc_ray(&ray).unwrap().unwrap()["$ray"][1],
        json!([0.0, 1.0, 0.0])
    );
}

#[test]
fn mutable_catalog_and_query_params_keep_defaults_and_validate_writes() {
    let (lua, _) = runtime();
    let ok:bool=lua.load(r#"
        local c=CatalogSearchParams.new()
        assert(c.Limit==30 and c.IncludeOffSale==false and c.SearchKeyword=="")
        c.Limit=120; c.SearchKeyword="hats"; c.IncludeOffSale=true
        local p=RaycastParams.new()
        assert(typeof(p)=="RaycastParams")
        p.Margin=2; p.IgnoreWater=true; p.FilterDescendantsInstances={}
        local o=OverlapParams.new(); o.MaxParts=7; o.Tolerance=0.2
        assert(typeof(o)=="OverlapParams")
        return c.Limit==120 and c.SearchKeyword=="hats" and c.IncludeOffSale and p.Margin==2 and p.IgnoreWater and o.MaxParts==7 and o.Tolerance==0.05
    "#).eval().unwrap();
    assert!(ok);
}

#[test]
fn immutable_values_reject_writes_and_cell_id_roundtrips() {
    let (lua, _) = runtime();
    let ok: bool = lua
        .load(
            r#"
        local c=CellId.new(true,1,2,3)
        assert(c.IsNil and c.Location==Vector3.new(1,2,3) and c.TerrainPart==nil)
        local f=Font.new("BuilderSans",Enum.FontWeight.Bold,Enum.FontStyle.Normal)
        assert(f.Bold and f.Family=="BuilderSans")
        local ok=pcall(function() Region3.new(Vector3.zero,Vector3.one).Size=Vector3.zero end)
        return not ok
    "#,
        )
        .eval()
        .unwrap();
    assert!(ok);
    let cell: AnyUserData = lua.load("return CellId.new(true,1,2,3)").eval().unwrap();
    assert_eq!(
        enc_cell(&cell).unwrap().unwrap()["$cell_id"]["location"],
        json!([1.0, 2.0, 3.0])
    );
}

#[test]
fn plugin_content_directions_and_dock_info_keep_typed_values() {
    let (lua, _) = runtime();
    let ok: bool = lua
        .load(
            r#"
        local d=PluginDrag.new("sender","text/plain","payload","mouse","drag",Vector2.new(2,3))
        assert(d.Sender=="sender" and d.HotSpot.X==2 and d.HotSpot.Y==3)
        local axes=Axes.new(Enum.Axis.X,Enum.NormalId.Top)
        assert(typeof(axes)=="Axes")
        assert(axes.X and axes.Y and not axes.Z)
        local faces=Faces.new(Enum.NormalId.Front,Enum.NormalId.Left)
        assert(typeof(faces)=="Faces")
        assert(faces.Front and faces.Left and not faces.Right)
        local c=Content.fromUri("rbxasset://hello")
        assert(c.Uri=="rbxasset://hello" and c.Object==nil)
        local dock=DockWidgetPluginGuiInfo.new(Enum.InitialDockState.Float,true,false,100,90,40,30)
        assert(dock.InitialDockState==Enum.InitialDockState.Float)
        assert(not pcall(function() DockWidgetPluginGuiInfo.new(Enum.Axis.X,true,false,100,90,40,30) end))
        assert(not pcall(function() DockWidgetPluginGuiInfo.new(Enum.InitialDockState.Float,1,false,100,90,40,30) end))
        assert(not pcall(function() DockWidgetPluginGuiInfo.new(Enum.InitialDockState.Float,true,nil,100,90,40,30) end))
        dock_fixture=dock
        plugin_value=d; content_value=c; direction_value=axes
        return true
    "#,
        )
        .eval()
        .unwrap();
    assert!(ok);
    let plugin: AnyUserData = lua.globals().get("plugin_value").unwrap();
    assert_eq!(
        enc_plugin_drag(&plugin).unwrap().unwrap()["$plugin_drag"]["hot_spot"],
        json!([2.0, 3.0])
    );
    let content: AnyUserData = lua.globals().get("content_value").unwrap();
    assert_eq!(
        enc_content(&content).unwrap().unwrap()["$content"]["source_type"],
        json!(1)
    );
    let dock_json = json!({"$dock_widget_plugin_gui_info":{"enabled":true,"state":4,"override_enabled":false,"width":100.0,"height":90.0,"min_width":40.0,"min_height":30.0}});
    let dock: AnyUserData = lua.globals().get("dock_fixture").unwrap();
    let ok:bool=lua.load("return dock_fixture.InitialEnabled and dock_fixture.FloatingXSize==100 and dock_fixture.MinHeight==30").eval().unwrap();
    assert!(ok);
    assert_eq!(enc_dock(&dock).unwrap().unwrap(), dock_json);
}

#[test]
fn object_and_spatial_filters_reject_cross_world_handles_even_with_same_id() {
    let (lua, own) = runtime();
    own.borrow_mut().nodes.insert(
        "same".into(),
        world::Node {
            id: "same".into(),
            class_name: "Part".into(),
            name: "Part".into(),
            parent: None,
            destroyed: false,
            server_owned: true,
            received_creation_complete: false,
            attributes_known: false,
            collection_tags_known: false,
            projected: None,
            data: crate::rust_host::world::NodeData {
                properties: serde_json::Map::new().into(),
                local_overrides: Default::default(),
                attributes: serde_json::Map::new().into(),
                revisions: Default::default(),
                local_revision: 0,
                collection_tags: Vec::new(),
            }.pack(),
        },
    );
    let foreign = Rc::new(RefCell::new(
        World::from_snapshot(
            &json!({"version":1,"sequence":0,"nodes":[{"id":"same","class_name":"Part"}]}),
            None,
        )
        .unwrap(),
    ));
    let handle = world::instance(&lua, &foreign, "same").unwrap();
    lua.globals().set("foreign_instance", handle).unwrap();
    let rejected:bool=lua.load(r#"
        local content_ok=pcall(function() Content.fromObject(foreign_instance) end)
        local filter_ok=pcall(function() local p=RaycastParams.new(); p.FilterDescendantsInstances={foreign_instance} end)
        local add_ok=pcall(function() local p=RaycastParams.new(); p:AddToFilter(foreign_instance) end)
        local overlap_add_ok=pcall(function() local o=OverlapParams.new(); o:AddToFilter({foreign_instance}) end)
        return not content_ok and not filter_ok and not add_ok and not overlap_add_ok
    "#).eval().unwrap();
    assert!(rejected);
}

#[test]
fn raycast_and_overlap_params_support_add_to_filter_fields_eq_tostring_and_bounds() {
    let (lua, world) = runtime();
    for (id, name) in [("p1", "Alpha"), ("p2", "Beta"), ("p3", "Gamma")] {
        world.borrow_mut().nodes.insert(
            id.into(),
            world::Node {
                id: id.into(),
                class_name: "Part".into(),
                name: name.into(),
                parent: None,
                destroyed: false,
                server_owned: true,
                received_creation_complete: true,
                attributes_known: true,
                collection_tags_known: true,
                projected: None,
                data: crate::rust_host::world::NodeData::default().pack(),
            },
        );
        let inst = world::instance(&lua, &world, id).unwrap();
        lua.globals().set(id, inst).unwrap();
    }

    lua.load(
        r#"
        local r1 = RaycastParams.new()
        local r2 = RaycastParams.new()
        assert(r1 == r2)
        assert(r1.FilterType == Enum.RaycastFilterType.Exclude)
        assert(#r1.FilterDescendantsInstances == 0)
        assert(r1.IncludeInstances == nil and r1.ExcludeInstances == nil)
        assert(r1.RespectCanCollide == false and r1.BruteForceAllSlow == false and r1.IgnoreWater == false)
        assert(r1.CollisionGroup == "Default" and r1.Margin == 0 and r1.SizeGradient == 0)
        assert(tostring(r1) == "RaycastParams{IgnoreWater=false, BruteForceAllSlow=false, RespectCanCollide=false, CollisionGroup=Default, FilterDescendantsInstances={}}")

        r1:AddToFilter(p1)
        r1:AddToFilter({p2, p3})
        local f = r1.FilterDescendantsInstances
        assert(#f == 3 and f[1] == p1 and f[2] == p2 and f[3] == p3)
        assert(r1 ~= r2)

        r1.IgnoreWater = true
        r1.BruteForceAllSlow = true
        r1.RespectCanCollide = true
        r1.CollisionGroup = "Ghost"
        r1.FilterType = Enum.RaycastFilterType.Include
        assert(tostring(r1) == "RaycastParams{IgnoreWater=true, BruteForceAllSlow=true, RespectCanCollide=true, CollisionGroup=Ghost, FilterDescendantsInstances={Alpha, Beta, Gamma}}")

        r2.FilterDescendantsInstances = {p1, p2, p3}
        r2.IgnoreWater = true
        r2.BruteForceAllSlow = true
        r2.RespectCanCollide = true
        r2.CollisionGroup = "Ghost"
        r2.FilterType = Enum.RaycastFilterType.Include
        assert(r1 == r2)

        local o1 = OverlapParams.new()
        local o2 = OverlapParams.new()
        assert(o1 == o2 and o1 ~= r1)
        assert(o1.MaxParts == 0 and o1.Tolerance == 0)
        assert(o1.RespectCanCollide == false and o1.BruteForceAllSlow == false and o1.CollisionGroup == "Default")
        assert(o1.FilterType == Enum.RaycastFilterType.Exclude)
        o1:AddToFilter(p1)
        o1:AddToFilter({p2})
        assert(#o1.FilterDescendantsInstances == 2 and o1.FilterDescendantsInstances[1] == p1 and o1.FilterDescendantsInstances[2] == p2)
        o1.MaxParts = 25
        o1.Tolerance = -3
        assert(o1.Tolerance == 0)
        o1.Tolerance = 0.04
        assert(math.abs(o1.Tolerance - 0.04) < 1e-9)
        o1.RespectCanCollide = true
        assert(tostring(o1) == "OverlapParams{MaxParts=25, BruteForceAllSlow=false, RespectCanCollide=true, CollisionGroup=Default, FilterDescendantsInstances={Alpha, Beta}}")

        -- Disjoint member sets between RaycastParams and OverlapParams
        assert(not pcall(function() return r1.MaxParts end))
        assert(not pcall(function() r1.Tolerance = 0.01 end))
        assert(not pcall(function() return o1.IgnoreWater end))
        assert(not pcall(function() o1.Margin = 1 end))

        -- Strict validation & 4096 filter cap
        assert(not pcall(function() RaycastParams.new(1) end))
        assert(not pcall(function() OverlapParams.new(1) end))
        assert(not pcall(function() r1.IgnoreWater = 1 end))
        assert(not pcall(function() r1.RespectCanCollide = "true" end))
        assert(not pcall(function() r1.BruteForceAllSlow = nil end))
        assert(not pcall(function() r1.CollisionGroup = 123 end))
        assert(not pcall(function() r1.CollisionGroup = "" end))
        assert(not pcall(function() r1.CollisionGroup = string.rep("a", 101) end))
        assert(not pcall(function() o1.MaxParts = -1 end))
        assert(not pcall(function() o1.MaxParts = 1.5 end))
        assert(not pcall(function() o1.MaxParts = 2147483648 end))
        assert(not pcall(function() o1.MaxParts = "5" end))
        assert(not pcall(function() r1:AddToFilter("not_instance") end))
        assert(not pcall(function() r1:AddToFilter(p1, p2) end))
        assert(not pcall(function() r1:AddToFilter({["1"] = p1}) end))
        assert(not pcall(function() r1:AddToFilter({[1] = p1, [3] = p2}) end))

        local capped = OverlapParams.new()
        local batch = table.create(4096, p1)
        capped:AddToFilter(batch)
        assert(#capped.FilterDescendantsInstances == 4096)
        assert(not pcall(function() capped:AddToFilter(p2) end))
        ray_fixture = r1
        overlap_fixture = o1
    "#,
    )
    .exec()
    .unwrap();

    let ray_ud: AnyUserData = lua.globals().get("ray_fixture").unwrap();
    let ray_json = enc_query(&ray_ud).unwrap().unwrap();
    let ray_back = dec_query(&lua, &ray_json).unwrap();
    lua.globals().set("ray_back", ray_back).unwrap();
    let overlap_ud: AnyUserData = lua.globals().get("overlap_fixture").unwrap();
    let overlap_json = enc_query(&overlap_ud).unwrap().unwrap();
    let overlap_back = dec_query(&lua, &overlap_json).unwrap();
    lua.globals().set("overlap_back", overlap_back).unwrap();
    let roundtrip_ok: bool = lua
        .load("return ray_back == ray_fixture and overlap_back == overlap_fixture")
        .eval()
        .unwrap();
    assert!(roundtrip_ok);
}

#[test]
fn catalog_search_params_all_fourteen_fields_enums_validation_and_codec() {
    let (lua, _) = runtime();
    lua.load(
        r#"
        local c = CatalogSearchParams.new()
        assert(typeof(c) == "CatalogSearchParams")
        assert(c.SearchKeyword == "")
        assert(c.MinPrice == 0 and c.MaxPrice == 2147483647)
        assert(c.SortType == Enum.CatalogSortType.Relevance)
        assert(c.SortAggregation == Enum.CatalogSortAggregation.AllTime)
        assert(c.CategoryFilter == Enum.CatalogCategoryFilter.None)
        assert(c.SalesTypeFilter == Enum.SalesTypeFilter.All)
        assert(#c.BundleTypes == 0 and table.isfrozen(c.BundleTypes))
        assert(#c.AssetTypes == 0 and table.isfrozen(c.AssetTypes))
        assert(c.IncludeOffSale == false)
        assert(c.CreatorName == "")
        assert(c.CreatorType == Enum.CreatorTypeFilter.All)
        assert(c.CreatorId == 0 and c.Limit == 30)
        assert(c == CatalogSearchParams.new())

        c.SearchKeyword = "cyberpunk visor"
        c.MinPrice = 50
        c.MaxPrice = 5000
        c.SortType = Enum.CatalogSortType.Bestselling
        c.SortAggregation = Enum.CatalogSortAggregation.PastWeek
        c.CategoryFilter = Enum.CatalogCategoryFilter.CommunityCreations
        c.SalesTypeFilter = Enum.SalesTypeFilter.Collectibles
        c.BundleTypes = {Enum.BundleType.BodyParts, Enum.BundleType.DynamicHead}
        c.AssetTypes = {Enum.AvatarAssetType.Hat, Enum.AvatarAssetType.FaceAccessory}
        c.IncludeOffSale = true
        c.CreatorName = "BuilderClub"
        c.CreatorType = Enum.CreatorTypeFilter.Group
        c.CreatorId = 9876543210
        c.Limit = 60

        assert(c.SearchKeyword == "cyberpunk visor" and c.MinPrice == 50 and c.MaxPrice == 5000)
        assert(c.SortType == Enum.CatalogSortType.Bestselling)
        assert(c.SortAggregation == Enum.CatalogSortAggregation.PastWeek)
        assert(c.CategoryFilter == Enum.CatalogCategoryFilter.CommunityCreations)
        assert(c.SalesTypeFilter == Enum.SalesTypeFilter.Collectibles)
        assert(#c.BundleTypes == 2 and c.BundleTypes[1] == Enum.BundleType.BodyParts and c.BundleTypes[2] == Enum.BundleType.DynamicHead)
        assert(#c.AssetTypes == 2 and c.AssetTypes[1] == Enum.AvatarAssetType.Hat and c.AssetTypes[2] == Enum.AvatarAssetType.FaceAccessory)
        assert(c.IncludeOffSale == true and c.CreatorName == "BuilderClub")
        assert(c.CreatorType == Enum.CreatorTypeFilter.Group and c.CreatorId == 9876543210 and c.Limit == 60)
        assert(string.find(tostring(c), "CatalogSearchParams{SearchKeyword=cyberpunk visor", 1, true) == 1)

        for _, valid_limit in ipairs({10, 28, 30, 60, 120}) do
            c.Limit = valid_limit
            assert(c.Limit == valid_limit)
        end
        assert(not pcall(function() CatalogSearchParams.new(1) end))
        assert(not pcall(function() c.Limit = 25 end))
        assert(not pcall(function() c.SortType = Enum.BundleType.Shoes end))
        assert(not pcall(function() c.BundleTypes = {Enum.AvatarAssetType.Hat} end))
        assert(not pcall(function() c.BundleTypes = {["1"] = Enum.BundleType.Shoes} end))
        assert(not pcall(function() c.IncludeOffSale = 1 end))
        assert(not pcall(function() c.UnknownField = 1 end))
        assert(not pcall(function() return c.UnknownField end))
        catalog_fixture = c
    "#,
    )
    .exec()
    .unwrap();

    let ud: AnyUserData = lua.globals().get("catalog_fixture").unwrap();
    let encoded = enc_catalog(&ud).unwrap().unwrap();
    let decoded = dec_catalog(&lua, &encoded).unwrap();
    lua.globals().set("catalog_decoded", decoded).unwrap();
    let eq: bool = lua
        .load("return catalog_decoded == catalog_fixture")
        .eval()
        .unwrap();
    assert!(eq);
}

#[test]
fn physical_properties_and_path_waypoint_constructors_match_studio_defaults() {
    let (lua, _) = runtime();
    lua.load(
        r#"
        -- PathWaypoint optional arguments (0, 1, 2, 3 args)
        local w0 = PathWaypoint.new()
        assert(typeof(w0) == "PathWaypoint")
        assert(w0.Position == Vector3.zero and w0.Action == Enum.PathWaypointAction.Walk and w0.Label == "")

        local w1 = PathWaypoint.new(Vector3.new(3, 4, 5))
        assert(w1.Position == Vector3.new(3, 4, 5) and w1.Action == Enum.PathWaypointAction.Walk and w1.Label == "")

        local w2 = PathWaypoint.new(Vector3.new(3, 4, 5), Enum.PathWaypointAction.Jump)
        assert(w2.Position == Vector3.new(3, 4, 5) and w2.Action == Enum.PathWaypointAction.Jump and w2.Label == "")

        local w3 = PathWaypoint.new(Vector3.new(3, 4, 5), Enum.PathWaypointAction.Custom, "ClimbLink")
        assert(w3.Position == Vector3.new(3, 4, 5) and w3.Action == Enum.PathWaypointAction.Custom and w3.Label == "ClimbLink")
        assert(w3 == PathWaypoint.new(Vector3.new(3, 4, 5), Enum.PathWaypointAction.Custom, "ClimbLink"))
        assert(w2 ~= w3)

        local w_nil_mid = PathWaypoint.new(Vector3.new(1, 2, 3), nil, "Tagged")
        assert(w_nil_mid.Action == Enum.PathWaypointAction.Walk and w_nil_mid.Label == "Tagged")

        assert(not pcall(function() w0.Label = "mut" end))
        assert(not pcall(function() PathWaypoint.new("bad") end))
        assert(not pcall(function() PathWaypoint.new(Vector3.zero, Enum.Material.Plastic) end))
        assert(not pcall(function() PathWaypoint.new(Vector3.zero, Enum.PathWaypointAction.Walk, 123) end))
        assert(not pcall(function() PathWaypoint.new(Vector3.zero, Enum.PathWaypointAction.Walk, "", 4) end))

        -- PhysicalProperties material & numeric overloads
        local plastic = PhysicalProperties.new(Enum.Material.Plastic)
        assert(typeof(plastic) == "PhysicalProperties")
        assert(math.abs(plastic.Density - 0.7) < 1e-6 and math.abs(plastic.Friction - 0.3) < 1e-6 and math.abs(plastic.Elasticity - 0.5) < 1e-6)
        assert(plastic.FrictionWeight == 1 and plastic.ElasticityWeight == 1)

        local ice = PhysicalProperties.new(Enum.Material.Ice)
        assert(math.abs(ice.Density - 0.919) < 1e-6 and math.abs(ice.Friction - 0.02) < 1e-6 and ice.FrictionWeight == 3)

        local p3 = PhysicalProperties.new(0.7, 0.3, 0.5)
        assert(p3 == plastic)
        local p3_nil = PhysicalProperties.new(0.7, 0.3, 0.5, nil, nil)
        assert(p3_nil == plastic)

        local p5 = PhysicalProperties.new(1.5, 0.8, 0.25, 4, 5)
        assert(p5.Density == 1.5 and math.abs(p5.Friction - 0.8) < 1e-6 and p5.Elasticity == 0.25 and p5.FrictionWeight == 4 and p5.ElasticityWeight == 5)

        local clamped = PhysicalProperties.new(-10, 5, -2, 200, -3)
        assert(math.abs(clamped.Density - 0.0001) < 1e-7 and clamped.Friction == 2 and clamped.Elasticity == 0 and clamped.FrictionWeight == 100 and clamped.ElasticityWeight == 0)

        assert(not pcall(function() p5.Density = 2 end))
        assert(not pcall(function() PhysicalProperties.new(1, 2) end))
        assert(not pcall(function() PhysicalProperties.new(1, 2, 0.5, 4) end))
        assert(not pcall(function() PhysicalProperties.new(Enum.PartType.Block) end))
        assert(not pcall(function() PhysicalProperties.new(0/0, 0.3, 0.5) end))

        waypoint_fixture = w3
        phys_fixture = p5
    "#,
    )
    .exec()
    .unwrap();

    let wp: Value = lua.globals().get("waypoint_fixture").unwrap();
    let wp_json = values::to_json(&lua, &wp).unwrap();
    let wp_back = values::from_json(&lua, &wp_json).unwrap();
    lua.globals().set("wp_back", wp_back).unwrap();

    let pp: Value = lua.globals().get("phys_fixture").unwrap();
    let pp_json = values::to_json(&lua, &pp).unwrap();
    let pp_back = values::from_json(&lua, &pp_json).unwrap();
    lua.globals().set("pp_back", pp_back).unwrap();

    let ok: bool = lua
        .load("return wp_back == waypoint_fixture and pp_back == phys_fixture")
        .eval()
        .unwrap();
    assert!(ok);
}
