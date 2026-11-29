use super::{DATA, EnumItem, EnumType, Item, catalog, enum_item, enum_item_matches, install};
use crate::rust_host::values;
use mlua::{Lua, Value};
use serde_json::json;

fn runtime() -> Lua {
    let lua = Lua::new();
    install(&lua).expect("Enum install");
    lua
}

#[test]
fn enum_install_is_lazy_and_keeps_vm_heap_tiny() {
    assert_eq!(std::mem::size_of::<Item>(), 24);
    assert_eq!(std::mem::size_of::<EnumType>(), 16);
    assert_eq!(std::mem::size_of::<EnumItem>(), 40);

    // Every `&'static str` in the static catalog must point directly into `DATA`.
    let data_range = DATA.as_ptr() as usize..DATA.as_ptr() as usize + DATA.len();
    for (&enum_name, items) in catalog() {
        assert!(data_range.contains(&(enum_name.as_ptr() as usize)));
        assert_eq!(items.len(), items.capacity());
        for item in items {
            assert!(data_range.contains(&(item.name.as_ptr() as usize)));
        }
    }

    let lua = Lua::new();
    lua.gc_collect().expect("initial gc");
    let before = lua.used_memory();
    install(&lua).expect("Enum install");
    lua.gc_collect().expect("post-install gc");
    let after = lua.used_memory();
    let delta = after.saturating_sub(before);

    // Force full catalog materialization afterwards to measure what eager install used to cost.
    lua.load("for _, e in ipairs(Enum:GetEnums()) do e:GetEnumItems() end")
        .exec()
        .expect("materialize all enums");
    lua.gc_collect().expect("post-materialize gc");
    let full_materialized = lua.used_memory();
    println!(
        "enum_install lua.used_memory(): bare_vm={before} B, after_install={after} B (delta={delta} B), full_materialized={full_materialized} B (saved={} B)",
        full_materialized.saturating_sub(after)
    );

    assert!(
        delta < 16 * 1024 && after < 512 * 1024,
        "expected Enum install heap delta < 16 KiB (total < 512 KiB over bare Lua::new()={before} B), got after={after} B (delta={delta} B)"
    );
    assert!(
        full_materialized.saturating_sub(after) > 512 * 1024,
        "expected lazy install ({after} B) to be drastically smaller than full materialization ({full_materialized} B)"
    );
}

#[test]
fn enum_lookup_accepts_colon_and_bound_dot_calls() {
    runtime()
        .load(
            r#"
        local e=Enum.BulkMoveMode
        assert(e:FromName("FireAllEvents")==e.FireAllEvents)
        assert(e:FromValue(1)==e.FireCFrameChanged)
        assert(e.FromName("FireAllEvents")==e.FireAllEvents)
        assert(e.FromValue(1)==e.FireCFrameChanged)
        assert(e:FromName("missing")==nil and e:FromValue(-1)==nil)
        assert(not pcall(e.FromName,Enum.Material,"FireAllEvents"))
        assert(not pcall(e.FromValue,e,1,2))
    "#,
        )
        .exec()
        .unwrap();
}

#[test]
fn enum_items_are_canonical_read_only_and_have_aliases() {
    let lua = runtime();
    let (same, val, name, type_name, alias, count): (bool, i32, String, String, bool, usize) = lua
        .load(
            r#"
            local key = Enum.KeyCode.Unknown
            local items = Enum.KeyCode:GetEnumItems()
            return rawequal(key, Enum.KeyCode.None), key.Value, key.Name,
                tostring(key.EnumType),
                rawequal(Enum.RaycastFilterType.Blacklist, Enum.RaycastFilterType.Exclude)
                    and rawequal(Enum.RaycastFilterType.Whitelist, Enum.RaycastFilterType.Include)
                    and Enum.RaycastFilterType.Blacklist == Enum.RaycastFilterType.Exclude,
                #Enum:GetEnums()
        "#,
        )
        .eval()
        .expect("enum behavior");
    assert!(same);
    assert_eq!((val, name, type_name), (0, "None".into(), "KeyCode".into()));
    assert!(alias);
    assert!(count >= 80);
    let write_ok: bool = lua
        .load(
            r#"
            return table.isfrozen(Enum)
                and not pcall(function() Enum.KeyCode.None.Value = 7 end)
                and not pcall(function() Enum.KeyCode.None = 7 end)
                and not pcall(function() Enum.Other = 1 end)
                and not pcall(function() rawset(Enum, "Other", 1) end)
                and not pcall(function() setmetatable(Enum, {}) end)
        "#,
        )
        .eval()
        .expect("enum write probe");
    assert!(write_ok);
}

#[test]
fn enum_rawequal_identity_holds_across_all_materialization_paths() {
    let lua = runtime();

    // Materialize items first via Rust `enum_item` and JSON `$enum` decode BEFORE Luau touches those types.
    let rust_normal = enum_item(&lua, "NormalId", "Top").expect("NormalId.Top");
    let json_named = values::from_json(
        &lua,
        &json!({"$enum":{"type":"EasingStyle","name":"Bounce","value":6}}),
    )
    .expect("decode named $enum");
    let json_compact = values::from_json(
        &lua,
        &json!({"$enum":{"type":"PathWaypointAction","value":1}}),
    )
    .expect("decode compact $enum");

    let globals = lua.globals();
    globals.set("__rust_normal", rust_normal).unwrap();
    globals.set("__json_named", json_named).unwrap();
    globals.set("__json_compact", json_compact).unwrap();

    lua.load(
        r#"
        -- First touch via FromName, FromValue, and GetEnumItems on cold EnumTypes:
        local from_name_first = Enum.PathStatus:FromName("ClosestNoPath")
        local from_value_first = Enum.CameraType:FromValue(6)
        local axis_items = Enum.Axis:GetEnumItems()

        assert(rawequal(from_name_first, Enum.PathStatus.ClosestNoPath))
        assert(rawequal(from_name_first, Enum.PathStatus:FromValue(1)))
        assert(rawequal(from_value_first, Enum.CameraType.Scriptable))
        assert(rawequal(from_value_first, Enum.CameraType:FromName("Scriptable")))
        assert(rawequal(axis_items[2], Enum.Axis.Y))
        assert(rawequal(axis_items[2], Enum.Axis:FromName("Y")))
        assert(rawequal(axis_items[2], Enum.Axis:FromValue(1)))

        -- First touch via Rust helper & $enum codec matches subsequent Luau lookups:
        assert(rawequal(__rust_normal.EnumType, Enum.NormalId))
        assert(rawequal(__rust_normal, Enum.NormalId.Top))
        assert(rawequal(__rust_normal, Enum.NormalId:FromName("Top")))
        assert(rawequal(__rust_normal, Enum.NormalId:FromValue(1)))

        assert(rawequal(__json_named.EnumType, Enum.EasingStyle))
        assert(rawequal(__json_named, Enum.EasingStyle.Bounce))
        assert(rawequal(__json_compact.EnumType, Enum.PathWaypointAction))
        assert(rawequal(__json_compact, Enum.PathWaypointAction.Jump))

        -- KeyCode self-field & repeated EnumType / EnumItem accesses:
        assert(rawequal(Enum.KeyCode, Enum.KeyCode))
        assert(rawequal(Enum.KeyCode.A, Enum.KeyCode.A))
        assert(rawequal(Enum.KeyCode.A.KeyCode, Enum.KeyCode.A))
        assert(Enum.NormalId.Top.KeyCode == nil)
        assert(rawequal(Enum.KeyCode.A.EnumType, Enum.KeyCode))

        -- GetEnums() (both dot and colon) preserves catalog order and canonical EnumType identity
        -- for types accessed both BEFORE and AFTER GetEnums():
        local pre_accessed = Enum.KeyCode
        local all_dot = Enum.GetEnums()
        local all_colon = Enum:GetEnums()
        assert(#all_dot == #all_colon and #all_dot >= 600)
        local saw_keycode = false
        for i = 1, #all_dot do
            local entry = all_dot[i]
            assert(rawequal(entry, all_colon[i]))
            assert(rawequal(entry, Enum[entry.Name]))
            if i > 1 then
                assert(all_dot[i - 1].Name < entry.Name)
            end
            if entry.Name == "KeyCode" then
                assert(rawequal(entry, pre_accessed))
                saw_keycode = true
            end
        end
        assert(saw_keycode)
        assert(rawequal(Enum.ZIndexBehavior, all_dot[#all_dot]))
    "#,
    )
    .exec()
    .expect("rawequal identity across all enum paths");
}

#[test]
fn enum_unknown_member_rejected_and_tag_round_trip_preserves_identity() {
    let lua = runtime();
    let unknown: bool = lua
        .load(
            r#"
            return Enum.NoSuchEnum == nil
                and Enum[123] == nil
                and Enum[false] == nil
                and type(Enum) == "table"
                and typeof(Enum) == "table"
                and typeof(Enum.KeyCode) == "Enum"
                and typeof(Enum.KeyCode.A) == "EnumItem"
                and not pcall(function() return Enum.KeyCode.NotARealKey end)
        "#,
        )
        .eval()
        .expect("unknown enum probe");
    assert!(unknown);
    let tag = json!({"$enum":{"type":"EasingStyle","name":"Bounce","value":6}});
    let decoded = values::from_json(&lua, &tag).expect("decode enum");
    let encoded = values::to_json(&lua, &decoded).expect("encode enum");
    assert_eq!(encoded, tag);
    let value_only = values::from_json(
        &lua,
        &json!({"$enum":{"type":"PathWaypointAction","value":1}}),
    )
    .expect("decode compact enum");
    let Value::UserData(item) = value_only else {
        panic!("expected EnumItem")
    };
    assert!(enum_item_matches(&item, "PathWaypointAction").expect("item type"));
}
