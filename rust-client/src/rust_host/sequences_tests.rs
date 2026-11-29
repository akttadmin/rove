use super::*;

fn lua() -> Lua {
    let lua = Lua::new();
    super::super::enums::install(&lua).unwrap();
    super::super::numeric::install(&lua).unwrap();
    super::super::cframe::install(&lua).unwrap();
    install(&lua).unwrap();
    lua
}

#[test]
fn number_sequence_builds_points_and_roundtrips_wire_value() {
    let lua = lua();
    let result: String = lua
        .load(
            r#"
      local a=NumberSequence.new({NumberSequenceKeypoint.new(0,2),NumberSequenceKeypoint.new(1,5)})
      return tostring(a)..":"..tostring(a.Keypoints[2])
    "#,
        )
        .eval()
        .unwrap();
    assert_eq!(result, "NumberSequence (2 keypoints):1, 5, 0");
    let json = json!({"$number_sequence":[
        {"$number_keypoint":[0.0,2.0,0.0]},
        {"$number_keypoint":[1.0,5.0,0.0]}
    ]});
    let value = values::from_json(&lua, &json).unwrap();
    assert_eq!(values::to_json(&lua, &value).unwrap(), json);
}

#[test]
fn sequence_rejects_bad_order_endpoint_and_sparse_array() {
    let lua = lua();
    for code in [
      "NumberSequence.new({NumberSequenceKeypoint.new(0,0),NumberSequenceKeypoint.new(0.5,1)})",
      "NumberSequence.new({NumberSequenceKeypoint.new(0,0),NumberSequenceKeypoint.new(0.8,1),NumberSequenceKeypoint.new(0.7,2),NumberSequenceKeypoint.new(1,3)})",
      "local t={[1]=NumberSequenceKeypoint.new(0,0),[3]=NumberSequenceKeypoint.new(1,1)}; return NumberSequence.new(t)",
    ] { assert!(lua.load(code).eval::<Value>().is_err(),"should reject {code}"); }
}

#[test]
fn color_sequence_preserves_color_and_keypoint_immutability() {
    let lua = lua();
    let n: bool = lua
        .load(
            r#"
      local c=ColorSequence.new(Color3.new(1,0,0),Color3.new(0,0,1))
      return c.Keypoints[1].Value.R==1 and c.Keypoints[2].Value.B==1
    "#,
        )
        .eval()
        .unwrap();
    assert!(n);
    assert!(lua
        .load("local p=NumberSequenceKeypoint.new(0,1); p.Value=3")
        .exec()
        .is_err());
}

#[test]
fn tween_info_defaults_and_wire_validation() {
    let lua = lua();
    let values:(f64,i32,i32,i32,bool,f64)=lua.load("local t=TweenInfo.new(); return t.Time,t.EasingStyle.Value,t.EasingDirection.Value,t.RepeatCount,t.Reverses,t.DelayTime").eval().unwrap();
    assert_eq!(values, (1., 3, 1, 0, false, 0.));
    let wire = json!({"$tween_info":[2.0,10,2,-2,true,0.25]});
    let v = values::from_json(&lua, &wire).unwrap();
    assert_eq!(values::to_json(&lua, &v).unwrap(), wire);
}

#[test]
fn brickcolor_resolves_name_number_and_rgb() {
    let lua = lua();
    let n:(i32,String,i32)=lua.load("return BrickColor.new('Bright red').Number, BrickColor.new(21).Name, BrickColor.new(1,0,0).Number").eval().unwrap();
    assert_eq!(n, (21, "Bright red".into(), 1004));
    let wire = json!({"$brickcolor":194});
    let v = values::from_json(&lua, &wire).unwrap();
    assert_eq!(values::to_json(&lua, &v).unwrap(), wire);
    let all_palette_slots: bool = lua
        .load(
            r#"
            for i = 0, 127 do
                local color = BrickColor.palette(i)
                assert(BrickColor.new(color.Number).Name == color.Name)
                assert(color.Color == Color3.new(color.r, color.g, color.b))
            end
            assert(BrickColor.palette(0).Number == 141)
            assert(BrickColor.palette(127).Number == 1003)
            return true
        "#,
        )
        .eval()
        .unwrap();
    assert!(all_palette_slots);
}

#[test]
fn brickcolor_rgb_accepts_mixed_numeric_channels() {
    let lua = lua();
    lua.load(r#"
        local samples = {0, 0.125, 0.5, 0.875, 1}
        for _, r in ipairs(samples) do
            for _, g in ipairs(samples) do
                for _, b in ipairs(samples) do
                    local expected = BrickColor.new(Color3.new(r, g, b))
                    assert(BrickColor.new(r, g, b) == expected,
                        string.format('RGB mismatch: %g, %g, %g', r, g, b))
                end
            end
        end
        for i = 0, 127 do
            local c = BrickColor.palette(i).Color
            assert(BrickColor.new(c.R, c.G, c.B) == BrickColor.new(c))
        end
    "#).exec().unwrap();
}

#[test]
fn brickcolor_mixed_rgb_preserves_channel_validation() {
    let lua = lua();
    for source in [
        "BrickColor.new(1, '0.5', 0)",
        "BrickColor.new(1, false, 0)",
        "BrickColor.new(1, nil, 0)",
        "BrickColor.new(1, math.huge, 0)",
        "BrickColor.new(1, 0/0, 0)",
        "BrickColor.new(1, -0.5, 0)",
        "BrickColor.new(1, 1.5, 0)",
    ] {
        assert!(lua.load(source).exec().is_err(), "must reject {source}");
    }
}

#[test]
fn waypoint_label_keeps_arbitrary_bytes() {
    let lua = lua();
    let action = super::super::enums::enum_item(&lua, "PathWaypointAction", "Jump").unwrap();
    let value = lua
        .create_userdata(PathWaypoint {
            position: Vector::new(1., 2., 3.),
            action: 1,
            label: vec![0xff, 0x00],
        })
        .unwrap();
    let wire = values::to_json(&lua, &Value::UserData(value)).unwrap();
    assert_eq!(wire["$path_waypoint"]["label_hex"], "ff00");
    assert_eq!(wire["$path_waypoint"]["action"], 1);
    drop(action);
}

#[test]
fn rotation_key_mutations_and_codec_preserve_tangents() {
    let lua = lua();
    let wire = json!({"$rotation_curve_key":[0.5,{"position":[1.0,2.0,3.0],"rotation":[1.0,0.0,0.0,0.0,1.0,0.0,0.0,0.0,1.0]},2,-1.25,3.5]});
    let value = values::from_json(&lua, &wire).unwrap();
    assert_eq!(values::to_json(&lua, &value).unwrap(), wire);
    let result: (f64, i32, f64, bool) = lua
        .load(
            r#"
      local key=RotationCurveKey.new(0.25,CFrame.new(1,2,3),Enum.KeyInterpolationMode.Cubic)
      key.LeftTangent=-2
      key.RightTangent=4
      key.Interpolation=Enum.KeyInterpolationMode.Linear
      return key.Time,key.Interpolation.Value,key.LeftTangent,key.RightTangent==nil
    "#,
        )
        .eval()
        .unwrap();
    assert_eq!(result, (0.25, 1, -2.0, true));
}

#[test]
fn brickcolor_named_constructors_random_palette_and_properties() {
    let lua = lua();
    let ok: bool = lua
        .load(
            r#"
            local expected = {
                {BrickColor.White(), 1, "White"},
                {BrickColor.Gray(), 194, "Medium stone grey"},
                {BrickColor.DarkGray(), 199, "Dark stone grey"},
                {BrickColor.Black(), 26, "Black"},
                {BrickColor.Red(), 21, "Bright red"},
                {BrickColor.Yellow(), 24, "Bright yellow"},
                {BrickColor.Green(), 28, "Dark green"},
                {BrickColor.Blue(), 23, "Bright blue"},
                {BrickColor.MediumStoneGrey(), 194, "Medium stone grey"},
                {BrickColor.InstitutionalWhite(), 1001, "Institutional white"},
                {BrickColor.ReallyRed(), 1004, "Really red"},
                {BrickColor.ReallyBlack(), 1003, "Really black"},
                {BrickColor.ReallyBlue(), 1010, "Really blue"},
                {BrickColor.LimeGreen(), 1020, "Lime green"},
                {BrickColor.NewYeller(), 1009, "New Yeller"},
            }
            for _, item in ipairs(expected) do
                local bc, num, name = item[1], item[2], item[3]
                assert(typeof(bc) == "BrickColor")
                assert(bc.Number == num, name .. " Number")
                assert(bc.Name == name, name .. " Name")
                assert(tostring(bc) == name, name .. " tostring")
                assert(bc == BrickColor.new(num) and bc == BrickColor.new(name))
                assert(bc.Color == Color3.new(bc.r, bc.g, bc.b))
            end

            local palette_set = {}
            for i = 0, 127 do
                palette_set[BrickColor.palette(i).Number] = true
            end
            local distinct = {}
            local distinct_count = 0
            for _ = 1, 32 do
                local rnd = BrickColor.random()
                assert(typeof(rnd) == "BrickColor" and palette_set[rnd.Number])
                if not distinct[rnd.Number] then
                    distinct[rnd.Number] = true
                    distinct_count += 1
                end
            end
            assert(distinct_count >= 2, "BrickColor.random should sample varied palette entries")
            assert(BrickColor.new(99999).Number == 194)
            assert(BrickColor.new("Not A Real BrickColor").Number == 194)
            return true
            "#,
        )
        .eval()
        .unwrap();
    assert!(ok);

    for bad in [
        "BrickColor.palette()",
        "BrickColor.palette(-1)",
        "BrickColor.palette(128)",
        "BrickColor.palette(1.5)",
        "BrickColor.palette(0/0)",
        "BrickColor.palette('0')",
        "BrickColor.palette(0, 1)",
        "BrickColor.random(1)",
        "BrickColor.new()",
        "BrickColor.new(1.5)",
        "BrickColor.new(0/0)",
        "BrickColor.new(math.huge)",
        "BrickColor.ReallyRed().Number = 1",
        "BrickColor.White = nil",
    ] {
        assert!(lua.load(bad).exec().is_err(), "must reject {bad}");
    }
}

#[test]
fn number_and_color_sequence_overloads_wire_roundtrip_and_edge_cases() {
    let lua = lua();
    let ok: bool = lua
        .load(
            r#"
            local n1 = NumberSequence.new(3.5)
            assert(#n1.Keypoints == 2 and n1.Keypoints[1].Value == 3.5 and n1.Keypoints[2].Value == 3.5)
            local n2 = NumberSequence.new(1, 9)
            assert(n2.Keypoints[1].Time == 0 and n2.Keypoints[1].Value == 1)
            assert(n2.Keypoints[2].Time == 1 and n2.Keypoints[2].Value == 9)
            local kp = NumberSequenceKeypoint.new(0.5, 4, 0.25)
            assert(kp.Time == 0.5 and kp.Value == 4 and kp.Envelope == 0.25)

            local c1 = ColorSequence.new(Color3.fromRGB(255, 0, 0))
            assert(#c1.Keypoints == 2 and c1.Keypoints[1].Value == c1.Keypoints[2].Value)
            local c3 = ColorSequence.new({
                ColorSequenceKeypoint.new(0, Color3.new(1, 0, 0)),
                ColorSequenceKeypoint.new(0.5, Color3.new(0, 1, 0)),
                ColorSequenceKeypoint.new(1, Color3.new(0, 0, 1)),
            })
            assert(#c3.Keypoints == 3 and tostring(c3) == "ColorSequence (3 keypoints)")
            return true
            "#,
        )
        .eval()
        .unwrap();
    assert!(ok);

    let color_wire = json!({"$color_sequence":[
        {"$color_keypoint":[0.0,{"$color3":[1.0,0.0,0.0]}]},
        {"$color_keypoint":[0.5,{"$color3":[0.0,1.0,0.0]}]},
        {"$color_keypoint":[1.0,{"$color3":[0.0,0.0,1.0]}]}
    ]});
    let decoded = values::from_json(&lua, &color_wire).unwrap();
    assert_eq!(values::to_json(&lua, &decoded).unwrap(), color_wire);

    for bad in [
        "NumberSequenceKeypoint.new(-0.1, 1)",
        "NumberSequenceKeypoint.new(1.1, 1)",
        "NumberSequenceKeypoint.new(0.5, 1, -0.1)",
        "NumberSequenceKeypoint.new(0.5, 0/0)",
        "NumberSequenceKeypoint.new(0.5)",
        "NumberSequenceKeypoint.new(0.5, 1, 0, 2)",
        "NumberSequence.new()",
        "NumberSequence.new({NumberSequenceKeypoint.new(0, 1)})",
        "ColorSequenceKeypoint.new(-0.1, Color3.new())",
        "ColorSequenceKeypoint.new(1.1, Color3.new())",
        "ColorSequenceKeypoint.new(0.5, 'red')",
        "ColorSequenceKeypoint.new(0.5, Color3.new(), 1)",
        "ColorSequence.new({ColorSequenceKeypoint.new(0, Color3.new())})",
        "ColorSequence.new({ColorSequenceKeypoint.new(0.2, Color3.new()), ColorSequenceKeypoint.new(1, Color3.new())})",
    ] {
        assert!(lua.load(bad).exec().is_err(), "must reject {bad}");
    }
}
