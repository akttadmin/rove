use super::*;

fn setup() -> Lua {
    let lua = Lua::new();
    super::super::numeric::install(&lua).expect("numeric bindings install");
    super::super::cframe::install(&lua).expect("cframe bindings install");
    install(&lua).expect("value bindings install");
    lua
}

fn setup_with_misc() -> (Lua, super::super::world::WorldRef) {
    let lua = setup();
    super::super::enums::install(&lua).expect("enum bindings install");
    let world = std::rc::Rc::new(std::cell::RefCell::new(
        super::super::world::World::from_snapshot(
            &json!({"version":1,"sequence":0,"nodes":[]}),
            None,
        )
        .expect("empty world"),
    ));
    super::super::misc_values::install(&lua, &world).expect("misc value bindings install");
    (lua, world)
}

#[test]
fn udim_and_udim2_constructors_arithmetic_and_tags_match_wire_shape() {
    let lua = setup();
    let value: Value = lua.load("local a=UDim.new(0.25, 10.8); local b=UDim2.fromOffset(4, 8); return UDim2.new(a, UDim.new(0.5, -3)) + b").eval().unwrap();
    let json = values::to_json(&lua, &value).unwrap();
    assert_eq!(
        json,
        json!({"$udim2":[{"$udim":[0.25,14]},{"$udim":[0.5,5]}]})
    );
    let rebuilt = values::from_json(&lua, &json).unwrap();
    assert_eq!(values::to_json(&lua, &rebuilt).unwrap(), json);
    let fields: (f64, i32) = lua
        .load("local u=UDim.new(0.5, 4); return u.Scale,u.Offset")
        .eval()
        .unwrap();
    assert_eq!(fields, (0.5, 4));
}

#[test]
fn number_range_rejects_reversed_bounds_and_round_trips() {
    let lua = setup();
    let value: Value = lua.load("return NumberRange.new(1.25, 8)").eval().unwrap();
    let json = values::to_json(&lua, &value).unwrap();
    assert_eq!(json, json!({"$number_range":[1.25,8.0]}));
    assert!(lua
        .load("return NumberRange.new(2, 1)")
        .eval::<Value>()
        .is_err());
    assert_eq!(
        values::to_json(&lua, &values::from_json(&lua, &json).unwrap()).unwrap(),
        json
    );
}

#[test]
fn rect_sorts_bounds_returns_vector2_and_round_trips() {
    let lua = setup();
    let value: Value = lua
        .load("return Rect.new(Vector2.new(8, 9), Vector2.new(-2, 3))")
        .eval()
        .unwrap();
    let json = values::to_json(&lua, &value).unwrap();
    assert_eq!(
        json,
        json!({"$rect":[{"$vector2":[-2.0,3.0]},{"$vector2":[8.0,9.0]}]})
    );
    let got: (f32, f32, f64, f64) = lua
        .load("local r=Rect.new(8,9,-2,3); return r.Min.X,r.Min.Y,r.Width,r.Height")
        .eval()
        .unwrap();
    assert_eq!(got, (-2.0, 3.0, 10.0, 6.0));
    assert_eq!(
        values::to_json(&lua, &values::from_json(&lua, &json).unwrap()).unwrap(),
        json
    );
}

#[test]
fn physical_properties_preserves_defaults_clamps_and_wire_tag() {
    let lua = setup();
    let value: Value = lua
        .load("return PhysicalProperties.new(-2, 3, 0.5)")
        .eval()
        .unwrap();
    let json = values::to_json(&lua, &value).unwrap();
    assert_eq!(
        json,
        json!({"$physical_properties":[0.0001f32,2.0f32,0.5f32,1.0f32,1.0f32,0.0f32]})
    );
    let rebuilt = values::from_json(&lua, &json).unwrap();
    assert_eq!(values::to_json(&lua, &rebuilt).unwrap(), json);
}

#[test]
fn snapshot_decode_does_not_call_replaced_global_constructors() {
    let lua = setup();
    lua.load("UDim={new=function() error('must not run') end}; NumberRange={new=function() error('must not run') end}").exec().unwrap();
    for json in [json!({"$udim":[0.5,3]}), json!({"$number_range":[1.0,2.0]})] {
        let v = values::from_json(&lua, &json).unwrap();
        assert_eq!(values::to_json(&lua, &v).unwrap(), json);
    }
}

#[test]
fn value_userdata_is_readonly_and_overloads_reject_invalid_shapes() {
    let lua = setup();
    let checks: (bool, bool, bool, bool, bool, bool, bool) = lua
        .load(
            r#"
            local u=UDim.new(1, 2)
            local n=NumberRange.new(1, 2)
            local r=Rect.new(1, 2, 3, 4)
            local p=PhysicalProperties.new(1, 0.5, 0.2)
            local function readonly(v, key)
                return not pcall(function() v[key]=0 end)
            end
            return
                readonly(u, "Scale"), readonly(n, "Min"), readonly(r, "Width"),
                readonly(p, "Density"),
                not pcall(function() NumberRange.new() end),
                not pcall(function() Rect.new(Vector3.new(1, 2, 3), Vector3.new(4, 5, 6)) end),
                not pcall(function() PhysicalProperties.new(1, 2) end)
            "#,
        )
        .eval()
        .unwrap();
    assert_eq!(checks, (true, true, true, true, true, true, true));
}

#[test]
fn legacy_physical_properties_decode_to_canonical_six_component_values() {
    let lua = setup();
    let legacy = json!({"$physical_properties":[2,0.5,0.25,4,6]});
    let value = values::from_json(&lua, &legacy).unwrap();
    assert_eq!(
        values::to_json(&lua, &value).unwrap(),
        json!({"$physical_properties":[2.,0.5,0.25,4.,6.,0.]})
    );
    assert!(values::from_json(&lua, &json!({"$physical_properties":[2,0.5,0.25,4]})).is_err());
    assert!(
        values::from_json(&lua, &json!({"$physical_properties":[2,0.5,0.25,4,6,0,1]})).is_err()
    );
}

#[test]
fn color3_hex_hsv_static_to_hsv_and_lerp_cover_valid_and_error_cases() {
    let lua = setup();
    let ok: bool = lua
        .load(
            r##"
            local c1 = Color3.fromHex("#ff8000")
            local c2 = Color3.fromHex("FF8000")
            local c3 = Color3.fromHex("#f0a")
            local c4 = Color3.fromHex("F0A")
            assert(c1 == c2)
            assert(c3 == c4 and c3 == Color3.fromRGB(255, 0, 170))
            assert(c1:ToHex() == "ff8000")
            assert(c3:ToHex() == "ff00aa")
            assert(Color3.new(2, -1, 0.5):ToHex() == "ff0080")

            local hsv_c = Color3.fromHSV(0.25, 0.5, 0.8)
            local h1, s1, v1 = hsv_c:ToHSV()
            local h2, s2, v2 = Color3.toHSV(hsv_c)
            assert(h1 == h2 and s1 == s2 and v1 == v2)
            assert(math.abs(h1 - 0.25) < 1e-9 and math.abs(s1 - 0.5) < 1e-9 and math.abs(v1 - 0.8) < 1e-9)

            local rh, rs, rv = Color3.toHSV(Color3.fromRGB(255, 0, 0))
            assert(rh == 1 and rs == 1 and rv == 1)
            local bh, bs, bv = Color3.toHSV(Color3.new(0, 0, 0))
            assert(bh == 0 and bs == 0 and bv == 0)

            local lerped = Color3.new(0, 0.2, 1):Lerp(Color3.new(1, 0.6, 0), 0.25)
            assert(math.abs(lerped.R - 0.25) < 1e-9)
            assert(math.abs(lerped.G - 0.3) < 1e-9)
            assert(math.abs(lerped.B - 0.75) < 1e-9)
            return true
            "##,
        )
        .eval()
        .unwrap();
    assert!(ok);

    for bad in [
        "Color3.fromHex('')",
        "Color3.fromHex('#')",
        "Color3.fromHex('#12')",
        "Color3.fromHex('1234')",
        "Color3.fromHex('#12345')",
        "Color3.fromHex('#1234567')",
        "Color3.fromHex('#12345678')",
        "Color3.fromHex('##fff')",
        "Color3.fromHex('0x112233')",
        "Color3.fromHex('#12345g')",
        "Color3.fromHex('zzz')",
        "Color3.fromHex(123)",
        "Color3.fromHex(nil)",
        "Color3.fromHex('#fff', '#000')",
        "Color3.toHSV()",
        "Color3.toHSV('not a color')",
        "Color3.toHSV(Color3.new(), Color3.new())",
        "Color3.fromHSV(0/0, 1, 1)",
        "Color3.fromHSV(1, math.huge, 1)",
        "Color3.new():Lerp(Color3.new(1,1,1), 0/0)",
        "Color3.new():Lerp('bad', 0.5)",
        "Color3.toHSV = nil",
    ] {
        let err = lua.load(bad).exec().expect_err(bad);
        assert!(
            matches!(
                err,
                Error::RuntimeError(_)
                    | Error::CallbackError { .. }
                    | Error::FromLuaConversionError { .. }
            ),
            "unexpected error variant for {bad}: {err:?}"
        );
    }
    let hex_err = lua
        .load("return Color3.fromHex('bad-hex')")
        .eval::<Value>()
        .unwrap_err();
    assert!(
        matches!(hex_err, Error::RuntimeError(_))
            || matches!(hex_err, Error::CallbackError { ref cause, .. } if matches!(**cause, Error::RuntimeError(_))),
        "expected RuntimeError on invalid hex, got {hex_err:?}"
    );
}

#[test]
fn udim_and_udim2_operators_unary_minus_aliases_and_lerp() {
    let lua = setup();
    let ok: bool = lua
        .load(
            r#"
            local u1 = UDim.new(0.25, 12)
            local u2 = UDim.new(0.75, -4)
            assert(u1 + u2 == UDim.new(1.0, 8))
            assert(u1 - u2 == UDim.new(-0.5, 16))
            assert(-u1 == UDim.new(-0.25, -12))
            local neg_zero = -UDim.new(0, 5)
            assert(neg_zero == UDim.new(0, -5) and tostring(neg_zero) == "0, -5")

            local a = UDim2.fromScale(0.2, 0.8)
            local b = UDim2.fromOffset(10, -20)
            local sum = a + b
            assert(sum == UDim2.new(0.2, 10, 0.8, -20))
            assert(sum - b == a)
            assert(-sum == UDim2.new(-0.2, -10, -0.8, 20))
            assert(sum.Width == sum.X and sum.Height == sum.Y)
            assert(sum.Width == UDim.new(0.2, 10) and sum.Height == UDim.new(0.8, -20))

            local mid = UDim2.new(0, 0, 1, 10):Lerp(UDim2.new(1, 21, 0, -10), 0.5)
            assert(mid == UDim2.new(0.5, 10, 0.5, 0))
            return true
            "#,
        )
        .eval()
        .unwrap();
    assert!(ok);

    for bad in [
        "return UDim.new(1, 2) + 5",
        "return UDim.new(1, 2) - UDim2.new()",
        "return UDim2.new() + UDim.new(1, 2)",
        "return UDim2.new() - 3",
        "return UDim2.fromScale(0.5)",
        "return UDim2.fromScale('0.5', 0.5)",
        "return UDim2.fromOffset(10)",
        "return UDim2.fromOffset(10, 1e20)",
        "return UDim2.new():Lerp(UDim.new(), 0.5)",
        "return UDim2.new():Lerp(UDim2.new(), 0/0)",
        "UDim2.fromScale = nil",
    ] {
        assert!(lua.load(bad).exec().is_err(), "must reject {bad}");
    }
}

#[test]
fn ray_rect_and_region3_cover_overloads_grid_expansion_and_errors() {
    let check_lua = |lua: &Lua| {
        let ok: bool = lua
            .load(
                r#"
                local r0 = Rect.new()
                assert(r0.Min == Vector2.zero and r0.Max == Vector2.zero and r0.Width == 0 and r0.Height == 0)
                local r1 = Rect.new(Vector2.new(10, -2), Vector2.new(3, 6))
                local r2 = Rect.new(3, -2, 10, 6)
                assert(r1 == r2)
                assert(r1.Min == Vector2.new(3, -2) and r1.Max == Vector2.new(10, 6))
                assert(r1.Width == 7 and r1.Height == 8)

                local nr1 = NumberRange.new(4.5)
                assert(nr1.Min == 4.5 and nr1.Max == 4.5 and nr1 == NumberRange.new(4.5, 4.5))

                local ray = Ray.new(Vector3.new(1, 2, 3), Vector3.new(0, 3, 4))
                local unit = ray.Unit
                assert(unit.Origin == Vector3.new(1, 2, 3))
                assert(math.abs(unit.Direction.Y - 0.6) < 1e-6 and math.abs(unit.Direction.Z - 0.8) < 1e-6)
                assert(unit:ClosestPoint(Vector3.new(4, 5, 7)) == Vector3.new(1, 5, 7))
                assert(math.abs(unit:Distance(Vector3.new(4, 5, 7)) - 3) < 1e-6)
                assert(unit:ClosestPoint(Vector3.new(1, -5, -5)) == Vector3.new(1, 2, 3))

                local reg = Region3.new(Vector3.new(-1, 2, 3), Vector3.new(4, 6, 9))
                assert(reg.Size == Vector3.new(5, 4, 6))
                assert(reg.CFrame.Position == Vector3.new(1.5, 4, 6))
                local snapped = reg:ExpandToGrid(4)
                assert(snapped.Size == Vector3.new(8, 8, 12))
                assert(snapped.CFrame.Position == Vector3.new(0, 4, 6))
                local min_corner = snapped.CFrame.Position - snapped.Size * 0.5
                local max_corner = snapped.CFrame.Position + snapped.Size * 0.5
                assert(min_corner == Vector3.new(-4, 0, 0))
                assert(max_corner == Vector3.new(4, 8, 12))
                return true
                "#,
            )
            .eval()
            .unwrap();
        assert!(ok);

        for wire in [
            json!({"$ray":[[1.0,2.0,3.0],[0.0,1.0,0.0]]}),
            json!({"$region3":[[-4.0,0.0,0.0],[4.0,8.0,12.0]]}),
        ] {
            let decoded = values::from_json(lua, &wire).unwrap();
            assert_eq!(values::to_json(lua, &decoded).unwrap(), wire);
        }

        for bad in [
            "return Ray.new(Vector3.zero, Vector3.zero).Unit",
            "return Ray.new(Vector3.zero, Vector3.one):ClosestPoint('bad')",
            "return Ray.new(Vector3.zero, Vector3.one):Distance(123)",
            "Ray.new(Vector3.zero, Vector3.one).Origin = Vector3.one",
            "return Region3.new(Vector3.zero, Vector3.one):ExpandToGrid(0)",
            "return Region3.new(Vector3.zero, Vector3.one):ExpandToGrid(-4)",
            "return Region3.new(Vector3.zero, Vector3.one):ExpandToGrid(0/0)",
            "return Region3.new(Vector3.zero, Vector3.one):ExpandToGrid(math.huge)",
            "return Region3.new(Vector3.one, Vector3.zero):ExpandToGrid(4)",
            "Region3.new(Vector3.zero, Vector3.one).Size = Vector3.zero",
            "return Rect.new(1, 2, 3)",
            "return Rect.new(math.huge, 0, 1, 1)",
        ] {
            assert!(lua.load(bad).exec().is_err(), "must reject {bad}");
        }
    };

    let standalone_lua = setup();
    check_lua(&standalone_lua);

    let (misc_lua, _world) = setup_with_misc();
    check_lua(&misc_lua);
}
