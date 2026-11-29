use super::*;
use serde_json::json;
use std::{cell::RefCell, rc::Rc};

fn lua_and_world() -> (Lua, super::super::world::WorldRef) {
    let world=super::super::world::World::from_snapshot(&json!({"version":1,"nodes":[{"id":"registry","class_name":"SharedTableRegistry","name":"SharedTableRegistry"}],"services":{"SharedTableRegistry":"registry"}}),None).unwrap();
    (Lua::new(), Rc::new(RefCell::new(world)))
}

#[test]
fn cycles_clone_identity_and_freeze_follow_shared_table_semantics() {
    let (lua, world) = lua_and_world();
    let registry = SharedTableRegistry::default();
    super::super::world::install(&lua, &world).unwrap();
    super::super::numeric::install(&lua).unwrap();
    super::super::cframe::install(&lua).unwrap();
    install(&lua, &world, registry).unwrap();
    lua.load(
        r#"
        local inner = {}; inner.self = inner
        local t = SharedTable.new({n = 4, child = inner, v=Vector3.new(1,2,3), cf=CFrame.new(4,5,6)})
        assert(typeof(t) == "SharedTable" and t.n == 4 and t.child == t.child.self)
        assert(typeof(t.v)=="Vector3" and t.v.X==1 and typeof(t.cf)=="CFrame" and t.cf.X==4)
        local shallow=t:clone(); assert(shallow ~= t and shallow.child == t.child)
        local deep=t:clone(true); assert(deep.child ~= t.child and deep.child == deep.child.self)
        local frozen=t:cloneAndFreeze(true)
        assert(frozen:isFrozen() and frozen.child:isFrozen() and frozen:size()==4)
        assert(not pcall(function() frozen.n=8 end))
        assert(not pcall(function() frozen.child.x=1 end))
        t:clear(); assert(t:size()==0)
    "#,
    )
    .exec()
    .unwrap();
}

#[test]
fn update_callback_runs_without_a_table_lock_and_increment_returns_old_value() {
    let (lua, world) = lua_and_world();
    let registry = SharedTableRegistry::default();
    super::super::world::install(&lua, &world).unwrap();
    super::super::numeric::install(&lua).unwrap();
    super::super::cframe::install(&lua).unwrap();
    install(&lua, &world, registry).unwrap();
    lua.load(
        r#"
        local t=SharedTable.new({count=2})
        assert(t:increment("count",3)==2 and t.count==5)
        local first=true
        t:update("count",function(old)
            if first then first=false; t.side_effect="ran outside lock" end
            return old+1
        end)
        assert(t.count==6 and t.side_effect=="ran outside lock")
    "#,
    )
    .exec()
    .unwrap();
}

#[test]
fn registry_shares_tables_and_codec_resolves_ids_in_another_vm() {
    let registry = SharedTableRegistry::default();
    let (lua_a, world) = lua_and_world();
    super::super::world::install(&lua_a, &world).unwrap();
    super::super::numeric::install(&lua_a).unwrap();
    super::super::cframe::install(&lua_a).unwrap();
    install(&lua_a, &world, registry.clone()).unwrap();
    let service = super::super::world::instance(&lua_a, &world, "registry").unwrap();
    lua_a.globals().set("registryService", service).unwrap();
    lua_a.load("local t=SharedTable.new({value=41}); registryService:SetSharedTable('shared',t); assert(registryService:GetSharedTable('shared')==t)").exec().unwrap();
    let (lua_b, world_b) = lua_and_world();
    super::super::world::install(&lua_b, &world_b).unwrap();
    super::super::numeric::install(&lua_b).unwrap();
    super::super::cframe::install(&lua_b).unwrap();
    install(&lua_b, &world_b, registry.clone()).unwrap();
    let service_b = super::super::world::instance(&lua_b, &world_b, "registry").unwrap();
    lua_b.globals().set("registryService", service_b).unwrap();
    lua_b
        .load("local t=registryService:GetSharedTable('shared'); assert(t.value==41); t.value=42")
        .exec()
        .unwrap();
    lua_a
        .load("assert(registryService:GetSharedTable('shared').value==42)")
        .exec()
        .unwrap();
    let stored = registry.get_registered("shared").unwrap();
    let wrapped = wrapper_value(&lua_a, &registry, stored).unwrap();
    let encoded = super::super::values::to_json(&lua_a, &wrapped).unwrap();
    assert_eq!(
        encoded,
        json!({"$shared_table_ref":registry.get_registered("shared").unwrap().id})
    );
    let decoded = super::super::values::from_json(&lua_b, &encoded).unwrap();
    assert!(matches!(decoded, Value::UserData(_)));
}

#[test]
fn invalid_values_keys_foreign_pool_and_cross_vm_identity_are_rejected() {
    let (lua, world) = lua_and_world();
    let pool = SharedTableRegistry::default();
    super::super::world::install(&lua, &world).unwrap();
    super::super::numeric::install(&lua).unwrap();
    super::super::cframe::install(&lua).unwrap();
    install(&lua, &world, pool.clone()).unwrap();
    lua.load(
        r#"
        local t=SharedTable.new()
        assert(not pcall(function() t[-1]=1 end))
        assert(not pcall(function() t[1.5]=1 end))
        assert(not pcall(function() t.fn=function() end end))
        assert(not pcall(function() t.child={} end))
        assert(not pcall(function() SharedTable.new({}, {}) end))
    "#,
    )
    .exec()
    .unwrap();
    let data = pool.create().unwrap();
    let other = SharedTableRegistry::default();
    assert!(!other.contains(&data));
}

#[test]
fn generalized_iteration_len_and_static_shared_table_library_functions_work_cleanly() {
    let (lua, world) = lua_and_world();
    let pool = SharedTableRegistry::default();
    super::super::world::install(&lua, &world).unwrap();
    super::super::enums::install(&lua).unwrap();
    super::super::numeric::install(&lua).unwrap();
    super::super::cframe::install(&lua).unwrap();
    super::super::misc_values::install(&lua, &world).unwrap();
    install(&lua, &world, pool).unwrap();

    lua.load(
        r#"
        assert(table.isfrozen(SharedTable))
        local empty = SharedTable.new()
        local empty_nil = SharedTable.new(nil)
        assert(#empty == 0 and SharedTable.size(empty) == 0 and #empty_nil == 0)
        assert(not SharedTable.isFrozen(empty))

        local iter_empty = 0
        for _k, _v in empty do
            iter_empty += 1
        end
        assert(iter_empty == 0)

        -- Direct generalized iteration + # operator + high uint32 key (u32::MAX)
        local st = SharedTable.new({"alpha", "beta", "gamma"})
        assert(#st == 3 and SharedTable.size(st) == 3)
        st[4294967295] = "max_u32"
        st.greeting = "hello"
        st.waypoint = PathWaypoint.new(Vector3.new(1, 2, 3), Enum.PathWaypointAction.Jump, "Gap")
        assert(#st == 6 and SharedTable.size(st) == 6)

        local seen = {}
        local count = 0
        for k, v in st do
            seen[k] = v
            count += 1
        end
        assert(count == 6)
        assert(seen[1] == "alpha" and seen[2] == "beta" and seen[3] == "gamma")
        assert(seen[4294967295] == "max_u32" and seen.greeting == "hello")
        assert(seen.waypoint == PathWaypoint.new(Vector3.new(1, 2, 3), Enum.PathWaypointAction.Jump, "Gap"))

        -- Static library functions: increment, update, clone, cloneAndFreeze, isFrozen, size, clear
        st.counter = 10
        assert(SharedTable.increment(st, "counter", 5) == 10)
        assert(st.counter == 15)
        assert(not pcall(function() SharedTable.increment(st, "missing_key", 1) end))
        assert(not pcall(function() SharedTable.increment(st, "greeting", 1) end))
        assert(not pcall(function() SharedTable.increment(st, "counter", "5") end))

        SharedTable.update(st, "created_via_update", function(old)
            assert(old == nil)
            return 100
        end)
        assert(st.created_via_update == 100)
        SharedTable.update(st, "created_via_update", function(old)
            assert(old == 100)
            return nil
        end)
        assert(st.created_via_update == nil)

        local nested = SharedTable.new({inner = SharedTable.new({val = 7})})
        local shallow = SharedTable.clone(nested)
        assert(shallow ~= nested and shallow.inner == nested.inner and not SharedTable.isFrozen(shallow))
        local deep = SharedTable.clone(nested, true)
        assert(deep ~= nested and deep.inner ~= nested.inner and deep.inner.val == 7)
        local frozen = SharedTable.cloneAndFreeze(nested, true)
        assert(SharedTable.isFrozen(frozen) and SharedTable.isFrozen(frozen.inner))
        assert(not pcall(function() SharedTable.clear(frozen) end))
        assert(not pcall(function() SharedTable.increment(frozen, "inner", 1) end))
        assert(not pcall(function() SharedTable.clone(nested, "not_bool") end))

        -- User keys named after SharedTable methods are never shadowed when stored
        local custom_keys = SharedTable.new({size = 99, clone = "stored_clone", clear = true})
        assert(custom_keys.size == 99 and custom_keys.clone == "stored_clone" and custom_keys.clear == true)
        assert(SharedTable.size(custom_keys) == 3 and #custom_keys == 3)

        SharedTable.clear(st)
        assert(#st == 0 and SharedTable.size(st) == 0)
    "#,
    )
    .exec()
    .unwrap();
}

#[test]
fn arc_byte_buffers_and_json_payloads_share_storage_in_o1_across_clones_and_vms() {
    let pool = SharedTableRegistry::default();
    let (lua_a, world_a) = lua_and_world();
    super::super::world::install(&lua_a, &world_a).unwrap();
    super::super::enums::install(&lua_a).unwrap();
    super::super::numeric::install(&lua_a).unwrap();
    super::super::cframe::install(&lua_a).unwrap();
    super::super::misc_values::install(&lua_a, &world_a).unwrap();
    install(&lua_a, &world_a, pool.clone()).unwrap();
    let svc_a = super::super::world::instance(&lua_a, &world_a, "registry").unwrap();
    lua_a.globals().set("reg", svc_a).unwrap();

    lua_a
        .load(
            r#"
        local big_key = string.rep("K", 4096)
        local big_payload = string.rep("PayloadBytes!", 8192)
        local cat = CatalogSearchParams.new()
        cat.SearchKeyword = "shared-catalog"
        local src = SharedTable.new()
        src[big_key] = big_payload
        src.catalog = cat
        local cloned = SharedTable.cloneAndFreeze(src, true)
        reg:SetSharedTable("source", src)
        reg:SetSharedTable("cloned", cloned)
    "#,
        )
        .exec()
        .unwrap();

    let source_ref = pool.get_registered("source").unwrap();
    let cloned_ref = pool.get_registered("cloned").unwrap();
    assert!(!Arc::ptr_eq(&source_ref, &cloned_ref));

    {
        let src_guard = lock(&source_ref).unwrap();
        let dst_guard = lock(&cloned_ref).unwrap();
        let mut matched_big_str = false;
        let mut matched_json = false;
        for ((sk, sv), (dk, dv)) in src_guard.entries.iter().zip(dst_guard.entries.iter()) {
            if let (Key::Text(sk_arc), Key::Text(dk_arc)) = (sk, dk) {
                assert!(
                    Arc::ptr_eq(sk_arc, dk_arc),
                    "Key::Text Arc<[u8]> must share buffer in O(1)"
                );
            }
            match (sv, dv) {
                (Stored::String(sa), Stored::String(da)) => {
                    assert!(
                        Arc::ptr_eq(sa, da),
                        "Stored::String Arc<[u8]> must share buffer in O(1)"
                    );
                    matched_big_str = sa.len() > 65_536;
                }
                (Stored::Json(ja), Stored::Json(jb)) => {
                    assert!(
                        Arc::ptr_eq(ja, jb),
                        "Stored::Json Arc<Json> must share payload in O(1)"
                    );
                    matched_json = true;
                }
                _ => {}
            }
        }
        assert!(matched_big_str && matched_json);
    }

    // Verify a second isolated Actor VM reads the exact bytes and CatalogSearchParams cleanly
    let (lua_b, world_b) = lua_and_world();
    super::super::world::install(&lua_b, &world_b).unwrap();
    super::super::enums::install(&lua_b).unwrap();
    super::super::numeric::install(&lua_b).unwrap();
    super::super::cframe::install(&lua_b).unwrap();
    super::super::misc_values::install(&lua_b, &world_b).unwrap();
    install(&lua_b, &world_b, pool).unwrap();
    let svc_b = super::super::world::instance(&lua_b, &world_b, "registry").unwrap();
    lua_b.globals().set("reg", svc_b).unwrap();
    lua_b
        .load(
            r#"
        local cloned = reg:GetSharedTable("cloned")
        assert(SharedTable.isFrozen(cloned) and #cloned == 2)
        assert(cloned[string.rep("K", 4096)] == string.rep("PayloadBytes!", 8192))
        assert(cloned.catalog.SearchKeyword == "shared-catalog")
    "#,
        )
        .exec()
        .unwrap();
}
