use super::*;

#[test]
fn transform_inverse_and_native_vector_shape() {
    let c = CFrameValue::new(
        [4., -2., 9.],
        euler(0.2, -0.7, 1.1, false).unwrap().rotation,
    );
    let inv = inverse(&c).unwrap();
    let product = compose(&c, &inv);
    assert!(product.position.iter().all(|x| x.abs() < 1e-10));
    for (got, want) in product
        .rotation
        .iter()
        .zip([1., 0., 0., 0., 1., 0., 0., 0., 1.])
    {
        assert!((got - want).abs() < 1e-10);
    }
    let p = [2., 3., -1.];
    let world = rotate(c.rotation, p);
    let world = [
        world[0] + c.position[0],
        world[1] + c.position[1],
        world[2] + c.position[2],
    ];
    let back_rotated = rotate(inv.rotation, world);
    let back = [
        back_rotated[0] + inv.position[0],
        back_rotated[1] + inv.position[1],
        back_rotated[2] + inv.position[2],
    ];
    for (got, want) in back.into_iter().zip(p) {
        assert!((got - want).abs() < 1e-10);
    }
}

#[test]
fn euler_quaternion_and_slerp_round_trip() {
    let a = euler(0.4, -0.2, 0.8, false).unwrap();
    let q = matrix_quat(a.rotation).unwrap();
    let r = quat_matrix(q);
    for (x, y) in a.rotation.iter().zip(r) {
        assert!((x - y).abs() < 1e-12);
    }
    let halfway = slerp(
        [1., 0., 0., 0., 1., 0., 0., 0., 1.],
        euler(0., std::f64::consts::PI, 0., false).unwrap().rotation,
        0.5,
    )
    .unwrap();
    assert!((halfway[0]).abs() < 1e-12 && (halfway[8]).abs() < 1e-12);
    assert!((euler_angles(a.rotation, false).unwrap().0 - 0.4).abs() < 1e-12);
    for order in 0..6 {
        let f = ordered_euler(0.15, -0.25, 0.35, order).unwrap();
        let (x, y, z) = ordered_euler_result(f.rotation, order).unwrap();
        assert!(
            (x - 0.15).abs() < 1e-12 && (y + 0.25).abs() < 1e-12 && (z - 0.35).abs() < 1e-12,
            "order {order}: {x}, {y}, {z}"
        );
    }
}

#[test]
fn look_fallback_and_unknown_rotation_codec_preserve_source() {
    let c = look([1., 2., 3.], [0., 1., 0.], [0., 1., 0.]).unwrap();
    let q = matrix_quat(c.rotation).unwrap();
    assert!(q.iter().all(|v| v.is_finite()));
    assert!(unit([0., 0., 0.], "test")
        .unwrap_err()
        .to_string()
        .contains("test must be nonzero"));
    let raw = json!({"position":[1,2,3],"rotation_id":7});
    let mut value = CFrameValue::new([1., 2., 3.], [1., 0., 0., 0., 1., 0., 0., 0., 1.]);
    value.rotation_known = false;
    value.source = raw.clone();
    assert_eq!(
        if value.rotation_known {
            json!({"position":value.position,"rotation":value.rotation})
        } else {
            value.source
        },
        raw
    );
}

#[test]
fn constructors_keep_roblox_basis_convention() {
    let c = look([10., 0., 0.], [0., 0., -1.], [0., 1., 0.]).unwrap();
    assert_eq!(c.position, [10., 0., 0.]);
    assert_eq!(c.rotation, [1., 0., 0., 0., 1., 0., 0., 0., 1.]);
    let x = rotate(c.rotation, [1., 0., 0.]);
    assert_eq!(x, [1., 0., 0.]);
}

#[test]
fn lua_surface_keeps_composition_properties_and_native_vectors() {
    let lua = mlua::Lua::new();
    super::super::enums::install(&lua).unwrap();
    super::super::numeric::install(&lua).unwrap();
    install(&lua).unwrap();
    lua.load(
        r#"
        local a = CFrame.new(10, 0, 0) * CFrame.Angles(0, math.pi / 2, 0)
        local p = a * Vector3.new(0, 0, -2)
        assert(typeof(p) == "Vector3")
        assert(math.abs(p.X - 8) < 1e-5 and math.abs(p.Z) < 1e-5)
        local back = a:PointToObjectSpace(p)
        assert((back - Vector3.new(0,0,-2)).Magnitude < 1e-5)
        local x,y,z = CFrame.new(3,4,5):GetComponents()
        assert(x == 3 and y == 4 and z == 5)
        local ok = pcall(function() a.X = 90 end)
        assert(not ok)
    "#,
    )
    .exec()
    .unwrap();
}

#[test]
fn cframe_constructors_constants_and_rotation_between_vectors_parity() {
    let lua = mlua::Lua::new();
    super::super::enums::install(&lua).unwrap();
    super::super::numeric::install(&lua).unwrap();
    install(&lua).unwrap();
    lua.load(
        r#"
        assert(typeof(CFrame.identity) == "CFrame")
        assert(CFrame.identity == CFrame.new())
        assert(CFrame.identity.Position == Vector3.zero)
        assert(CFrame.identity.RightVector == Vector3.xAxis)
        assert(CFrame.identity.UpVector == Vector3.yAxis)
        assert(CFrame.identity.ZVector == Vector3.zAxis)
        assert(CFrame.identity.LookVector == -Vector3.zAxis)

        -- lookAlong & lookAt (with nil, default, custom up, and collinear up fallback)
        local along = CFrame.lookAlong(Vector3.new(1, 2, 3), Vector3.new(0, 0, -5), nil)
        assert(along:FuzzyEq(CFrame.new(1, 2, 3)))
        local at = CFrame.lookAt(Vector3.new(1, 2, 3), Vector3.new(1, 2, -2), nil)
        assert(at:FuzzyEq(along))
        local upAlong = CFrame.lookAlong(Vector3.new(4, 5, 6), Vector3.new(0, 2, 0))
        assert(upAlong.Position == Vector3.new(4, 5, 6))
        assert(upAlong.LookVector:FuzzyEq(Vector3.yAxis))
        assert(upAlong.XVector:Cross(upAlong.YVector):FuzzyEq(upAlong.ZVector))

        -- fromRotationBetweenVectors: parallel, antiparallel (cardinal + arbitrary), and oblique
        local same = CFrame.fromRotationBetweenVectors(Vector3.new(2, -4, 6), Vector3.new(1, -2, 3))
        assert(same:FuzzyEq(CFrame.identity))

        for _, v in {
            Vector3.new(1, 0, 0),
            Vector3.new(0, 1, 0),
            Vector3.new(0, 0, 1),
            Vector3.new(1, -2, 3),
        } do
            local flip = CFrame.fromRotationBetweenVectors(v, -v * 2.5)
            local mapped = flip * v.Unit
            assert(mapped:FuzzyEq(-v.Unit, 1e-5), "antiparallel mapping failed")
            assert(math.abs(flip:AngleBetween(CFrame.identity) - math.pi) < 1e-5)
            assert(flip.XVector:Cross(flip.YVector):FuzzyEq(flip.ZVector, 1e-5))
        end

        local u = Vector3.new(1, 2, -3).Unit
        local w = Vector3.new(-4, 1, 2).Unit
        local rot = CFrame.fromRotationBetweenVectors(u * 3, w * 7)
        assert((rot * u):FuzzyEq(w, 1e-5))
        assert(rot.Position == Vector3.zero)
        assert(not pcall(function() CFrame.fromRotationBetweenVectors(Vector3.zero, Vector3.xAxis) end))

        -- fromMatrix (3-arg, explicit nil 4th arg, and 4-arg)
        local m3 = CFrame.fromMatrix(Vector3.new(7, 8, 9), Vector3.xAxis, Vector3.yAxis)
        assert(m3 == CFrame.new(7, 8, 9))
        local mNil = CFrame.fromMatrix(Vector3.new(7, 8, 9), Vector3.xAxis, Vector3.yAxis, nil)
        assert(mNil == m3)
        local m4 = CFrame.fromMatrix(Vector3.new(1, 2, 3), Vector3.yAxis, -Vector3.xAxis, Vector3.zAxis)
        assert(m4.XVector == Vector3.yAxis and m4.YVector == -Vector3.xAxis and m4.ZVector == Vector3.zAxis)
        assert(not pcall(function() CFrame.fromMatrix(Vector3.zero, Vector3.xAxis, Vector3.xAxis) end))
    "#,
    )
    .exec()
    .unwrap();
}

#[test]
fn cframe_euler_orders_axis_angle_orthonormalize_fuzzy_and_camelcase_aliases() {
    let lua = mlua::Lua::new();
    super::super::enums::install(&lua).unwrap();
    super::super::numeric::install(&lua).unwrap();
    install(&lua).unwrap();
    lua.load(
        r#"
        -- All 6 Enum.RotationOrder values + default nil
        local rx, ry, rz = 0.25, -0.35, 0.45
        assert(CFrame.fromEulerAngles(rx, ry, rz):FuzzyEq(CFrame.fromEulerAnglesXYZ(rx, ry, rz)))
        assert(CFrame.fromEulerAngles(rx, ry, rz, nil):FuzzyEq(CFrame.Angles(rx, ry, rz)))
        assert(CFrame.fromEulerAngles(rx, ry, rz, Enum.RotationOrder.YXZ):FuzzyEq(CFrame.fromEulerAnglesYXZ(rx, ry, rz)))
        assert(CFrame.fromOrientation(rx, ry, rz):FuzzyEq(CFrame.fromEulerAnglesYXZ(rx, ry, rz)))

        for _, order in Enum.RotationOrder:GetEnumItems() do
            local cf = CFrame.fromEulerAngles(rx, ry, rz, order)
            local ox, oy, oz = cf:ToEulerAngles(order)
            assert(math.abs(ox - rx) < 1e-10 and math.abs(oy - ry) < 1e-10 and math.abs(oz - rz) < 1e-10)
            local lx, ly, lz = cf:toEulerAngles(order)
            assert(ox == lx and oy == ly and oz == lz)
            assert(CFrame.fromEulerAngles(ox, oy, oz, order):FuzzyEq(cf))
        end
        assert(not pcall(function() CFrame.fromEulerAngles(0, 0, 0, Enum.Axis.X) end))
        assert(not pcall(function() CFrame.fromEulerAngles(0, 0, 0, "XYZ") end))

        local orientCf = CFrame.fromOrientation(0.3, -0.5, 0.7)
        local ox1, oy1, oz1 = orientCf:ToOrientation()
        local ox2, oy2, oz2 = orientCf:toOrientation()
        local ox3, oy3, oz3 = orientCf:ToEulerAnglesYXZ()
        local ox4, oy4, oz4 = orientCf:toEulerAnglesYXZ()
        assert(math.abs(ox1 - 0.3) < 1e-10 and math.abs(oy1 + 0.5) < 1e-10 and math.abs(oz1 - 0.7) < 1e-10)
        assert(ox1 == ox2 and oy1 == oy2 and oz1 == oz2)
        assert(ox1 == ox3 and oy1 == oy3 and oz1 == oz3)
        assert(ox1 == ox4 and oy1 == oy4 and oz1 == oz4)

        -- fromAxisAngle & ToAxisAngle canonical [0, pi] range (including negative/obtuse angles)
        local idAxis, idAngle = CFrame.identity:ToAxisAngle()
        assert(idAngle == 0 and math.abs(idAxis.Magnitude - 1) < 1e-6)
        for _, angle in { 0.6, 2.7, -2.5, math.pi } do
            local rawAxis = Vector3.new(2, -3, 6)
            local cf = CFrame.fromAxisAngle(rawAxis, angle)
            local axis, outAngle = cf:ToAxisAngle()
            local axis2, outAngle2 = cf:toAxisAngle()
            assert(axis == axis2 and outAngle == outAngle2)
            assert(outAngle >= 0 and outAngle <= math.pi + 1e-12)
            assert(CFrame.fromAxisAngle(axis, outAngle):FuzzyEq(cf, 1e-5))
        end

        -- Rotation property strips translation while preserving rotation
        local posed = CFrame.new(12, -34, 56) * CFrame.Angles(0.4, -0.6, 0.8)
        local rotOnly = posed.Rotation
        assert(rotOnly.Position == Vector3.zero and rotOnly.p == Vector3.zero)
        assert(rotOnly.XVector == posed.XVector and rotOnly.YVector == posed.YVector and rotOnly.ZVector == posed.ZVector)
        assert(posed.x == 12 and posed.y == -34 and posed.z == 56)
        assert(posed.rightVector == posed.RightVector and posed.upVector == posed.UpVector and posed.lookVector == posed.LookVector)

        -- Orthonormalize repairs non-orthonormal basis while keeping Position
        local skewed = CFrame.new(5, 6, 7, 2, 0.2, 0, 0, 3, 0.1, 0, 0, 4)
        local ortho = skewed:Orthonormalize()
        assert(ortho.Position == Vector3.new(5, 6, 7))
        assert(math.abs(ortho.XVector.Magnitude - 1) < 1e-6)
        assert(math.abs(ortho.YVector.Magnitude - 1) < 1e-6)
        assert(math.abs(ortho.ZVector.Magnitude - 1) < 1e-6)
        assert(math.abs(ortho.XVector:Dot(ortho.YVector)) < 1e-6)
        assert(ortho.XVector:Cross(ortho.YVector):FuzzyEq(ortho.ZVector, 1e-5))
        assert(ortho == skewed:orthonormalize())

        -- FuzzyEq default and custom epsilon + bounds check
        assert(posed:FuzzyEq(CFrame.new(12 + 1e-6, -34, 56) * CFrame.Angles(0.4, -0.6, 0.8)))
        assert(not posed:FuzzyEq(CFrame.new(12.01, -34, 56) * CFrame.Angles(0.4, -0.6, 0.8)))
        assert(posed:FuzzyEq(CFrame.new(12.01, -34, 56) * CFrame.Angles(0.4, -0.6, 0.8), 0.05))
        assert(not pcall(function() posed:FuzzyEq(posed, 0.2) end))
        assert(not pcall(function() posed:FuzzyEq(posed, 0/0) end))

        -- Lowercase camelCase aliases
        assert(posed:inverse() == posed:Inverse())
        assert(CFrame.identity:lerp(posed, 0.25):FuzzyEq(CFrame.identity:Lerp(posed, 0.25)))
        local b1, b2 = CFrame.new(1, 0, 0), CFrame.new(0, 2, 0)
        local w1, w2 = posed:toWorldSpace(b1, b2)
        local W1, W2 = posed:ToWorldSpace(b1, b2)
        assert(w1 == W1 and w2 == W2)
        local o1, o2 = posed:toObjectSpace(w1, w2)
        assert(o1:FuzzyEq(b1) and o2:FuzzyEq(b2))
        local v1, v2 = Vector3.new(1, 2, 3), Vector3.new(-1, 0, 4)
        local pw1, pw2 = posed:pointToWorldSpace(v1, v2)
        local po1, po2 = posed:pointToObjectSpace(pw1, pw2)
        assert(po1:FuzzyEq(v1) and po2:FuzzyEq(v2))
        local vw1, vw2 = posed:vectorToWorldSpace(v1, v2)
        local vo1, vo2 = posed:vectorToObjectSpace(vw1, vw2)
        assert(vo1:FuzzyEq(v1) and vo2:FuzzyEq(v2))

        local c1 = { posed:GetComponents() }
        local c2 = { posed:getComponents() }
        local c3 = { posed:components() }
        assert(#c1 == 12 and #c2 == 12 and #c3 == 12)
        for i = 1, 12 do
            assert(c1[i] == c2[i] and c1[i] == c3[i])
        end
    "#,
    )
    .exec()
    .unwrap();
}

#[test]
fn partial_cframe_rejects_all_rotation_queries_including_euler_helpers() {
    let lua = mlua::Lua::new();
    super::super::enums::install(&lua).unwrap();
    super::super::numeric::install(&lua).unwrap();
    install(&lua).unwrap();
    let partial = json!({"$cframe":{"position":[4,5,6],"rotation_id":9}});
    let val = decode(&lua, &partial).unwrap();
    lua.globals().set("partial_cf", val).unwrap();
    lua.load(
        r#"
        assert(partial_cf.Position == Vector3.new(4, 5, 6))
        local shifted = partial_cf + Vector3.new(1, 2, 3)
        assert(shifted.Position == Vector3.new(5, 7, 9))
        for _, fn in {
            function() return partial_cf.Rotation end,
            function() return partial_cf:ToEulerAnglesXYZ() end,
            function() return partial_cf:ToEulerAnglesYXZ() end,
            function() return partial_cf:ToOrientation() end,
            function() return partial_cf:ToEulerAngles() end,
            function() return partial_cf:ToAxisAngle() end,
            function() return partial_cf:GetComponents() end,
            function() return partial_cf:getComponents() end,
            function() return partial_cf:components() end,
        } do
            assert(not pcall(fn))
        end
    "#,
    )
    .exec()
    .unwrap();
}

#[test]
fn codec_decodes_without_calling_replaceable_constructor_and_round_trips() {
    let lua = mlua::Lua::new();
    install(&lua).unwrap();
    let input = json!({"$cframe":{"position":[2,3,4],"rotation":[1,0,0,0,1,0,0,0,1]}});
    lua.globals().set("CFrame", mlua::Value::Nil).unwrap();
    let value = decode(&lua, &input).unwrap();
    let Value::UserData(ud) = value else {
        panic!("decoded CFrame should be userdata")
    };
    assert_eq!(
        *ud.borrow::<CFrameValue>().unwrap(),
        CFrameValue::new([2., 3., 4.], [1., 0., 0., 0., 1., 0., 0., 0., 1.])
    );
    assert_json_close(&encode(&ud).unwrap().unwrap(), &input);
    let partial = json!({"$cframe":{"position":[1,2,3],"rotation_id":5}});
    let Value::UserData(partial_ud) = decode(&lua, &partial).unwrap() else {
        panic!()
    };
    let c = partial_ud.borrow::<CFrameValue>().unwrap();
    assert!(!c.rotation_known);
    assert_eq!(encode(&partial_ud).unwrap().unwrap(), partial);
}

fn assert_json_close(left: &serde_json::Value, right: &serde_json::Value) {
    match (left, right) {
        (serde_json::Value::Number(a), serde_json::Value::Number(b)) => assert!(
            (a.as_f64().unwrap() - b.as_f64().unwrap()).abs() < 1e-12,
            "{left} != {right}"
        ),
        (serde_json::Value::Array(a), serde_json::Value::Array(b)) => {
            assert_eq!(a.len(), b.len());
            for (a, b) in a.iter().zip(b) {
                assert_json_close(a, b)
            }
        }
        (serde_json::Value::Object(a), serde_json::Value::Object(b)) => {
            assert_eq!(a.keys().collect::<Vec<_>>(), b.keys().collect::<Vec<_>>());
            for (k, a) in a {
                assert_json_close(a, &b[k]);
            }
        }
        _ => assert_eq!(left, right),
    }
}
