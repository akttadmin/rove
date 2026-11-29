use super::{
    bindables, instance_helpers, remotes, signals,
    world::{self, World, WorldRef},
};
use mlua::Lua;
use serde_json::json;
use std::{
    cell::RefCell,
    rc::Rc,
    time::{Duration, Instant},
};

fn setup() -> (Lua, WorldRef) {
    let snapshot = json!({"version":1,"sequence":1,"services":{"Players":"players"},"nodes":[
        {"id":"game","class_name":"DataModel","name":"game","parent":null,"properties":{},"server_owned":true},
        {"id":"players","class_name":"Players","name":"Players","parent":"game","properties":{"LocalPlayer":{"$ref":"player"}},"server_owned":true},
        {"id":"player","class_name":"Player","name":"Tester","parent":"players","properties":{"UserId":12,"SimulationRadius":128},"server_owned":true},
        {"id":"part","class_name":"Part","name":"Part","parent":"game","properties":{"Anchored":false,"NetworkOwnerV3":7},"server_owned":true},
        {"id":"bindable","class_name":"BindableFunction","name":"BindableFunction","parent":"game","properties":{},"server_owned":false}
    ]});
    let world = Rc::new(RefCell::new(World::from_snapshot(&snapshot, None).unwrap()));
    let lua = Lua::new();
    signals::install(&lua, &world).unwrap();
    world::install(&lua, &world).unwrap();
    bindables::install(&lua, &world).unwrap();
    remotes::install(&lua, &world).unwrap();
    instance_helpers::install(&lua, &world).unwrap();
    (lua, world)
}

#[test]
fn callback_helpers_use_the_bindable_callback_the_invoke_path_uses() {
    let (lua, _world) = setup();
    let same: bool = lua
        .load(
            r#"
        local object = game:FindFirstChild("BindableFunction")
        local callback = function(value) return value + 1 end
        setcallbackfunction(object, "OnInvoke", callback)
        return getcallbackfunction(object, "OnInvoke") == callback
            and getcallbackvalue(object, "OnInvoke") == callback
    "#,
        )
        .eval()
        .unwrap();
    assert!(same);
}

#[test]
fn callback_thread_and_instance_cache_are_local() {
    let (lua, _world) = setup();
    let same: bool = lua
        .load(
            r#"
        local object = game:FindFirstChild("BindableFunction")
        local thread = coroutine.create(function() end)
        setcallbackthread(object, "OnInvoke", thread)
        return getcallbackthread(object, "OnInvoke") == thread
    "#,
        )
        .eval()
        .unwrap();
    assert!(same);
    let same_ref_and_listed: bool = lua
        .load(
            r#"
        local part = game:FindFirstChild("Part")
        local bindable = game:FindFirstChild("BindableFunction")
        local found = {}
        for _, item in ipairs(getinstancecache()) do
            assert(compareinstances(item, cloneref(item)))
            found[item.Name] = true
        end
        return clonereference(part) == part
            and found.Part == true
            and found.BindableFunction == true
            and found.game == true
    "#,
        )
        .eval()
        .unwrap();
    assert!(same_ref_and_listed);
}

#[test]
fn local_radius_and_owner_queries_require_received_values() {
    let (lua, _world) = setup();
    let radius: f64 = lua.load("return getsimulationradius()").eval().unwrap();
    let owner: bool = lua
        .load(r#"return getnetworkowner(game:FindFirstChild("Part"))"#)
        .eval()
        .unwrap();
    assert_eq!(radius, 128.0);
    assert!(owner);
}

#[test]
fn hidden_property_and_scriptability_helpers_use_real_values_and_instance_scoped_overrides() {
    let (lua, _world) = setup();
    // The public test snapshot's Part already has a received ownership field;
    // use it to exercise hidden reads, then a real Fire property alias for writes.
    let result: bool = lua
        .load(
            r#"
        local part = game:FindFirstChild('Part')
        local owner, hidden = gethiddenproperty(part, 'NetworkOwnerV3')
        assert(owner == 7 and hidden == true)
        assert(not pcall(function() return part.NetworkOwnerV3 end))
        assert(setscriptable(part, 'NetworkOwnerV3', true) == false)
        assert(part.NetworkOwnerV3 == 7)
        setscriptable(part, 'NetworkOwnerV3', false)
        assert(not pcall(function() return part.NetworkOwnerV3 end))
        local public, public_hidden = gethiddenproperty(part, 'Anchored')
        assert(public == false and public_hidden == false)
        assert(setscriptable(part, 'missingProperty', true) == nil)
        assert(not pcall(function() gethiddenproperty(part, 'missingProperty') end))
        local fire = Instance.new('Fire')
        local old, hidden = gethiddenproperty(fire, 'size_xml')
        assert(old == 5 and hidden == true)
        assert(sethiddenproperty(fire, 'size_xml', 2) == true)
        local changed, still_hidden = gethiddenproperty(fire, 'size_xml')
        assert(changed == 2 and still_hidden == true and fire.Size == 2)
        assert(setscriptable(fire, 'size_xml', true) == false)
        assert(fire.size_xml == 2)
        setscriptable(fire, 'size_xml', false)
        assert(not pcall(function() return fire.size_xml end))
        return true
    "#,
        )
        .eval()
        .unwrap();
    assert!(result);
}

#[test]
fn form_factor_raw_scriptability_uses_the_pinned_part_constructor_default() {
    let (lua, _world) = setup();
    // This focused setup installs individual helpers rather than the full
    // rust-host bootstrap, so install the enum catalog needed by the property.
    super::enums::install(&lua).unwrap();
    let result: bool = lua
        .load(
            r#"
        local part = Instance.new('Part')
        assert(isscriptable(part, 'formFactorRaw') == false)
        assert(setscriptable(part, 'siz', true) == nil)
        assert(not pcall(function() return part.siz end))

        assert(setscriptable(part, 'formFactorRaw', true) == false)
        assert(isscriptable(part, 'formFactorRaw') == true)
        assert(part.formFactorRaw == Enum.FormFactor.Brick)

        assert(setscriptable(part, 'formFactorRaw', false) == true)
        assert(isscriptable(part, 'formFactorRaw') == false)
        assert(not pcall(function() return part.formFactorRaw end))
        return true
    "#,
        )
        .eval()
        .unwrap();
    assert!(result);
}

#[test]
fn valueless_script_property_scriptability_survives_authored_wait() {
    let (lua, _world) = setup();
    super::enums::install(&lua).unwrap();
    let scheduler = Rc::new(RefCell::new(super::scheduler::Scheduler::new()));
    super::scheduler::install(&lua, &scheduler).unwrap();

    lua.load(
        r#"
        task.spawn(function()
            local script = Instance.new('Script')
            assert(isscriptable(script, 'isPlayerScript') == false)
            assert(setscriptable(script, 'isPlayerScript', true) == false)
            task.wait()
            assert(isscriptable(script, 'isPlayerScript') == true)
            -- The native descriptor has no captured value. Scriptability
            -- metadata must not fabricate one when access is enabled.
            assert(not pcall(function() return script.isPlayerScript end))
            assert(setscriptable(script, 'isPlayerScript', false) == true)
            assert(isscriptable(script, 'isPlayerScript') == false)
        end)
    "#,
    )
    .exec()
    .unwrap();

    let first = super::scheduler::step(
        &lua,
        &scheduler,
        Instant::now(),
        Duration::from_millis(50),
    );
    assert!(first.errors.is_empty(), "{:?}", first.errors);
    let resumed = super::scheduler::step(
        &lua,
        &scheduler,
        Instant::now() + Duration::from_secs(1),
        Duration::from_millis(50),
    );
    assert!(resumed.errors.is_empty(), "{:?}", resumed.errors);
}

#[test]
fn scriptability_overrides_do_not_cross_lua_sessions() {
    let (lua, world) = setup();
    lua.load("local p=game:FindFirstChild('Part'); setscriptable(p, 'NetworkOwnerV3', true)")
        .exec()
        .unwrap();
    // Bind a second VM to the same world. This checks VM isolation rather
    // than merely observing two unrelated world snapshots.
    let other = Lua::new();
    signals::install(&other, &world).unwrap();
    world::install(&other, &world).unwrap();
    bindables::install(&other, &world).unwrap();
    remotes::install(&other, &world).unwrap();
    instance_helpers::install(&other, &world).unwrap();
    let hidden: bool = other
        .load("local p=game:FindFirstChild('Part'); return not isscriptable(p, 'NetworkOwnerV3') and not pcall(function() return p.NetworkOwnerV3 end)")
        .eval()
        .unwrap();
    assert!(hidden);
}

#[test]
fn isnetworkowner_checks_anchored_received_peer_and_character_assembly_honestly() {
    let snapshot = json!({
        "version": 1,
        "sequence": 1,
        "services": { "Workspace": "ws", "Players": "players" },
        "nodes": [
            {"id":"game","class_name":"DataModel","name":"game","parent":null,"properties":{},"server_owned":true},
            {"id":"ws","class_name":"Workspace","name":"Workspace","parent":"game","properties":{},"server_owned":true},
            {"id":"terrain","class_name":"Terrain","name":"Terrain","parent":"ws","properties":{"Anchored":true,"NetworkOwnerV3":1},"server_owned":true},
            {"id":"players","class_name":"Players","name":"Players","parent":"game","properties":{"LocalPlayer":{"$ref":"local_plr"}},"server_owned":true},
            {"id":"local_plr","class_name":"Player","name":"LocalTester","parent":"players","properties":{"UserId":101,"Character":{"$ref":"local_char"},"SimulationRadius":128},"server_owned":true},
            {"id":"remote_plr","class_name":"Player","name":"RemoteTester","parent":"players","properties":{"UserId":202,"Character":{"$ref":"remote_char"}},"server_owned":true},
            {"id":"local_char","class_name":"Model","name":"LocalTester","parent":"ws","properties":{"PrimaryPart":{"$ref":"local_hrp"}},"server_owned":true},
            {"id":"local_hrp","class_name":"Part","name":"HumanoidRootPart","parent":"local_char","properties":{"Anchored":false,"NetworkOwnerV3":7,"Size":{"$vector3":[2,2,1]}},"server_owned":true},
            {"id":"local_head","class_name":"Part","name":"Head","parent":"local_char","properties":{"Anchored":false,"Size":{"$vector3":[1,1,1]}},"server_owned":true},
            {"id":"neck","class_name":"Motor6D","name":"Neck","parent":"local_hrp","properties":{"Part0":{"$ref":"local_hrp"},"Part1":{"$ref":"local_head"},"Enabled":true},"server_owned":true},
            {"id":"local_hat","class_name":"Part","name":"Handle","parent":"local_char","properties":{"Anchored":false,"AssemblyRootPart":{"$ref":"local_hrp"},"Size":{"$vector3":[1,1,1]}},"server_owned":true},
            {"id":"remote_char","class_name":"Model","name":"RemoteTester","parent":"ws","properties":{"PrimaryPart":{"$ref":"remote_hrp"}},"server_owned":true},
            {"id":"remote_hrp","class_name":"Part","name":"HumanoidRootPart","parent":"remote_char","properties":{"Anchored":false,"NetworkOwnerV3":8,"Size":{"$vector3":[2,2,1]}},"server_owned":true},
            {"id":"owned_loose","class_name":"Part","name":"OwnedLoose","parent":"ws","properties":{"Anchored":false,"NetworkOwnerV3":7},"server_owned":true},
            {"id":"remote_loose","class_name":"Part","name":"RemoteLoose","parent":"ws","properties":{"Anchored":false,"NetworkOwnerV3":8},"server_owned":true},
            {"id":"server_loose","class_name":"Part","name":"ServerLoose","parent":"ws","properties":{"Anchored":false,"NetworkOwnerV3":1},"server_owned":true},
            {"id":"anchored_owned_tag","class_name":"Part","name":"AnchoredWithPeer","parent":"ws","properties":{"Anchored":true,"NetworkOwnerV3":7},"server_owned":true},
            {"id":"unknown_owner","class_name":"Part","name":"UnknownOwner","parent":"ws","properties":{"Anchored":false},"server_owned":true}
        ]
    });
    let world = Rc::new(RefCell::new(World::from_snapshot(&snapshot, None).unwrap()));
    let lua = Lua::new();
    super::enums::install(&lua).unwrap();
    super::numeric::install(&lua).unwrap();
    super::cframe::install(&lua).unwrap();
    signals::install(&lua, &world).unwrap();
    world::install(&lua, &world).unwrap();
    super::geometry::install(&lua, &world).unwrap();
    super::joint_graph::install(&world);
    bindables::install(&lua, &world).unwrap();
    remotes::install(&lua, &world).unwrap();
    instance_helpers::install(&lua, &world).unwrap();

    let ok: bool = lua
        .load(
            r#"
        local local_char = workspace:FindFirstChild("LocalTester")
        local hrp = local_char:FindFirstChild("HumanoidRootPart")
        local head = local_char:FindFirstChild("Head")
        local hat = local_char:FindFirstChild("Handle")
        local remote_hrp = workspace:FindFirstChild("RemoteTester"):FindFirstChild("HumanoidRootPart")
        local owned_loose = workspace:FindFirstChild("OwnedLoose")
        local remote_loose = workspace:FindFirstChild("RemoteLoose")
        local server_loose = workspace:FindFirstChild("ServerLoose")
        local anchored_peer = workspace:FindFirstChild("AnchoredWithPeer")
        local unknown_owner = workspace:FindFirstChild("UnknownOwner")
        local terrain = workspace:FindFirstChild("Terrain")

        -- Owned parts and local character assembly parts return true.
        assert(isnetworkowner(hrp) == true and getnetworkowner(hrp) == true)
        assert(isnetworkowner(head) == true)
        assert(isnetworkowner(hat) == true)
        assert(isnetworkowner(owned_loose) == true)

        -- Server, remote player, Terrain, anchored, and unknown-owner parts return false.
        assert(isnetworkowner(remote_hrp) == false)
        assert(isnetworkowner(remote_loose) == false)
        assert(isnetworkowner(server_loose) == false)
        assert(isnetworkowner(terrain) == false)
        assert(isnetworkowner(anchored_peer) == false)
        assert(isnetworkowner(unknown_owner) == false)

        -- Local Instance.new("Part") has no replicated server ownership; must not fabricate true.
        local local_part = Instance.new("Part")
        local_part.Parent = workspace
        assert(isnetworkowner(local_part) == false)

        -- Locally anchoring an owned part makes isnetworkowner false; locally unanchoring
        -- a server-anchored part must not fabricate ownership.
        owned_loose.Anchored = true
        assert(isnetworkowner(owned_loose) == false)
        owned_loose.Anchored = false
        assert(isnetworkowner(owned_loose) == true)
        anchored_peer.Anchored = false
        assert(isnetworkowner(anchored_peer) == false)

        -- Welding an owned assembly to an anchored part grounds the assembly.
        local anchor_block = Instance.new("Part")
        anchor_block.Anchored = true
        anchor_block.Size = Vector3.new(2, 2, 2)
        anchor_block.Parent = workspace
        local weld = Instance.new("WeldConstraint")
        weld.Part0 = owned_loose
        weld.Part1 = anchor_block
        weld.Parent = workspace
        assert(isnetworkowner(owned_loose) == false)
        weld:Destroy()
        assert(isnetworkowner(owned_loose) == true)

        -- NetworkOwnerV3 cannot be forged from Lua even after setscriptable(..., true).
        setscriptable(unknown_owner, "NetworkOwnerV3", true)
        assert(not pcall(function() unknown_owner.NetworkOwnerV3 = 7 end))
        assert(isnetworkowner(unknown_owner) == false)

        -- Validation errors for non-Instances, non-BaseParts, wrong arity, and destroyed parts.
        assert(not pcall(function() isnetworkowner() end))
        assert(not pcall(function() isnetworkowner(owned_loose, owned_loose) end))
        assert(not pcall(function() isnetworkowner(nil) end))
        assert(not pcall(function() isnetworkowner(123) end))
        assert(not pcall(function() isnetworkowner(game) end))
        assert(not pcall(function() isnetworkowner(local_char) end))
        local temp = Instance.new("Part")
        temp:Destroy()
        assert(not pcall(function() isnetworkowner(temp) end))
        return true
    "#,
        )
        .eval()
        .unwrap();
    assert!(ok);

    // Instance from another world must be rejected.
    let other_world = Rc::new(RefCell::new(
        World::from_snapshot(
            &json!({"version":1,"sequence":1,"services":{},"nodes":[
                {"id":"foreign","class_name":"Part","name":"Foreign","parent":null,"properties":{"Anchored":false,"NetworkOwnerV3":7},"server_owned":true}
            ]}),
            None,
        )
        .unwrap(),
    ));
    let foreign = world::instance(&lua, &other_world, "foreign").unwrap();
    lua.globals().set("foreign_part", foreign).unwrap();
    assert!(lua
        .load("return isnetworkowner(foreign_part)")
        .eval::<bool>()
        .is_err());
}

#[test]
fn instance_helper_closures_are_marked_and_excluded_from_renv() {
    let (lua, world) = setup();
    super::integrity::install(&lua).unwrap();
    super::scheduler::install(
        &lua,
        &Rc::new(RefCell::new(super::scheduler::Scheduler::new())),
    )
    .unwrap();
    super::closures::install(&lua).unwrap();
    super::source_helpers::install(&lua, &world).unwrap();
    instance_helpers::install(&lua, &world).unwrap();
    super::lifecycle::install(&lua, &world).unwrap();

    let ok: bool = lua
        .load(
            r#"
        local executor_fns = {
            cloneref, clonereference, compareinstances,
            gethiddenproperty, sethiddenproperty, isscriptable, setscriptable,
            getcallbackvalue, getcallbackfunction, getcallbackmember,
            setcallbackvalue, setcallbackfunction, setcallbackmember,
            getcallbackthread, setcallbackthread,
            getinstancelist, getinstancecache,
            getnetworkowner, isnetworkowner,
            getsimulationradius, getsimradius,
            getinstances, getnilinstances, getscripts,
            cache.invalidate, cache.iscached, cache.cached,
            cache.replace, cache.cloneref, cache.compareinstances,
        }
        for index, fn_val in ipairs(executor_fns) do
            assert(type(fn_val) == "function", "missing function at " .. tostring(index))
            assert(isexecutorclosure(fn_val), "expected executor closure at " .. tostring(index))
        end

        assert(not isexecutorclosure(Instance.new))
        assert(not isexecutorclosure(typeof))
        assert(not isexecutorclosure(rawequal))

        local renv = getrenv()
        for _, forbidden in ipairs({
            "cloneref", "clonereference", "compareinstances",
            "gethiddenproperty", "sethiddenproperty", "isscriptable", "setscriptable",
            "getcallbackvalue", "getcallbackfunction", "getcallbackmember",
            "setcallbackvalue", "setcallbackfunction", "setcallbackmember",
            "getcallbackthread", "setcallbackthread",
            "getinstancelist", "getinstancecache",
            "getnetworkowner", "isnetworkowner",
            "getsimulationradius", "getsimradius",
            "getinstances", "getnilinstances", "getscripts", "cache",
        }) do
            assert(renv[forbidden] == nil, "leaked into getrenv: " .. forbidden)
        end
        return true
    "#,
        )
        .eval()
        .unwrap();
    assert!(ok);
}
