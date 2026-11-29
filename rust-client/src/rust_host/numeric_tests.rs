use super::{enums, numeric, values};
use mlua::{Lua, Value};
use serde_json::json;

fn runtime() -> Lua {
    let lua = Lua::new();
    enums::install(&lua).expect("enum bindings install");
    numeric::install(&lua).expect("numeric bindings install");
    lua
}

#[test]
fn vector2_userdata_properties_arithmetic_and_immutability() {
    let lua = runtime();
    let result: (f64, f64, f64, f64, bool, String) = lua
        .load(
            r#"
            local a, b = Vector2.new(3, 4), Vector2.new(-1, 2)
            local c = a + b
            local d = a * 2
            local ok = pcall(function() a.X = 8 end)
            return a.Magnitude, c.X, c.Y, d.Y, not ok, tostring(a)
        "#,
        )
        .eval()
        .expect("Vector2 probe");
    assert_eq!(result.0, 5.0);
    assert_eq!((result.1, result.2, result.3), (2.0, 6.0, 8.0));
    assert!(result.4);
    assert_eq!(result.5, "3, 4");
}

#[test]
fn color3_constructors_hsv_hex_and_wire_round_trip() {
    let lua = runtime();
    let (h, s, v, text): (f64, f64, f64, String) = lua
        .load("local c=Color3.fromHex('#f00'); local h,s,v=c:ToHSV(); return h,s,v,c:ToHex()")
        .eval()
        .expect("Color3 probe");
    assert_eq!((h, s, v), (1.0, 1.0, 1.0));
    assert_eq!(text, "ff0000");
    let tagged = json!({"$color3":[0.25,0.5,1.0]});
    let decoded = values::from_json(&lua, &tagged).expect("decode color");
    let encoded = values::to_json(&lua, &decoded).expect("encode color");
    assert_eq!(encoded, tagged);
}

#[test]
fn signed_16_bit_vector_constructors_match_float_and_wrap_semantics() {
    let lua = runtime();
    let value: (i32, i32, i32) = lua
        .load("local v=Vector3int16.new(-1.9,32768,65537); return v.X,v.Y,v.Z")
        .eval()
        .expect("int16 constructor probe");
    assert_eq!(value, (-1, -32768, 1));
    let division: i32 = lua
        .load("return (Vector2int16.new(9, 8) / 2).X")
        .eval()
        .expect("integer division narrows after float division");
    assert_eq!(division, 4);
    let (scalar_order, type2, type3): (i32, String, String) = lua
        .load(
            "local v=Vector3int16.new(5,7,9); return (0.5*v).X, typeof(Vector2int16.new()), typeof(v)",
        )
        .eval()
        .expect("float32 scalar and Luau type metadata");
    assert_eq!(scalar_order, 0);
    assert_eq!(type2, "Vector2int16");
    assert_eq!(type3, "Vector3int16");
}

#[test]
fn tagged_integer_and_region_values_round_trip() {
    let lua = runtime();
    for tagged in [
        json!({"$vector2int16":[-2,7]}),
        json!({"$vector3int16":[-2,7,12]}),
        json!({"$region3int16":[[-2,7,12],[4,5,6]]}),
    ] {
        let value = values::from_json(&lua, &tagged).expect("decode integer type");
        assert!(matches!(value, Value::UserData(_)));
        assert_eq!(
            values::to_json(&lua, &value).expect("encode integer type"),
            tagged
        );
    }
}

#[test]
fn vector3_remains_native_luau_value_with_f32_rounding() {
    let lua = runtime();
    let native = lua
        .load("return Vector3.new(16777217,2,3)")
        .eval::<Value>()
        .expect("native Vector3 probe");
    let Value::Vector(native) = native else {
        panic!("Vector3.new must return Luau's native vector value");
    };
    assert_eq!(native.x(), 16_777_216.0);
    let component: f64 = lua
        .load("return Vector3.new(16777217,2,3).X")
        .eval()
        .expect("Vector3 component probe");
    assert_eq!(component, 16_777_216.0);
}

#[test]
fn vector3_constants_enum_constructors_and_modern_methods() {
    let lua = runtime();
    lua.load(
        r#"
        assert(typeof(Vector3.zero) == "Vector3" and Vector3.zero == Vector3.new(0, 0, 0))
        assert(Vector3.one == Vector3.new(1, 1, 1))
        assert(Vector3.xAxis == Vector3.new(1, 0, 0))
        assert(Vector3.yAxis == Vector3.new(0, 1, 0))
        assert(Vector3.zAxis == Vector3.new(0, 0, 1))
        assert(not pcall(function() Vector3.zero = Vector3.one end))

        -- FromNormalId / FromAxis + lowercase aliases
        assert(Vector3.FromNormalId(Enum.NormalId.Right) == Vector3.new(1, 0, 0))
        assert(Vector3.FromNormalId(Enum.NormalId.Top) == Vector3.new(0, 1, 0))
        assert(Vector3.FromNormalId(Enum.NormalId.Back) == Vector3.new(0, 0, 1))
        assert(Vector3.FromNormalId(Enum.NormalId.Left) == Vector3.new(-1, 0, 0))
        assert(Vector3.FromNormalId(Enum.NormalId.Bottom) == Vector3.new(0, -1, 0))
        assert(Vector3.fromNormalId(Enum.NormalId.Front) == Vector3.new(0, 0, -1))
        assert(not pcall(function() Vector3.FromNormalId(Enum.Axis.X) end))

        assert(Vector3.FromAxis(Enum.Axis.X) == Vector3.xAxis)
        assert(Vector3.FromAxis(Enum.Axis.Y) == Vector3.yAxis)
        assert(Vector3.fromAxis(Enum.Axis.Z) == Vector3.zAxis)
        assert(not pcall(function() Vector3.FromAxis(Enum.NormalId.Top) end))

        -- Abs, Ceil, Floor, Sign, Min, Max, Dot, Cross, Lerp, Angle, FuzzyEq, idiv
        local v = Vector3.new(-1.2, 0, 3.7)
        assert(v:Abs() == Vector3.new(1.2, 0, 3.7))
        assert(v:Floor() == Vector3.new(-2, 0, 3))
        assert(v:Ceil() == Vector3.new(-1, 0, 4))
        assert(v:Sign() == Vector3.new(-1, 0, 1))
        assert(v:Min(Vector3.new(0, -5, 4), Vector3.new(-3, 2, 1)) == Vector3.new(-3, -5, 1))
        assert(v:Max(Vector3.new(0, -5, 4), Vector3.new(-3, 2, 1)) == Vector3.new(0, 2, 4))
        assert(Vector3.new(7, -7, 9) // 2 == Vector3.new(3, -4, 4))

        assert(Vector3.xAxis:Cross(Vector3.yAxis) == Vector3.zAxis)
        assert(Vector3.xAxis:cross(Vector3.yAxis) == Vector3.zAxis)
        assert(Vector3.new(1, 2, 3):Dot(Vector3.new(4, 5, 6)) == 32)
        assert(Vector3.new(1, 2, 3):dot(Vector3.new(4, 5, 6)) == 32)
        assert(Vector3.zero:Lerp(Vector3.new(2, 4, 6), 0.5) == Vector3.new(1, 2, 3))
        assert(Vector3.zero:lerp(Vector3.new(2, 4, 6), 0.5) == Vector3.new(1, 2, 3))

        assert(math.abs(Vector3.xAxis:Angle(Vector3.yAxis) - math.pi / 2) < 1e-6)
        assert(math.abs(Vector3.yAxis:Angle(Vector3.xAxis, nil) - math.pi / 2) < 1e-6)
        assert(math.abs(Vector3.xAxis:Angle(Vector3.yAxis, Vector3.zAxis) - math.pi / 2) < 1e-6)
        assert(math.abs(Vector3.yAxis:Angle(Vector3.xAxis, Vector3.zAxis) + math.pi / 2) < 1e-6)

        assert(Vector3.new(1, 2, 3):FuzzyEq(Vector3.new(1 + 1e-6, 2, 3)))
        assert(not Vector3.new(1, 2, 3):FuzzyEq(Vector3.new(1.01, 2, 3)))
        assert(Vector3.new(1, 2, 3):FuzzyEq(Vector3.new(1.01, 2, 3), 0.05))
        assert(not pcall(function() Vector3.zero:FuzzyEq(Vector3.zero, 0.2) end))
    "#,
    )
    .exec()
    .expect("Vector3 parity suite");
}

#[test]
fn vector2_constants_methods_cross_angle_fuzzy_idiv_and_int16_guards() {
    let lua = runtime();
    lua.load(
        r#"
        assert(typeof(Vector2.zero) == "Vector2" and Vector2.zero == Vector2.new(0, 0))
        assert(Vector2.one == Vector2.new(1, 1))
        assert(Vector2.xAxis == Vector2.new(1, 0))
        assert(Vector2.yAxis == Vector2.new(0, 1))
        assert(not pcall(function() Vector2.zero = Vector2.one end))

        local v = Vector2.new(-2.3, 4.8)
        assert(v.x == -2.3 and v.y == 4.8)
        assert(Vector2.new(3, 4).Unit == Vector2.new(0.6, 0.8))
        assert(Vector2.new(3, 4).unit == Vector2.new(0.6, 0.8))
        local zeroUnit = Vector2.zero.Unit
        assert(zeroUnit.X ~= zeroUnit.X and zeroUnit.Y ~= zeroUnit.Y)

        assert(v:Abs() == Vector2.new(2.3, 4.8))
        assert(v:Floor() == Vector2.new(-3, 4))
        assert(v:Ceil() == Vector2.new(-2, 5))
        assert(Vector2.new(-5, 0):Sign() == Vector2.new(-1, 0))
        assert(Vector2.new(0, 9):Sign() == Vector2.new(0, 1))

        assert(v:Min(Vector2.new(0, 1), Vector2.new(-5, 9)) == Vector2.new(-5, 1))
        assert(v:Max(Vector2.new(0, 1), Vector2.new(-5, 9)) == Vector2.new(0, 9))
        assert(Vector2.Min(v, Vector2.new(0, 1), Vector2.new(-5, 9)) == Vector2.new(-5, 1))
        assert(Vector2.Max(v, Vector2.new(0, 1), Vector2.new(-5, 9)) == Vector2.new(0, 9))

        -- Scalar Cross z-component, Dot, Lerp, division, and floor division
        assert(Vector2.xAxis:Cross(Vector2.yAxis) == 1)
        assert(Vector2.yAxis:cross(Vector2.xAxis) == -1)
        assert(Vector2.new(2, 3):Cross(Vector2.new(4, 5)) == -2)
        assert(Vector2.new(2, 3):Dot(Vector2.new(4, 5)) == 23)
        assert(Vector2.new(2, 3):dot(Vector2.new(4, 5)) == 23)
        assert(Vector2.zero:Lerp(Vector2.new(4, -6), 0.25) == Vector2.new(1, -1.5))
        assert(Vector2.zero:lerp(Vector2.new(4, -6), 0.25) == Vector2.new(1, -1.5))
        assert(12 / Vector2.new(3, -4) == Vector2.new(4, -3))
        assert(Vector2.new(7, -7) // 2 == Vector2.new(3, -4))
        assert(Vector2.new(7, -7) // Vector2.new(2, 3) == Vector2.new(3, -3))
        assert(7 // Vector2.new(2, -3) == Vector2.new(3, -3))
        assert(not pcall(function() return Vector2.one / 0 end))
        assert(not pcall(function() return Vector2.one // 0 end))
        assert(not pcall(function() return 1 / Vector2.new(0, 2) end))

        -- Angle (unsigned and signed) + FuzzyEq
        assert(math.abs(Vector2.xAxis:Angle(Vector2.yAxis) - math.pi / 2) < 1e-6)
        assert(math.abs(Vector2.yAxis:Angle(Vector2.xAxis, false) - math.pi / 2) < 1e-6)
        assert(math.abs(Vector2.yAxis:Angle(Vector2.xAxis, nil) - math.pi / 2) < 1e-6)
        assert(math.abs(Vector2.xAxis:Angle(Vector2.yAxis, true) - math.pi / 2) < 1e-6)
        assert(math.abs(Vector2.yAxis:Angle(Vector2.xAxis, true) + math.pi / 2) < 1e-6)
        assert(not pcall(function() Vector2.xAxis:Angle(Vector2.yAxis, 1) end))

        assert(Vector2.new(1, 2):FuzzyEq(Vector2.new(1 + 1e-6, 2)))
        assert(not Vector2.new(1, 2):FuzzyEq(Vector2.new(1.01, 2)))
        assert(Vector2.new(1, 2):FuzzyEq(Vector2.new(1.01, 2), 0.05))
        assert(not pcall(function() Vector2.zero:FuzzyEq(Vector2.zero, 0.2) end))

        -- Static Color3.toHSV, strict Color3.fromHex validation, and int16 guards
        local c = Color3.fromHSV(0.5, 0.8, 0.9)
        local h1, s1, v1 = c:ToHSV()
        local h2, s2, v2 = Color3.toHSV(c)
        assert(h1 == h2 and s1 == s2 and v1 == v2)
        assert(not pcall(function() Color3.fromHex(123) end))
        assert(not pcall(function() Color3.fromHex('#fff', '#000') end))
        assert(not pcall(function() Color3.toHSV(c, c) end))

        local i2 = Vector2int16.new(4, 5)
        local i3 = Vector3int16.new(1, 2, 3)
        local reg = Region3int16.new(i3, i3)
        assert(not pcall(function() i2.X = 9 end))
        assert(not pcall(function() i3.Z = 9 end))
        assert(not pcall(function() reg.Min = i3 end))
        assert(not pcall(function() return i2 / 0 end))
        assert(not pcall(function() return i2 / Vector2int16.new(2, 0) end))
    "#,
    )
    .exec()
    .expect("Vector2 and int16 parity suite");
}
