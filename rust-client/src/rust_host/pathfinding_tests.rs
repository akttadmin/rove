use super::{
    install_bindings,
    scheduler::{self, Scheduler},
    world::{World, WorldRef},
};
use mlua::Lua;
use serde_json::json;
use std::{
    cell::RefCell,
    rc::Rc,
    time::{Duration, Instant},
};

fn base_world() -> WorldRef {
    let snapshot = json!({
        "version": 1,
        "sequence": 1,
        "services": {
            "Workspace": "workspace"
        },
        "nodes": [
            {
                "id": "game",
                "class_name": "DataModel",
                "name": "game",
                "parent": null,
                "properties": {},
                "server_owned": true
            },
            {
                "id": "workspace",
                "class_name": "Workspace",
                "name": "Workspace",
                "parent": "game",
                "properties": {},
                "server_owned": true
            }
        ]
    });
    Rc::new(RefCell::new(World::from_snapshot(&snapshot, None).unwrap()))
}

fn setup() -> (Lua, WorldRef, Rc<RefCell<Scheduler>>) {
    let lua = Lua::new();
    let world = base_world();
    let sched = Rc::new(RefCell::new(Scheduler::new()));
    scheduler::install(&lua, &sched).unwrap();
    install_bindings(&lua, &world).unwrap();
    (lua, world, sched)
}

#[test]
fn create_path_validates_parameters_and_exposes_readonly_members() -> mlua::Result<()> {
    let (lua, _world, _sched) = setup();
    lua.load(
        r#"
        local pfs = game:GetService("PathfindingService")
        assert(pfs ~= nil and pfs.ClassName == "PathfindingService")
        assert(pfs == game:GetService("PathfindingService"))

        -- Path is not directly creatable via Instance.new
        local ok_new = pcall(function() return Instance.new("Path") end)
        assert(not ok_new, "Path should not be creatable via Instance.new")

        local path = pfs:CreatePath()
        assert(typeof(path) == "Instance")
        assert(path.ClassName == "Path" and path:IsA("Path") and path:IsA("Instance"))
        assert(path.Status == Enum.PathStatus.NoPath)
        assert(#path:GetWaypoints() == 0)
        assert(typeof(path.Blocked) == "RBXScriptSignal")
        assert(typeof(path.Unblocked) == "RBXScriptSignal")

        local ok_set_status = pcall(function() path.Status = Enum.PathStatus.Success end)
        assert(not ok_set_status, "Path.Status must be read-only")

        local ok_set_blocked = pcall(function() path.Blocked = nil end)
        assert(not ok_set_blocked, "Path.Blocked must be read-only")

        -- Parameter validation checks
        assert(not pcall(function() pfs:CreatePath("bad") end))
        assert(not pcall(function() pfs:CreatePath({ AgentRadius = 0 }) end))
        assert(not pcall(function() pfs:CreatePath({ AgentRadius = -2 }) end))
        assert(not pcall(function() pfs:CreatePath({ AgentHeight = 0 }) end))
        assert(not pcall(function() pfs:CreatePath({ AgentCanJump = 1 }) end))
        assert(not pcall(function() pfs:CreatePath({ AgentCanClimb = "no" }) end))
        assert(not pcall(function() pfs:CreatePath({ WaypointSpacing = 0 }) end))
        assert(not pcall(function() pfs:CreatePath({ WaypointSpacing = -4 }) end))
        assert(not pcall(function() pfs:CreatePath({ Costs = { Bad = 0 } }) end))
        assert(not pcall(function() pfs:CreatePath({ Costs = { Bad = -5 } }) end))
        assert(not pcall(function() pfs:CreatePath({ Costs = { [1] = 2 } }) end))

        local huge_spacing = pfs:CreatePath({ WaypointSpacing = math.huge, Costs = { Danger = math.huge, Road = 0.5 } })
        assert(huge_spacing.Status == Enum.PathStatus.NoPath)
        "#,
    )
    .exec()
}

#[test]
fn straight_walk_subdivides_by_waypoint_spacing_and_supports_helper_methods() -> mlua::Result<()> {
    let (lua, _world, _sched) = setup();
    lua.load(
        r#"
        local floor = Instance.new("Part")
        floor.Anchored = true
        floor.Size = Vector3.new(100, 2, 100)
        floor.Position = Vector3.new(0, -1, 0) -- top surface at y = 0
        floor.Parent = workspace

        local pfs = game:GetService("PathfindingService")
        local path = pfs:CreatePath({ WaypointSpacing = 4 })
        path:ComputeAsync(Vector3.new(-10, 3, 0), Vector3.new(10, 3, 0))
        assert(path.Status == Enum.PathStatus.Success, "expected Success, got " .. tostring(path.Status))

        local wps = path:GetWaypoints()
        assert(#wps == 6, "expected 6 waypoints (0,4,8,12,16,20), got " .. tostring(#wps))
        for i, wp in ipairs(wps) do
            assert(typeof(wp) == "PathWaypoint")
            assert(wp.Action == Enum.PathWaypointAction.Walk)
            assert(wp.Label == "")
            local expected_x = -10 + (i - 1) * 4
            assert(math.abs(wp.Position.X - expected_x) < 0.05, "unexpected X at " .. i .. ": " .. tostring(wp.Position))
            assert(math.abs(wp.Position.Y - 0) < 0.05, "unexpected Y at " .. i .. ": " .. tostring(wp.Position))
            assert(math.abs(wp.Position.Z - 0) < 0.05)
        end

        -- WaypointSpacing = math.huge emits only corner/endpoint waypoints
        local unspaced = pfs:CreatePath({ WaypointSpacing = math.huge })
        unspaced:ComputeAsync(Vector3.new(-10, 2, 0), Vector3.new(10, 2, 0))
        assert(unspaced.Status == Enum.PathStatus.Success)
        local uwps = unspaced:GetWaypoints()
        assert(#uwps == 2, "expected 2 waypoints for math.huge spacing, got " .. tostring(#uwps))

        -- FindPathAsync, ComputeSmoothPathAsync, ComputeRawPathAsync
        local found = pfs:FindPathAsync(Vector3.new(-8, 2, 0), Vector3.new(8, 2, 0))
        assert(found.Status == Enum.PathStatus.Success and #found:GetWaypoints() == 5)

        local smooth = pfs:ComputeSmoothPathAsync(Vector3.new(-8, 2, 0), Vector3.new(8, 2, 0), 50)
        assert(smooth.Status == Enum.PathStatus.Success and #smooth:GetWaypoints() == 5)

        local raw = pfs:ComputeRawPathAsync(Vector3.new(-8, 2, 0), Vector3.new(8, 2, 0), 50)
        assert(raw.Status == Enum.PathStatus.Success and #raw:GetWaypoints() >= 2)

        local out_of_range = pfs:ComputeSmoothPathAsync(Vector3.new(-8, 2, 0), Vector3.new(8, 2, 0), 5)
        assert(out_of_range.Status == Enum.PathStatus.ClosestOutOfRange)
        assert(#out_of_range:GetWaypoints() == 0)
        "#,
    )
    .exec()
}

#[test]
fn routes_around_tall_wall_and_ignores_non_collidable_parts() -> mlua::Result<()> {
    let (lua, _world, _sched) = setup();
    lua.load(
        r#"
        local floor = Instance.new("Part")
        floor.Anchored = true
        floor.Size = Vector3.new(120, 2, 120)
        floor.Position = Vector3.new(0, -1, 0)
        floor.Parent = workspace

        -- Tall wall (14 studs > 7.2 jump limit) spanning z in [-12, 12], x in [-2, 2]
        local wall = Instance.new("Part")
        wall.Anchored = true
        wall.Size = Vector3.new(4, 14, 24)
        wall.Position = Vector3.new(0, 7, 0)
        wall.Parent = workspace

        -- Decorative non-collidable curtain across the detour
        local ghost = Instance.new("Part")
        ghost.Anchored = true
        ghost.CanCollide = false
        ghost.Size = Vector3.new(4, 14, 80)
        ghost.Position = Vector3.new(0, 7, 20)
        ghost.Parent = workspace

        local pfs = game:GetService("PathfindingService")
        local path = pfs:CreatePath({ AgentRadius = 2, AgentHeight = 5, AgentCanJump = true, WaypointSpacing = 3 })
        path:ComputeAsync(Vector3.new(-14, 2, 0), Vector3.new(14, 2, 0))
        assert(path.Status == Enum.PathStatus.Success, "expected detour around tall wall, got " .. tostring(path.Status))

        local wps = path:GetWaypoints()
        assert(#wps >= 4)
        local max_abs_z = 0
        for _, wp in ipairs(wps) do
            max_abs_z = math.max(max_abs_z, math.abs(wp.Position.Z))
            -- Every waypoint must keep AgentRadius clearance outside the wall box [-2, 2] x [-12, 12]
            local inside_wall_x = math.abs(wp.Position.X) < (2 + 1.8)
            local inside_wall_z = math.abs(wp.Position.Z) < (12 + 1.8)
            assert(not (inside_wall_x and inside_wall_z), "waypoint clipped into wall: " .. tostring(wp.Position))
        end
        assert(max_abs_z >= 13.5, "expected route to go around Z >= 13.5, got max |Z| = " .. tostring(max_abs_z))
        assert((wps[#wps].Position - Vector3.new(14, 0, 0)).Magnitude < 0.1)
        "#,
    )
    .exec()
}

#[test]
fn jumps_over_low_wall_and_gap_when_allowed_vs_nopath_when_disabled() -> mlua::Result<()> {
    let (lua, _world, _sched) = setup();
    lua.load(
        r#"
        -- Corridor bounded by tall side walls so the ONLY route across X = 0 is over the low wall
        local floor = Instance.new("Part")
        floor.Anchored = true
        floor.Size = Vector3.new(60, 2, 16)
        floor.Position = Vector3.new(0, -1, 0)
        floor.Parent = workspace

        local wall_north = Instance.new("Part")
        wall_north.Anchored = true
        wall_north.Size = Vector3.new(60, 16, 2)
        wall_north.Position = Vector3.new(0, 8, -9)
        wall_north.Parent = workspace

        local wall_south = Instance.new("Part")
        wall_south.Anchored = true
        wall_south.Size = Vector3.new(60, 16, 2)
        wall_south.Position = Vector3.new(0, 8, 9)
        wall_south.Parent = workspace

        -- Low wall of height 4.5 studs (> 2.5 step climb, <= 7.2 max jump) sealing corridor at X = 0
        local hurdle = Instance.new("Part")
        hurdle.Anchored = true
        hurdle.Size = Vector3.new(2, 4.5, 20)
        hurdle.Position = Vector3.new(0, 2.25, 0)
        hurdle.Parent = workspace

        local pfs = game:GetService("PathfindingService")

        -- 1. AgentCanJump = false -> NoPath
        local no_jump = pfs:CreatePath({ AgentRadius = 2, AgentHeight = 5, AgentCanJump = false })
        no_jump:ComputeAsync(Vector3.new(-12, 2, 0), Vector3.new(12, 2, 0))
        assert(no_jump.Status == Enum.PathStatus.NoPath, "expected NoPath without jump, got " .. tostring(no_jump.Status))
        assert(#no_jump:GetWaypoints() == 0)

        -- 2. AgentCanJump = true -> Success with Enum.PathWaypointAction.Jump emitted at takeoff!
        local can_jump = pfs:CreatePath({ AgentRadius = 2, AgentHeight = 5, AgentCanJump = true })
        can_jump:ComputeAsync(Vector3.new(-12, 2, 0), Vector3.new(12, 2, 0))
        assert(can_jump.Status == Enum.PathStatus.Success, "expected Success with jump, got " .. tostring(can_jump.Status))

        local wps = can_jump:GetWaypoints()
        local jump_takeoffs = 0
        for i, wp in ipairs(wps) do
            if wp.Action == Enum.PathWaypointAction.Jump then
                jump_takeoffs += 1
                -- Takeoff must occur before crossing the hurdle at X = 0
                assert(wp.Position.X < 0, "expected Jump action at takeoff before hurdle, got " .. tostring(wp.Position))
                assert(i < #wps, "Jump takeoff cannot be final waypoint")
            end
        end
        assert(jump_takeoffs >= 1, "expected at least one Jump waypoint")
        assert((wps[#wps].Position - Vector3.new(12, 0, 0)).Magnitude < 0.1)

        -- 3. Gap jump test between two disconnected platforms separated by a 6-stud chasm
        floor:Destroy()
        hurdle:Destroy()
        local plat_a = Instance.new("Part")
        plat_a.Anchored = true
        plat_a.Size = Vector3.new(16, 2, 16)
        plat_a.Position = Vector3.new(-11, -1, 0) -- spans X in [-19, -3]
        plat_a.Parent = workspace

        local plat_b = Instance.new("Part")
        plat_b.Anchored = true
        plat_b.Size = Vector3.new(16, 2, 16)
        plat_b.Position = Vector3.new(11, -1, 0) -- spans X in [3, 19], 6-stud gap [-3, 3]
        plat_b.Parent = workspace

        no_jump:ComputeAsync(Vector3.new(-10, 2, 0), Vector3.new(10, 2, 0))
        assert(no_jump.Status == Enum.PathStatus.NoPath)

        can_jump:ComputeAsync(Vector3.new(-10, 2, 0), Vector3.new(10, 2, 0))
        assert(can_jump.Status == Enum.PathStatus.Success)
        local gap_wps = can_jump:GetWaypoints()
        local saw_gap_jump = false
        for _, wp in ipairs(gap_wps) do
            if wp.Action == Enum.PathWaypointAction.Jump and wp.Position.X <= -3 then
                saw_gap_jump = true
            end
        end
        assert(saw_gap_jump, "expected Jump action at platform edge before gap")
        "#,
    )
    .exec()
}

#[test]
fn climbs_stairs_and_wedges_and_drops_down_safe_ledges() -> mlua::Result<()> {
    let (lua, _world, _sched) = setup();
    lua.load(
        r#"
        local ground = Instance.new("Part")
        ground.Anchored = true
        ground.Size = Vector3.new(80, 2, 12)
        ground.Position = Vector3.new(0, -1, 0)
        ground.Parent = workspace

        -- Full-width stairs rising by 2.0 studs per step (<= 2.5 step height) up to Y = 6, then a ledge drop back to Y = 0
        for s = 1, 3 do
            local step = Instance.new("Part")
            step.Anchored = true
            step.Size = Vector3.new(6, s * 2, 12)
            step.Position = Vector3.new(-12 + s * 6, s, 0)
            step.Parent = workspace
        end

        local pfs = game:GetService("PathfindingService")
        local walker = pfs:CreatePath({ AgentRadius = 1.5, AgentHeight = 5, AgentCanJump = false, WaypointSpacing = 3 })
        walker:ComputeAsync(Vector3.new(-14, 2, 0), Vector3.new(18, 2, 0))
        assert(walker.Status == Enum.PathStatus.Success, "expected stairs + drop Success without jump, got " .. tostring(walker.Status))

        local wps = walker:GetWaypoints()
        local peak_y = 0
        for _, wp in ipairs(wps) do
            assert(wp.Action == Enum.PathWaypointAction.Walk)
            peak_y = math.max(peak_y, wp.Position.Y)
        end
        assert(peak_y >= 5.9, "expected walker to ascend stairs to Y = 6, peak was " .. tostring(peak_y))
        assert(math.abs(wps[#wps].Position.Y - 0) < 0.1)

        -- Also test WedgePart ramp ascent onto an elevated platform
        for _, c in ipairs(workspace:GetChildren()) do
            if c ~= ground then c:Destroy() end
        end
        ground.Size = Vector3.new(80, 2, 40)
        local ramp = Instance.new("WedgePart")
        ramp.Anchored = true
        ramp.Size = Vector3.new(10, 6, 16)
        -- Default WedgePart slopes upward from -Z (bottom) to +Z (top)
        ramp.Position = Vector3.new(0, 3, 0)
        ramp.Parent = workspace

        local top_deck = Instance.new("Part")
        top_deck.Anchored = true
        top_deck.Size = Vector3.new(12, 6, 12)
        top_deck.Position = Vector3.new(0, 3, 14) -- top at Y = 6
        top_deck.Parent = workspace

        walker:ComputeAsync(Vector3.new(0, 2, -14), Vector3.new(0, 8, 16))
        assert(walker.Status == Enum.PathStatus.Success, "expected WedgePart ramp ascent, got " .. tostring(walker.Status))
        local rwps = walker:GetWaypoints()
        assert(math.abs(rwps[#rwps].Position.Y - 6) < 0.15)

        -- TrussPart climbing (14 studs tall > 7.2 max jump height) when AgentCanClimb = true vs false
        ramp:Destroy()
        top_deck.Size = Vector3.new(16, 14, 16)
        top_deck.Position = Vector3.new(0, 7, 12) -- top at Y = 14
        local truss = Instance.new("TrussPart")
        truss.Anchored = true
        truss.Size = Vector3.new(2, 14, 2)
        truss.Position = Vector3.new(0, 7, 3)
        truss.Parent = workspace

        local non_climber = pfs:CreatePath({ AgentCanJump = true, AgentCanClimb = false })
        non_climber:ComputeAsync(Vector3.new(0, 2, -8), Vector3.new(0, 16, 12))
        assert(non_climber.Status == Enum.PathStatus.NoPath)

        local climber = pfs:CreatePath({ AgentCanJump = true, AgentCanClimb = true })
        climber:ComputeAsync(Vector3.new(0, 2, -8), Vector3.new(0, 16, 12))
        assert(climber.Status == Enum.PathStatus.Success, "expected TrussPart climb Success, got " .. tostring(climber.Status))
        "#,
    )
    .exec()
}

#[test]
fn material_costs_and_unreferenced_path_pruning_stay_bounded() -> mlua::Result<()> {
    let (lua, world, _sched) = setup();
    lua.load(
        r#"
        local pfs = game:GetService("PathfindingService")

        local start_pad = Instance.new("Part")
        start_pad.Anchored = true
        start_pad.Size = Vector3.new(12, 2, 28)
        start_pad.Position = Vector3.new(-14, -1, 0)
        start_pad.Parent = workspace

        local finish_pad = Instance.new("Part")
        finish_pad.Anchored = true
        finish_pad.Size = Vector3.new(12, 2, 28)
        finish_pad.Position = Vector3.new(14, -1, 0)
        finish_pad.Parent = workspace

        local mud_lane = Instance.new("Part")
        mud_lane.Anchored = true
        mud_lane.Material = Enum.Material.Mud
        mud_lane.Size = Vector3.new(16, 2, 8)
        mud_lane.Position = Vector3.new(0, -1, -7)
        mud_lane.Parent = workspace

        local stone_lane = Instance.new("Part")
        stone_lane.Anchored = true
        stone_lane.Material = Enum.Material.Slate
        stone_lane.Size = Vector3.new(16, 2, 8)
        stone_lane.Position = Vector3.new(0, -1, 7)
        stone_lane.Parent = workspace

        local clean_shoes = pfs:CreatePath({ AgentCanJump = false, Costs = { Mud = 25, Slate = 1 } })
        clean_shoes:ComputeAsync(Vector3.new(-14, 2, -7), Vector3.new(14, 2, -7))
        assert(clean_shoes.Status == Enum.PathStatus.Success)
        local used_stone = false
        for _, wp in ipairs(clean_shoes:GetWaypoints()) do
            if math.abs(wp.Position.X) < 5 and wp.Position.Z >= 2.9 then
                used_stone = true
            end
        end
        assert(used_stone, "expected weighted Material cost to prefer Slate lane over Mud lane")

        -- Create and discard 220 transient Path instances to verify bounded pruning
        for _ = 1, 220 do
            local tmp = pfs:CreatePath()
            assert(tmp.Status == Enum.PathStatus.NoPath)
        end
        "#,
    )
    .exec()?;

    lua.gc_collect()?;
    lua.gc_collect()?;
    lua.load(
        r#"
        local after_gc = game:GetService("PathfindingService"):CreatePath()
        assert(after_gc.Status == Enum.PathStatus.NoPath)
        "#,
    )
    .exec()?;

    // Ensure transient unreferenced `__path_*` instances were pruned well below 220!
    let path_nodes = world
        .borrow()
        .nodes
        .ids()
        .filter(|id| id.starts_with("__path_"))
        .count();
    assert!(
        path_nodes < 64,
        "expected unreferenced Path nodes to be pruned, found {path_nodes}"
    );
    Ok(())
}

#[test]
fn respects_pathfinding_modifier_passthrough_labels_and_costs() -> mlua::Result<()> {
    let (lua, _world, _sched) = setup();
    lua.load(
        r#"
        local pfs = game:GetService("PathfindingService")

        -- Part 1: PassThrough door in a sealed hallway
        local floor = Instance.new("Part")
        floor.Anchored = true
        floor.Size = Vector3.new(40, 2, 12)
        floor.Position = Vector3.new(0, -1, 0)
        floor.Parent = workspace

        for _, z in ipairs({ -7, 7 }) do
            local side = Instance.new("Part")
            side.Anchored = true
            side.Size = Vector3.new(40, 14, 2)
            side.Position = Vector3.new(0, 7, z)
            side.Parent = workspace
        end

        local door = Instance.new("Part")
        door.Anchored = true
        door.Size = Vector3.new(2, 12, 12)
        door.Position = Vector3.new(0, 6, 0)
        door.Parent = workspace

        local blocked_path = pfs:CreatePath({ AgentCanJump = true })
        blocked_path:ComputeAsync(Vector3.new(-12, 2, 0), Vector3.new(12, 2, 0))
        assert(blocked_path.Status == Enum.PathStatus.NoPath)

        local mod = Instance.new("PathfindingModifier")
        mod.PassThrough = true
        mod.Label = "SecretDoor"
        mod.Parent = door

        local open_path = pfs:CreatePath({ WaypointSpacing = 2 })
        open_path:ComputeAsync(Vector3.new(-12, 2, 0), Vector3.new(12, 2, 0))
        assert(open_path.Status == Enum.PathStatus.Success)
        local saw_door_label = false
        for _, wp in ipairs(open_path:GetWaypoints()) do
            if wp.Label == "SecretDoor" then
                saw_door_label = true
            end
        end
        assert(saw_door_label, "expected waypoint passing through door modifier to carry SecretDoor label")

        -- Setting Costs = { SecretDoor = math.huge } makes even a PassThrough zone impassable!
        local forbidden_door = pfs:CreatePath({ Costs = { SecretDoor = math.huge } })
        forbidden_door:ComputeAsync(Vector3.new(-12, 2, 0), Vector3.new(12, 2, 0))
        assert(forbidden_door.Status == Enum.PathStatus.NoPath)

        -- Part 2: Two parallel bridges (Bridge North has Danger = math.huge, Bridge South is safe)
        workspace:ClearAllChildren()

        local start_island = Instance.new("Part")
        start_island.Anchored = true
        start_island.Size = Vector3.new(12, 2, 32)
        start_island.Position = Vector3.new(-16, -1, 0)
        start_island.Parent = workspace

        local end_island = Instance.new("Part")
        end_island.Anchored = true
        end_island.Size = Vector3.new(12, 2, 32)
        end_island.Position = Vector3.new(16, -1, 0)
        end_island.Parent = workspace

        local danger_bridge = Instance.new("Part")
        danger_bridge.Anchored = true
        danger_bridge.Size = Vector3.new(20, 2, 8)
        danger_bridge.Position = Vector3.new(0, -1, -8) -- shorter route if start/finish at Z = -8
        danger_bridge.Parent = workspace

        local danger_mod = Instance.new("PathfindingModifier")
        danger_mod.Label = "Danger"
        danger_mod.Parent = danger_bridge

        local safe_bridge = Instance.new("Part")
        safe_bridge.Anchored = true
        safe_bridge.Size = Vector3.new(20, 2, 8)
        safe_bridge.Position = Vector3.new(0, -1, 8)
        safe_bridge.Parent = workspace

        local cautious = pfs:CreatePath({ AgentCanJump = false, Costs = { Danger = math.huge } })
        cautious:ComputeAsync(Vector3.new(-16, 2, -8), Vector3.new(16, 2, -8))
        assert(cautious.Status == Enum.PathStatus.Success, "expected detour over safe bridge")

        local crossed_south = false
        for _, wp in ipairs(cautious:GetWaypoints()) do
            assert(wp.Label ~= "Danger", "must never step on impassable Danger bridge")
            if math.abs(wp.Position.X) < 6 and wp.Position.Z >= 3.9 then
                crossed_south = true
            end
        end
        assert(crossed_south, "expected path to cross south safe_bridge")
        "#,
    )
    .exec()
}

#[test]
fn check_occlusion_async_fires_blocked_and_unblocked_signals() -> mlua::Result<()> {
    let (lua, _world, sched) = setup();
    lua.load(
        r#"
        local floor = Instance.new("Part")
        floor.Anchored = true
        floor.Size = Vector3.new(80, 2, 40)
        floor.Position = Vector3.new(0, -1, 0)
        floor.Parent = workspace

        local pfs = game:GetService("PathfindingService")
        test_path = pfs:CreatePath({ AgentRadius = 2, AgentHeight = 5, WaypointSpacing = 4 })
        blocked_events = {}
        unblocked_events = {}
        test_path.Blocked:Connect(function(idx)
            table.insert(blocked_events, idx)
        end)
        test_path.Unblocked:Connect(function(idx)
            table.insert(unblocked_events, idx)
        end)

        test_path:ComputeAsync(Vector3.new(-12, 2, 0), Vector3.new(12, 2, 0))
        assert(test_path.Status == Enum.PathStatus.Success)
        assert(test_path:CheckOcclusionAsync(1) == -1)

        -- Spawn a solid wall across X = 0 (blocking the middle of the path)
        spawned_wall = Instance.new("Part")
        spawned_wall.Anchored = true
        spawned_wall.Size = Vector3.new(4, 12, 20)
        spawned_wall.Position = Vector3.new(0, 6, 0)
        spawned_wall.Parent = workspace

        first_hit = test_path:CheckOcclusionAsync(1)
        assert(first_hit >= 2, "expected blocked waypoint index >= 2, got " .. tostring(first_hit))

        -- Re-checking while still blocked returns the same index without re-firing Blocked
        second_hit = test_path:CheckOcclusionAsync(1)
        assert(second_hit == first_hit)

        -- Checking past the wall (e.g. from waypoint 6 at X = 8 -> X = 12) is clear (-1)
        assert(test_path:CheckOcclusionAsync(#test_path:GetWaypoints() - 1) == -1)
        "#,
    )
    .exec()?;

    scheduler::step(&lua, &sched, Instant::now(), Duration::from_millis(50));
    let (blocked_count, blocked_first, expected_hit): (i64, i64, i64) = lua
        .load("return #blocked_events, blocked_events[1] or -1, first_hit")
        .eval()?;
    assert_eq!(blocked_count, 1);
    assert_eq!(blocked_first, expected_hit);

    lua.load(
        r#"
        spawned_wall:Destroy()
        after_clear = test_path:CheckOcclusionAsync(1)
        assert(after_clear == -1, "expected -1 once obstacle is destroyed")
        "#,
    )
    .exec()?;

    scheduler::step(&lua, &sched, Instant::now(), Duration::from_millis(50));
    let (unblocked_count, unblocked_first): (i64, i64) = lua
        .load("return #unblocked_events, unblocked_events[1] or -1")
        .eval()?;
    assert_eq!(unblocked_count, 1);
    assert_eq!(unblocked_first, expected_hit);
    Ok(())
}

#[test]
fn reports_honest_failure_statuses_and_supports_terrain_voxels() -> mlua::Result<()> {
    // Build a snapshot containing Terrain with a real voxel_grid floor
    let mut occ = Vec::new();
    // 10 x 2 x 10 grid: bottom layer (iy = 0) occupied, top layer (iy = 1) air
    for _ix in 0..10 {
        for iy in 0..2 {
            for _iz in 0..10 {
                occ.push(iy == 0);
            }
        }
    }
    let snapshot = json!({
        "version": 1,
        "sequence": 1,
        "services": { "Workspace": "workspace" },
        "nodes": [
            { "id": "game", "class_name": "DataModel", "name": "game", "parent": null, "properties": {}, "server_owned": true },
            { "id": "workspace", "class_name": "Workspace", "name": "Workspace", "parent": "game", "properties": {}, "server_owned": true },
            {
                "id": "terrain",
                "class_name": "Terrain",
                "name": "Terrain",
                "parent": "workspace",
                "properties": {
                    "CollisionGeometry": {
                        "kind": "voxel_grid",
                        "origin": [-20.0, -4.0, -20.0],
                        "cell_size": [4.0, 4.0, 4.0],
                        "dimensions": [10, 2, 10],
                        "occupancy": occ,
                        "material": { "$enum": { "type": "Material", "name": "Grass", "value": 1280 } }
                    }
                },
                "server_owned": true
            }
        ]
    });
    let world = Rc::new(RefCell::new(World::from_snapshot(&snapshot, None).unwrap()));
    let lua = Lua::new();
    let sched = Rc::new(RefCell::new(Scheduler::new()));
    scheduler::install(&lua, &sched)?;
    install_bindings(&lua, &world)?;

    lua.load(
        r#"
        local pfs = game:GetService("PathfindingService")
        local path = pfs:CreatePath()

        -- 1. Walk across Terrain voxel floor (top at y = 0)
        path:ComputeAsync(Vector3.new(-14, 2, 0), Vector3.new(14, 2, 0))
        assert(path.Status == Enum.PathStatus.Success, "expected Terrain floor walk Success, got " .. tostring(path.Status))
        assert(#path:GetWaypoints() >= 6)

        -- 2. FailStartNotEmpty / FailFinishNotEmpty when buried inside a solid block
        local block = Instance.new("Part")
        block.Anchored = true
        block.Size = Vector3.new(8, 10, 8)
        block.Position = Vector3.new(-10, 5, 0)
        block.Parent = workspace

        path:ComputeAsync(Vector3.new(-10, 4, 0), Vector3.new(12, 2, 0))
        assert(path.Status == Enum.PathStatus.FailStartNotEmpty, "expected FailStartNotEmpty, got " .. tostring(path.Status))

        path:ComputeAsync(Vector3.new(12, 2, 0), Vector3.new(-10, 4, 0))
        assert(path.Status == Enum.PathStatus.FailFinishNotEmpty, "expected FailFinishNotEmpty, got " .. tostring(path.Status))

        -- 3. ClosestOutOfRange when distance exceeds search bound
        path:ComputeAsync(Vector3.new(0, 2, 0), Vector3.new(5000, 2, 0))
        assert(path.Status == Enum.PathStatus.ClosestOutOfRange)

        -- 4. Empty space with no floor -> NoPath
        path:ComputeAsync(Vector3.new(200, 50, 200), Vector3.new(220, 50, 200))
        assert(path.Status == Enum.PathStatus.NoPath)
        "#,
    )
    .exec()
}
