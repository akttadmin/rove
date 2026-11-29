use super::*;
use serde_json::json;
use std::{cell::RefCell, rc::Rc};

fn snapshot() -> WorldRef {
    let data = json!({"version":1,"sequence":7,"local_player":"player","display":{"size":[800,600],"device_insets":[0,24,0,0],"core_insets":[0,24,0,0]},
    "nodes":[
        {"id":"game","class_name":"DataModel","name":"game","parent":null,"properties":{}},
        {"id":"player","class_name":"Player","name":"tester","parent":"game","properties":{"DisplayName":"Tester"}},
        {"id":"pg","class_name":"PlayerGui","name":"PlayerGui","parent":"player","properties":{}},
        {"id":"screen","class_name":"ScreenGui","name":"ScreenGui","parent":"pg","properties":{}},
        {"id":"frame","class_name":"Frame","name":"Panel","parent":"screen","properties":{
            "Position":{"$udim2":[{"$udim":[0.5,0]},{"$udim":[0.5,0]}]},
            "Size":{"$udim2":[{"$udim":[0,200]},{"$udim":[0,100]}]},
            "AnchorPoint":{"$vector2":[0.5,0.5]},"Visible":true,"BackgroundTransparency":0.25}}
    ]});
    Rc::new(RefCell::new(
        world::World::from_snapshot(&data, None).unwrap(),
    ))
}

#[test]
fn desktop_gui_exposes_ten_foot_query_without_inferring_it_from_viewport_size() {
    let lua = mlua::Lua::new();
    let data = json!({"version":1,"sequence":0,"display":{"size":[3840,2160]},
        "services":{"GuiService":"gui"},"nodes":[
            {"id":"game","class_name":"DataModel","name":"game"},
            {"id":"gui","class_name":"GuiService","name":"GuiService","parent":"game"}
        ]});
    let ctx = Rc::new(RefCell::new(world::World::from_snapshot(&data, None).unwrap()));
    world::install(&lua, &ctx).unwrap();
    install(&lua, &ctx).unwrap();
    assert!(!lua.load("return game:GetService('GuiService'):IsTenFootInterface()")
        .eval::<bool>().unwrap());
    assert!(is_ten_foot_interface(&lua, &ctx, "game", mlua::MultiValue::new()).is_err());
}

fn size_frame_for_layout(ctx: &WorldRef, lua: &mlua::Lua) {
    super::super::signals::install(lua, ctx).unwrap();
    world::set_property(
        lua,
        ctx,
        "frame",
        "Size",
        json!({"$udim2":[{"$udim":[0,100]},{"$udim":[0,100]}]}),
    )
    .unwrap();
    // Keep the authored top-left at x=300 while the centered frame shrinks
    // from 200 px to 100 px; its y center stays fixed in the safe area.
    world::set_property(
        lua,
        ctx,
        "frame",
        "Position",
        json!({"$udim2":[{"$udim":[0,350]},{"$udim":[0.5,0]}]}),
    )
    .unwrap();
}

#[test]
fn screen_gui_uses_snapshot_viewport_and_insets() {
    let ctx = snapshot();
    let d = display(&ctx);
    let mut cache = HashMap::new();
    let b = box_for(&ctx, "screen", &d, &mut cache, &mut HashSet::new(), 0).unwrap();
    assert_eq!([b.x, b.y, b.w, b.h], [0., 0., 800., 576.]);
}

#[test]
fn udim2_anchor_and_scale_project_to_expected_box() {
    let ctx = snapshot();
    let d = display(&ctx);
    let mut cache = HashMap::new();
    let b = box_for(&ctx, "frame", &d, &mut cache, &mut HashSet::new(), 0).unwrap();
    assert_eq!([b.x, b.y, b.w, b.h], [300., 238., 200., 100.]);
}

#[test]
fn render_keeps_v2_schema_and_projects_gui_player() {
    let ctx = snapshot();
    let frame = render(&ctx).unwrap();
    assert_eq!(frame["version"], 2);
    assert_eq!(frame["sequence"], 7);
    assert_eq!(frame["viewport"], json!([800, 600]));
    assert_eq!(frame["players"][0]["name"], "tester");
    assert_eq!(frame["gui"][0]["box"], json!([300., 238., 200., 100., 0.]));
}

#[test]
fn automatic_sizing_keeps_authored_minimum_for_empty_content() {
    let ctx = snapshot();
    let lua = mlua::Lua::new();
    super::super::signals::install(&lua, &ctx).unwrap();
    world::set_property(
        &lua,
        &ctx,
        "frame",
        "AutomaticSize",
        json!({"$enum":{"type":"AutomaticSize","value":2}}),
    )
    .unwrap();
    let d = display(&ctx);
    let mut cache = HashMap::new();
    let b = box_for(&ctx, "frame", &d, &mut cache, &mut HashSet::new(), 0).unwrap();
    assert_eq!([b.x, b.y, b.w, b.h], [300., 238., 200., 100.]);
}

#[test]
fn rich_text_decodes_entities_and_keeps_nested_unicode_runs() {
    let (text, runs) = rich_text("a&amp;<b>猫 e\u{301}</b><br/>z").unwrap();
    assert_eq!(text, "a&猫 e\u{301}\nz");
    assert_eq!(runs[1]["text"], "猫 e\u{301}");
    assert_eq!(runs[1]["style"]["weight"], 700);
}

#[test]
fn malformed_rich_text_is_not_interpreted_as_markup() {
    assert!(rich_text("<b>open").is_none());
    assert!(rich_text("<font color=red>x</font>").is_none());
}

#[test]
fn ui_list_layout_places_children_in_stable_name_order() {
    let ctx = snapshot();
    let lua = mlua::Lua::new();
    size_frame_for_layout(&ctx, &lua);
    let make_size = json!({"$udim2":[{"$udim":[0,20]},{"$udim":[0,10]}]});
    let delta = json!({"version":1,"delta":true,"sequence":10,"actions":[
        {"kind":"create","sequence":8,"node":{"id":"list","class_name":"UIListLayout","name":"List","parent":"frame","properties":{"FillDirection":{"$enum":{"type":"FillDirection","value":1}},"SortOrder":{"$enum":{"type":"SortOrder","value":0}},"HorizontalAlignment":{"$enum":{"type":"HorizontalAlignment","value":1}},"VerticalAlignment":{"$enum":{"type":"VerticalAlignment","value":1}},"Padding":{"$udim":[0,0]},"Wraps":false}}},
        {"kind":"create","sequence":9,"node":{"id":"a","class_name":"Frame","name":"A","parent":"frame","properties":{"Size":make_size,"Position":{"$udim2":[{"$udim":[0,0]},{"$udim":[0,0]}]},"AnchorPoint":{"$vector2":[0,0]},"Visible":true}}},
        {"kind":"create","sequence":10,"node":{"id":"b","class_name":"Frame","name":"B","parent":"frame","properties":{"Size":make_size,"Position":{"$udim2":[{"$udim":[0,0]},{"$udim":[0,0]}]},"AnchorPoint":{"$vector2":[0,0]},"Visible":true}}}
    ]});
    ctx.borrow_mut().apply_delta(&delta, None).unwrap();
    assert_eq!(layout_bounds(&ctx, "a").unwrap()[..2], [300., 238.]);
    assert_eq!(layout_bounds(&ctx, "b").unwrap()[..2], [300., 248.]);
}

#[test]
fn ui_grid_layout_uses_cell_stride_and_alignment() {
    let ctx = snapshot();
    let lua = mlua::Lua::new();
    size_frame_for_layout(&ctx, &lua);
    let cell = json!({"$udim2":[{"$udim":[0,20]},{"$udim":[0,10]}]});
    let padding = json!({"$udim2":[{"$udim":[0,5]},{"$udim":[0,5]}]});
    let child_size = json!({"$udim2":[{"$udim":[0,5]},{"$udim":[0,5]}]});
    let delta = json!({"version":1,"delta":true,"sequence":10,"actions":[
        {"kind":"create","sequence":8,"node":{"id":"grid","class_name":"UIGridLayout","name":"Grid","parent":"frame","properties":{"CellSize":cell,"CellPadding":padding,"FillDirection":{"$enum":{"type":"FillDirection","value":0}},"SortOrder":{"$enum":{"type":"SortOrder","value":0}},"HorizontalAlignment":{"$enum":{"type":"HorizontalAlignment","value":1}},"VerticalAlignment":{"$enum":{"type":"VerticalAlignment","value":1}},"StartCorner":{"$enum":{"type":"StartCorner","value":0}},"FillDirectionMaxCells":0}}},
        {"kind":"create","sequence":9,"node":{"id":"a","class_name":"Frame","name":"A","parent":"frame","properties":{"Size":child_size,"Position":{"$udim2":[{"$udim":[0,0]},{"$udim":[0,0]}]},"AnchorPoint":{"$vector2":[0,0]},"Visible":true}}},
        {"kind":"create","sequence":10,"node":{"id":"b","class_name":"Frame","name":"B","parent":"frame","properties":{"Size":child_size,"Position":{"$udim2":[{"$udim":[0,0]},{"$udim":[0,0]}]},"AnchorPoint":{"$vector2":[0,0]},"Visible":true}}}
    ]});
    ctx.borrow_mut().apply_delta(&delta, None).unwrap();
    assert_eq!(
        layout_bounds(&ctx, "a").unwrap(),
        [300., 238., 20., 10., 0.]
    );
    assert_eq!(
        layout_bounds(&ctx, "b").unwrap(),
        [325., 238., 20., 10., 0.]
    );
}

#[test]
fn ui_list_fill_flex_distributes_main_axis_space() {
    let ctx = snapshot();
    let lua = mlua::Lua::new();
    size_frame_for_layout(&ctx, &lua);
    let size = json!({"$udim2":[{"$udim":[0,20]},{"$udim":[0,10]}]});
    let delta = json!({"version":1,"delta":true,"sequence":10,"actions":[
        {"kind":"create","sequence":8,"node":{"id":"list","class_name":"UIListLayout","name":"List","parent":"frame","properties":{"FillDirection":{"$enum":{"type":"FillDirection","value":1}},"VerticalFlex":{"$enum":{"type":"UIFlexAlignment","value":1}},"SortOrder":{"$enum":{"type":"SortOrder","value":0}},"HorizontalAlignment":{"$enum":{"type":"HorizontalAlignment","value":1}},"VerticalAlignment":{"$enum":{"type":"VerticalAlignment","value":1}},"Padding":{"$udim":[0,0]},"Wraps":false}}},
        {"kind":"create","sequence":9,"node":{"id":"a","class_name":"Frame","name":"A","parent":"frame","properties":{"Size":size,"Position":{"$udim2":[{"$udim":[0,0]},{"$udim":[0,0]}]},"AnchorPoint":{"$vector2":[0,0]},"Visible":true}}},
        {"kind":"create","sequence":10,"node":{"id":"b","class_name":"Frame","name":"B","parent":"frame","properties":{"Size":size,"Position":{"$udim2":[{"$udim":[0,0]},{"$udim":[0,0]}]},"AnchorPoint":{"$vector2":[0,0]},"Visible":true}}}
    ]});
    ctx.borrow_mut().apply_delta(&delta, None).unwrap();
    assert_eq!(
        layout_bounds(&ctx, "frame").unwrap(),
        [300., 238., 100., 100., 0.]
    );
    assert_eq!(
        enum_value(&prop(&ctx, "list", "VerticalFlex", Json::Null)),
        Some(1)
    );
    assert_eq!(
        enum_value(&prop(&ctx, "list", "FillDirection", Json::Null)),
        Some(1)
    );
    assert!(component(&ctx, "a", "UIFlexItem").is_none());
    assert!(component(&ctx, "b", "UIFlexItem").is_none());
    let a = layout_bounds(&ctx, "a").unwrap();
    let b = layout_bounds(&ctx, "b").unwrap();
    assert_eq!(a[3], 50.);
    assert_eq!(b[3], 50.);
    assert_eq!(b[1], 288.);
}

#[test]
fn scrolling_frame_applies_pixel_delta_and_clamps_enabled_axis() {
    let ctx = snapshot();
    let delta = json!({"version":1,"delta":true,"sequence":8,"actions":[
        {"kind":"create","sequence":8,"node":{"id":"scroll","class_name":"ScrollingFrame","name":"Scroll","parent":"screen","properties":{
            "Position":{"$udim2":[{"$udim":[0,0]},{"$udim":[0,0]}]},
            "Size":{"$udim2":[{"$udim":[0,100]},{"$udim":[0,100]}]},
            "CanvasSize":{"$udim2":[{"$udim":[0,300]},{"$udim":[0,200]}]},
            "ScrollingDirection":{"$enum":{"type":"ScrollingDirection","name":"X","value":1}},
            "CanvasPosition":{"$vector2":[0,0]}
        }}}
    ]});
    ctx.borrow_mut().apply_delta(&delta, None).unwrap();

    assert_eq!(scroll_by(&ctx, "scroll", [500., 60.]).unwrap(), [200., 0.]);
    assert_eq!(
        vector2(&prop(
            &ctx,
            "scroll",
            "CanvasPosition",
            json!({"$vector2":[0,0]})
        )),
        Some([200., 0.])
    );
    assert_eq!(scroll_by(&ctx, "scroll", [50., 0.]).unwrap(), [0., 0.]);
}

fn setup_lua_gui_world() -> (
    mlua::Lua,
    WorldRef,
    super::super::scheduler::SchedulerRef,
) {
    let lua = mlua::Lua::new();
    let data = json!({
        "version": 1,
        "sequence": 1,
        "local_player": "player",
        "display": {"size": [800, 600], "device_insets": [0, 0, 0, 0], "core_insets": [0, 0, 0, 0]},
        "services": {
            "Players": "players",
            "CoreGui": "core_gui",
            "StarterGui": "starter_gui",
            "UserInputService": "uis"
        },
        "nodes": [
            {"id": "game", "class_name": "DataModel", "name": "game", "parent": null, "properties": {}},
            {"id": "players", "class_name": "Players", "name": "Players", "parent": "game", "properties": {}},
            {"id": "player", "class_name": "Player", "name": "tester", "parent": "players", "properties": {"DisplayName": "Tester"}},
            {"id": "pg", "class_name": "PlayerGui", "name": "PlayerGui", "parent": "player", "properties": {}},
            {"id": "core_gui", "class_name": "CoreGui", "name": "CoreGui", "parent": "game", "properties": {}},
            {"id": "starter_gui", "class_name": "StarterGui", "name": "StarterGui", "parent": "game", "properties": {}},
            {"id": "uis", "class_name": "UserInputService", "name": "UserInputService", "parent": "game", "properties": {}}
        ]
    });
    let ctx = Rc::new(RefCell::new(
        world::World::from_snapshot(&data, None).unwrap(),
    ));
    let scheduler = Rc::new(RefCell::new(super::super::scheduler::Scheduler::new()));
    super::super::scheduler::install(&lua, &scheduler).unwrap();
    super::super::errors::install(&lua).unwrap();
    super::super::enums::install(&lua).unwrap();
    super::super::numeric::install(&lua).unwrap();
    super::super::value_types::install(&lua).unwrap();
    world::install(&lua, &ctx).unwrap();
    super::super::misc_values::install(&lua, &ctx).unwrap();
    super::super::input::install(&lua, &ctx).unwrap();
    install(&lua, &ctx).unwrap();
    (lua, ctx, scheduler)
}

#[test]
fn get_gui_objects_at_position_sorts_display_order_zindex_behavior_and_creation_order() {
    let (lua, _ctx, _sched) = setup_lua_gui_world();
    lua.load(
        r#"
        local pg = game:GetService("Players").tester.PlayerGui
        local core = game:GetService("CoreGui")

        -- ScreenGui 1: DisplayOrder = 1, ZIndexBehavior = Sibling
        local sg_low = Instance.new("ScreenGui", pg)
        sg_low.Name = "LowScreen"
        sg_low.DisplayOrder = 1
        sg_low.ZIndexBehavior = Enum.ZIndexBehavior.Sibling
        assert(sg_low.ZIndexBehavior == Enum.ZIndexBehavior.Sibling)

        local branch_a = Instance.new("Frame", sg_low)
        branch_a.Name = "BranchA"
        branch_a.Position = UDim2.fromOffset(50, 50)
        branch_a.Size = UDim2.fromOffset(200, 200)
        branch_a.ZIndex = 1

        -- In Sibling mode, HighChildInA (ZIndex=99) is above BranchA, but STILL below BranchB (ZIndex=2)!
        local child_a = Instance.new("Frame", branch_a)
        child_a.Name = "HighChildInA"
        child_a.Position = UDim2.fromOffset(0, 0)
        child_a.Size = UDim2.fromOffset(200, 200)
        child_a.ZIndex = 99

        local branch_b = Instance.new("Frame", sg_low)
        branch_b.Name = "BranchB"
        branch_b.Position = UDim2.fromOffset(50, 50)
        branch_b.Size = UDim2.fromOffset(200, 200)
        branch_b.ZIndex = 2

        -- Sibling tie-breaker: same ZIndex=2 created after BranchB renders on top of BranchB
        local branch_c = Instance.new("Frame", sg_low)
        branch_c.Name = "BranchC"
        branch_c.Position = UDim2.fromOffset(50, 50)
        branch_c.Size = UDim2.fromOffset(200, 200)
        branch_c.ZIndex = 2

        -- ScreenGui 2: DisplayOrder = 5, ZIndexBehavior = Global (default)
        local sg_high = Instance.new("ScreenGui", pg)
        sg_high.Name = "HighScreen"
        sg_high.DisplayOrder = 5
        assert(sg_high.ZIndexBehavior == Enum.ZIndexBehavior.Global)

        local global_parent = Instance.new("Frame", sg_high)
        global_parent.Name = "GlobalParent"
        global_parent.Position = UDim2.fromOffset(50, 50)
        global_parent.Size = UDim2.fromOffset(200, 200)
        global_parent.ZIndex = 1

        local global_child = Instance.new("Frame", global_parent)
        global_child.Name = "GlobalHighChild"
        global_child.Position = UDim2.fromOffset(0, 0)
        global_child.Size = UDim2.fromOffset(200, 200)
        global_child.ZIndex = 50

        local global_mid = Instance.new("Frame", sg_high)
        global_mid.Name = "GlobalMidSibling"
        global_mid.Position = UDim2.fromOffset(50, 50)
        global_mid.Size = UDim2.fromOffset(200, 200)
        global_mid.ZIndex = 10

        -- Disabled ScreenGui must be ignored completely
        local sg_disabled = Instance.new("ScreenGui", pg)
        sg_disabled.DisplayOrder = 999
        sg_disabled.Enabled = false
        local disabled_frame = Instance.new("Frame", sg_disabled)
        disabled_frame.Name = "DisabledFrame"
        disabled_frame.Position = UDim2.fromOffset(0, 0)
        disabled_frame.Size = UDim2.fromOffset(800, 600)

        -- Invisible GuiObject and its children must be ignored completely
        local hidden_parent = Instance.new("Frame", sg_high)
        hidden_parent.Name = "HiddenParent"
        hidden_parent.Visible = false
        hidden_parent.Position = UDim2.fromOffset(50, 50)
        hidden_parent.Size = UDim2.fromOffset(200, 200)
        hidden_parent.ZIndex = 500
        local hidden_child = Instance.new("Frame", hidden_parent)
        hidden_child.Name = "HiddenChild"
        hidden_child.Visible = true
        hidden_child.Size = UDim2.fromOffset(200, 200)
        hidden_child.ZIndex = 501

        local hits = pg:GetGuiObjectsAtPosition(100, 100)
        local names = {}
        for i, obj in ipairs(hits) do
            names[i] = obj.Name
        end
        assert(#names == 7, "expected 7 hits, got " .. #names)
        -- HighScreen (DisplayOrder=5, Global): GlobalHighChild(50) > GlobalMidSibling(10) > GlobalParent(1)
        assert(names[1] == "GlobalHighChild", tostring(names[1]))
        assert(names[2] == "GlobalMidSibling", tostring(names[2]))
        assert(names[3] == "GlobalParent", tostring(names[3]))
        -- LowScreen (DisplayOrder=1, Sibling): BranchC(Z=2, newer) > BranchB(Z=2, older) > HighChildInA(under A Z=1) > BranchA(Z=1)
        assert(names[4] == "BranchC", tostring(names[4]))
        assert(names[5] == "BranchB", tostring(names[5]))
        assert(names[6] == "HighChildInA", tostring(names[6]))
        assert(names[7] == "BranchA", tostring(names[7]))

        -- CoreGui also supports BasePlayerGui:GetGuiObjectsAtPosition independently
        local core_sg = Instance.new("ScreenGui", core)
        local core_btn = Instance.new("TextButton", core_sg)
        core_btn.Name = "CoreOverlay"
        core_btn.Position = UDim2.fromOffset(10, 10)
        core_btn.Size = UDim2.fromOffset(40, 40)
        local core_hits = core:GetGuiObjectsAtPosition(25, 25)
        assert(#core_hits == 1 and core_hits[1] == core_btn)
        assert(#core:GetGuiObjectsAtPosition(400, 400) == 0)

        -- Reject non-finite and invalid arguments
        assert(not pcall(function() pg:GetGuiObjectsAtPosition(0/0, 10) end))
        assert(not pcall(function() pg:GetGuiObjectsAtPosition(10, math.huge) end))
        assert(not pcall(function() pg:GetGuiObjectsAtPosition(-math.huge, 10) end))
        assert(not pcall(function() pg:GetGuiObjectsAtPosition("10", 10) end))
        assert(not pcall(function() pg:GetGuiObjectsAtPosition(10) end))
        "#,
    )
    .exec()
    .unwrap();
}

#[test]
fn get_gui_objects_at_position_respects_clips_descendants_and_rotated_local_space() {
    let (lua, _ctx, _sched) = setup_lua_gui_world();
    lua.load(
        r#"
        local pg = game:GetService("Players").tester.PlayerGui
        local sg = Instance.new("ScreenGui", pg)

        -- Clipping container at [100, 100] size [100, 100] -> clip rect [100..200, 100..200]
        local clipper = Instance.new("Frame", sg)
        clipper.Name = "Clipper"
        clipper.ClipsDescendants = true
        clipper.Position = UDim2.fromOffset(100, 100)
        clipper.Size = UDim2.fromOffset(100, 100)

        -- Overflowing child extends from x=150 to x=270; x=230 is clipped out!
        local overflow = Instance.new("Frame", clipper)
        overflow.Name = "Overflow"
        overflow.Position = UDim2.fromOffset(50, 10)
        overflow.Size = UDim2.fromOffset(120, 40)

        local inside_hits = pg:GetGuiObjectsAtPosition(175, 125)
        assert(#inside_hits == 2 and inside_hits[1] == overflow and inside_hits[2] == clipper)

        local clipped_hits = pg:GetGuiObjectsAtPosition(230, 125)
        assert(#clipped_hits == 0, "point outside ClipsDescendants ancestor must not hit child")

        -- Disable ClipsDescendants: overflowing child now hits at x=230
        clipper.ClipsDescendants = false
        local unclipped_hits = pg:GetGuiObjectsAtPosition(230, 125)
        assert(#unclipped_hits == 1 and unclipped_hits[1] == overflow)
        clipper.Visible = false

        -- Rotated GuiObject: horizontal bar [350..450, 290..310] centered at (400, 300)
        local bar = Instance.new("Frame", sg)
        bar.Name = "RotatedBar"
        bar.Position = UDim2.fromOffset(400, 300)
        bar.AnchorPoint = Vector2.new(0.5, 0.5)
        bar.Size = UDim2.fromOffset(100, 20)
        bar.Rotation = 0

        -- Unrotated: (440, 300) hits, (400, 340) misses
        assert(#pg:GetGuiObjectsAtPosition(440, 300) == 1)
        assert(#pg:GetGuiObjectsAtPosition(400, 340) == 0)

        -- Rotate 90 degrees clockwise: now spans [390..410, 250..350]
        bar.Rotation = 90
        assert(#pg:GetGuiObjectsAtPosition(400, 340) == 1)
        assert(#pg:GetGuiObjectsAtPosition(440, 300) == 0)

        -- Rotate 45 degrees clockwise: main diagonal (+dx, +dy) hits, anti-diagonal (+dx, -dy) misses
        bar.Rotation = 45
        assert(#pg:GetGuiObjectsAtPosition(430, 330) == 1)
        assert(#pg:GetGuiObjectsAtPosition(430, 270) == 0)
        "#,
    )
    .exec()
    .unwrap();
}

#[test]
fn textbox_capture_focus_release_focus_and_is_focused_fire_signals_coherently() {
    let (lua, ctx, sched) = setup_lua_gui_world();
    lua.load(
        r#"
        done = false
        task.spawn(function()
            local pg = game:GetService("Players").tester.PlayerGui
            local uis = game:GetService("UserInputService")
            local sg = Instance.new("ScreenGui", pg)

            local tb1 = Instance.new("TextBox", sg)
            tb1.Name = "Box1"
            tb1.Size = UDim2.fromOffset(120, 30)
            tb1.Text = "initial"
            tb1.ClearTextOnFocus = true

            local tb2 = Instance.new("TextBox", sg)
            tb2.Name = "Box2"
            tb2.Position = UDim2.fromOffset(0, 40)
            tb2.Size = UDim2.fromOffset(120, 30)
            tb2.Text = "keep"
            tb2.ClearTextOnFocus = false

            local log = {}
            tb1.Focused:Connect(function()
                table.insert(log, "tb1:Focused:" .. tb1.Text)
            end)
            tb1.FocusLost:Connect(function(enterPressed, inputObj)
                table.insert(log, string.format("tb1:FocusLost:%s:%s", tostring(enterPressed), tostring(inputObj)))
            end)
            tb2.Focused:Connect(function()
                table.insert(log, "tb2:Focused:" .. tb2.Text)
            end)
            tb2.FocusLost:Connect(function(enterPressed, inputObj)
                table.insert(log, string.format("tb2:FocusLost:%s:%s", tostring(enterPressed), tostring(inputObj)))
            end)
            uis.TextBoxFocused:Connect(function(box)
                table.insert(log, "uis:Focused:" .. box.Name)
            end)
            uis.TextBoxFocusReleased:Connect(function(box)
                table.insert(log, "uis:Released:" .. box.Name)
            end)

            assert(not tb1:IsFocused() and not tb2:IsFocused())
            assert(uis:GetFocusedTextBox() == nil)
            assert(tb1.CursorPosition == -1 and tb1.SelectionStart == -1)

            -- CaptureFocus on tb1 clears text (ClearTextOnFocus=true) and fires Focused
            tb1:CaptureFocus()
            assert(tb1:IsFocused() and not tb2:IsFocused())
            assert(uis:GetFocusedTextBox() == tb1)
            assert(tb1.Text == "")
            assert(tb1.CursorPosition == 1)

            -- Calling CaptureFocus again while already focused is a no-op
            tb1:CaptureFocus()
            task.wait()
            assert(#log == 2, "expected 2 events after idempotent CaptureFocus, got " .. #log)

            -- Capturing tb2 releases tb1 (enterPressed=false, input=nil) before focusing tb2
            tb2:CaptureFocus()
            assert(not tb1:IsFocused() and tb2:IsFocused())
            assert(uis:GetFocusedTextBox() == tb2)
            assert(tb2.Text == "keep")
            assert(tb2.CursorPosition == 5)
            assert(tb1.CursorPosition == -1)

            -- ReleaseFocus(true) passes enterPressed=true, input=nil
            tb2:ReleaseFocus(true)
            assert(not tb2:IsFocused())
            assert(uis:GetFocusedTextBox() == nil)

            -- Releasing an unfocused TextBox is a no-op, while bad arg types throw
            tb2:ReleaseFocus()
            assert(not pcall(function() tb2:ReleaseFocus("yes") end))

            -- Invisible or non-interactable TextBox cannot capture focus, and hiding releases focus
            tb2:CaptureFocus()
            assert(tb2:IsFocused())
            tb2.Visible = false
            assert(not tb2:IsFocused())
            tb2:CaptureFocus()
            assert(not tb2:IsFocused())
            task.wait()

            local expected = {
                "tb1:Focused:",
                "uis:Focused:Box1",
                "tb1:FocusLost:false:nil",
                "uis:Released:Box1",
                "tb2:Focused:keep",
                "uis:Focused:Box2",
                "tb2:FocusLost:true:nil",
                "uis:Released:Box2",
                "tb2:Focused:keep",
                "uis:Focused:Box2",
                "tb2:FocusLost:false:nil",
                "uis:Released:Box2",
            }
            assert(#log == #expected, "unexpected event count: " .. #log)
            for i = 1, #expected do
                assert(log[i] == expected[i], string.format("event %d: %s ~= %s", i, tostring(log[i]), expected[i]))
            end
            done = true
        end)
        "#,
    )
    .exec()
    .unwrap();
    let start = std::time::Instant::now();
    for step in 0..8 {
        let report = super::super::scheduler::step(
            &lua,
            &sched,
            start + std::time::Duration::from_millis(step * 20),
            std::time::Duration::from_millis(100),
        );
        assert!(report.errors.is_empty(), "{:?}", report.errors);
    }
    assert!(lua.globals().get::<bool>("done").unwrap());
    assert_eq!(ctx.borrow().focused_textbox, None);
}

#[test]
fn ui_size_and_text_size_constraints_clamp_layout_flex_and_text_fitting() {
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .join("tests/fixtures");
    let text_ctx = crate::engine_text_measure::Context::new(Some(std::sync::Arc::new(
        crate::engine_services::local_text::LocalTextBackend::new(root),
    )));
    let _scope = crate::engine_text_measure::enter(&text_ctx);

    let (lua, _ctx, _sched) = setup_lua_gui_world();
    lua.load(
        r#"
        local pg = game:GetService("Players").tester.PlayerGui
        local sg = Instance.new("ScreenGui", pg)

        -- 1. Direct UISizeConstraint MinSize / MaxSize (including default math.huge MaxSize)
        local panel = Instance.new("Frame", sg)
        panel.Size = UDim2.fromOffset(30, 500)
        local size_c = Instance.new("UISizeConstraint", panel)
        assert(size_c.MinSize == Vector2.zero)
        assert(size_c.MaxSize.X == math.huge and size_c.MaxSize.Y == math.huge)
        size_c.MinSize = Vector2.new(80, 40)
        assert(panel.AbsoluteSize == Vector2.new(80, 500), tostring(panel.AbsoluteSize))
        size_c.MaxSize = Vector2.new(200, 160)
        assert(panel.AbsoluteSize == Vector2.new(80, 160), tostring(panel.AbsoluteSize))
        panel.Size = UDim2.fromOffset(350, 20)
        assert(panel.AbsoluteSize == Vector2.new(200, 40), tostring(panel.AbsoluteSize))
        assert(not pcall(function() size_c.MinSize = Vector2.new(-1, 10) end))
        assert(not pcall(function() size_c.MinSize = Vector2.new(math.huge, 10) end))

        -- 2. UISizeConstraint inside UIListLayout flex & stretch with infinite MaxSize on one axis
        local flex_box = Instance.new("Frame", sg)
        flex_box.Size = UDim2.fromOffset(300, 100)
        local list = Instance.new("UIListLayout", flex_box)
        list.FillDirection = Enum.FillDirection.Horizontal
        list.HorizontalFlex = Enum.UIFlexAlignment.Fill
        list.VerticalFlex = Enum.UIFlexAlignment.Fill
        list.ItemLineAlignment = Enum.ItemLineAlignment.Stretch

        local item_a = Instance.new("Frame", flex_box)
        item_a.Name = "A"
        item_a.Size = UDim2.fromOffset(20, 20)
        local item_a_c = Instance.new("UISizeConstraint", item_a)
        item_a_c.MaxSize = Vector2.new(90, math.huge)

        local item_b = Instance.new("Frame", flex_box)
        item_b.Name = "B"
        item_b.Size = UDim2.fromOffset(20, 20)

        -- item_a caps width at 90 and stretches height to 100; item_b absorbs remaining 210 width!
        assert(item_a.AbsoluteSize == Vector2.new(90, 100), tostring(item_a.AbsoluteSize))
        assert(item_b.AbsoluteSize == Vector2.new(210, 100), tostring(item_b.AbsoluteSize))

        -- 3. UITextSizeConstraint with TextScaled, unscaled TextSize, and AutomaticSize
        local label = Instance.new("TextLabel", sg)
        label.FontFace = Font.new("rbxasset://fonts/families/NotoSans.json")
        label.Text = "Hello"
        label.Size = UDim2.fromOffset(400, 120)
        label.TextScaled = true

        local text_c = Instance.new("UITextSizeConstraint", label)
        assert(text_c.MinTextSize == 1 and text_c.MaxTextSize == 100)
        text_c.MinTextSize = 12
        text_c.MaxTextSize = 24
        assert(label.TextBounds.Y == 24 and label.TextFits, tostring(label.TextBounds))

        -- Unscaled TextSize larger than MaxTextSize clamps down to MaxTextSize; smaller than MinTextSize clamps up
        label.TextScaled = false
        label.TextSize = 60
        assert(label.TextBounds.Y == 24, tostring(label.TextBounds))
        label.TextSize = 6
        assert(label.TextBounds.Y == 12, tostring(label.TextBounds))

        -- AutomaticSize on text also respects UITextSizeConstraint + UISizeConstraint
        label.Size = UDim2.fromOffset(0, 0)
        label.TextSize = 48
        label.AutomaticSize = Enum.AutomaticSize.XY
        local label_sc = Instance.new("UISizeConstraint", label)
        label_sc.MinSize = Vector2.new(150, 30)
        assert(label.AbsoluteSize.X == 150 and label.AbsoluteSize.Y == 30, tostring(label.AbsoluteSize))
        "#,
    )
    .exec()
    .unwrap();
}

#[test]
fn ui_scale_multiplies_element_size_and_descendant_offsets_across_hierarchy() {
    let (lua, _ctx, _sched) = setup_lua_gui_world();
    lua.load(
        r#"
        local pg = game:GetService("Players").tester.PlayerGui
        local sg = Instance.new("ScreenGui", pg)

        local root_frame = Instance.new("Frame", sg)
        root_frame.Position = UDim2.fromOffset(20, 30)
        root_frame.Size = UDim2.fromOffset(200, 100)

        local s1 = Instance.new("UIScale", root_frame)
        assert(s1.Scale == 1.0)
        assert(root_frame.AbsoluteSize == Vector2.new(200, 100))

        s1.Scale = 1.5
        assert(root_frame.AbsoluteSize == Vector2.new(300, 150), tostring(root_frame.AbsoluteSize))
        assert(root_frame.AbsolutePosition == Vector2.new(20, 30))

        -- Offset child inherits parent scale (1.5x) and compounds its own UIScale (2.0x -> 3.0x)
        local child_offset = Instance.new("Frame", root_frame)
        child_offset.Position = UDim2.fromOffset(10, 20)
        child_offset.Size = UDim2.fromOffset(40, 20)
        assert(child_offset.AbsolutePosition == Vector2.new(35, 60), tostring(child_offset.AbsolutePosition))
        assert(child_offset.AbsoluteSize == Vector2.new(60, 30), tostring(child_offset.AbsoluteSize))

        local s2 = Instance.new("UIScale", child_offset)
        s2.Scale = 2.0
        assert(child_offset.AbsoluteSize == Vector2.new(120, 60), tostring(child_offset.AbsoluteSize))

        -- Scale-relative child scales via parent's resolved size without double-scaling
        local child_scale = Instance.new("Frame", root_frame)
        child_scale.Size = UDim2.fromScale(0.5, 0.5)
        assert(child_scale.AbsoluteSize == Vector2.new(150, 75), tostring(child_scale.AbsoluteSize))

        -- ScreenGui-level UIScale scales descendant offsets while keeping ScreenGui viewport size
        local sg2 = Instance.new("ScreenGui", pg)
        local sg_scale = Instance.new("UIScale", sg2)
        sg_scale.Scale = 0.5
        assert(sg2.AbsoluteSize == Vector2.new(800, 600))
        local hub_win = Instance.new("Frame", sg2)
        hub_win.Position = UDim2.fromOffset(100, 80)
        hub_win.Size = UDim2.fromOffset(500, 300)
        assert(hub_win.AbsolutePosition == Vector2.new(50, 40), tostring(hub_win.AbsolutePosition))
        assert(hub_win.AbsoluteSize == Vector2.new(250, 150), tostring(hub_win.AbsoluteSize))
        "#,
    )
    .exec()
    .unwrap();
}

#[test]
fn ui_aspect_ratio_constraint_honors_fit_within_max_size_scale_with_parent_and_size_constraint() {
    let (lua, _ctx, _sched) = setup_lua_gui_world();
    lua.load(
        r#"
        local pg = game:GetService("Players").tester.PlayerGui
        local sg = Instance.new("ScreenGui", pg)

        local host = Instance.new("Frame", sg)
        host.Size = UDim2.fromOffset(400, 300)

        -- 1. FitWithinMaxSize (default)
        local fit_box = Instance.new("Frame", host)
        fit_box.Size = UDim2.fromOffset(200, 80)
        local ar = Instance.new("UIAspectRatioConstraint", fit_box)
        assert(ar.AspectRatio == 1.0)
        assert(ar.AspectType == Enum.AspectType.FitWithinMaxSize)
        assert(ar.DominantAxis == Enum.DominantAxis.Width)
        assert(fit_box.AbsoluteSize == Vector2.new(80, 80), tostring(fit_box.AbsoluteSize))

        ar.AspectRatio = 2.0
        assert(fit_box.AbsoluteSize == Vector2.new(160, 80), tostring(fit_box.AbsoluteSize))
        fit_box.Size = UDim2.fromOffset(100, 300)
        assert(fit_box.AbsoluteSize == Vector2.new(100, 50), tostring(fit_box.AbsoluteSize))

        -- 2. ScaleWithParentSize + DominantAxis.Width / Height
        local prop_box = Instance.new("Frame", host)
        prop_box.Size = UDim2.new(0.5, 0, 0, 0) -- resolved width = 200, height = 0
        local ar2 = Instance.new("UIAspectRatioConstraint", prop_box)
        ar2.AspectType = Enum.AspectType.ScaleWithParentSize
        ar2.DominantAxis = Enum.DominantAxis.Width
        ar2.AspectRatio = 0.5
        assert(prop_box.AbsoluteSize == Vector2.new(200, 400), tostring(prop_box.AbsoluteSize))

        prop_box.Size = UDim2.new(0, 0, 0.5, 0) -- resolved height = 150
        ar2.DominantAxis = Enum.DominantAxis.Height
        ar2.AspectRatio = 2.0
        assert(prop_box.AbsoluteSize == Vector2.new(300, 150), tostring(prop_box.AbsoluteSize))

        -- 3. Combined UISizeConstraint + UIAspectRatioConstraint on a responsive window
        local combo = Instance.new("Frame", sg)
        combo.Size = UDim2.fromScale(1, 1) -- 800 x 600
        local sc = Instance.new("UISizeConstraint", combo)
        sc.MaxSize = Vector2.new(500, 400)
        local ar3 = Instance.new("UIAspectRatioConstraint", combo)
        ar3.AspectRatio = 2.0
        assert(combo.AbsoluteSize == Vector2.new(500, 250), tostring(combo.AbsoluteSize))

        -- 4. UIAspectRatioConstraint inside UIListLayout preserves aspect ratio
        local list_host = Instance.new("Frame", sg)
        list_host.Size = UDim2.fromOffset(300, 200)
        local list = Instance.new("UIListLayout", list_host)
        list.FillDirection = Enum.FillDirection.Horizontal
        local icon = Instance.new("Frame", list_host)
        icon.Size = UDim2.fromOffset(100, 40)
        local icon_ar = Instance.new("UIAspectRatioConstraint", icon)
        icon_ar.AspectRatio = 1.0
        assert(icon.AbsoluteSize == Vector2.new(40, 40), tostring(icon.AbsoluteSize))
        "#,
    )
    .exec()
    .unwrap();
}

#[test]
fn ui_page_layout_navigates_next_previous_jump_to_index_circular_and_fires_signals() {
    let (lua, _ctx, sched) = setup_lua_gui_world();
    lua.load(
        r#"
        done = false
        task.spawn(function()
            local pg = game:GetService("Players").tester.PlayerGui
            local sg = Instance.new("ScreenGui", pg)

            local container = Instance.new("Frame", sg)
            container.Name = "TabViewport"
            container.Position = UDim2.fromOffset(50, 60)
            container.Size = UDim2.fromOffset(300, 200)
            container.ClipsDescendants = true

            local pl = Instance.new("UIPageLayout", container)
            pl.FillDirection = Enum.FillDirection.Horizontal
            pl.Padding = UDim.new(0, 10)
            pl.SortOrder = Enum.SortOrder.LayoutOrder
            pl.Circular = false

            -- Empty page layout starts with nil CurrentPage and safe no-ops
            assert(pl.CurrentPage == nil)
            pl:Next()
            pl:Previous()
            pl:JumpToIndex(0)
            assert(not pcall(function() pl.CurrentPage = container end))

            local p0 = Instance.new("Frame", container)
            p0.Name = "Home"
            p0.LayoutOrder = 1
            p0.Size = UDim2.fromScale(1, 1)

            local p1 = Instance.new("Frame", container)
            p1.Name = "Combat"
            p1.LayoutOrder = 2
            p1.Size = UDim2.fromScale(1, 1)

            local p2 = Instance.new("Frame", container)
            p2.Name = "Settings"
            p2.LayoutOrder = 3
            p2.Size = UDim2.fromScale(1, 1)

            assert(pl.CurrentPage == p0)
            assert(p0.AbsolutePosition == Vector2.new(50, 60), tostring(p0.AbsolutePosition))
            assert(p1.AbsolutePosition == Vector2.new(360, 60), tostring(p1.AbsolutePosition))
            assert(p2.AbsolutePosition == Vector2.new(670, 60), tostring(p2.AbsolutePosition))
            assert(pl.AbsoluteContentSize == Vector2.new(920, 200), tostring(pl.AbsoluteContentSize))

            local events = {}
            pl.PageLeave:Connect(function(oldPage)
                table.insert(events, "leave:" .. oldPage.Name)
            end)
            pl.PageEnter:Connect(function(newPage)
                table.insert(events, "enter:" .. newPage.Name)
            end)
            pl.Stopped:Connect(function(curPage)
                table.insert(events, "stopped:" .. curPage.Name)
            end)

            -- Clamped Previous at start does not transition
            pl:Previous()
            task.wait()
            assert(#events == 0 and pl.CurrentPage == p0)

            -- Next() -> p1 moves p1 to container origin and p0 left
            pl:Next()
            assert(pl.CurrentPage == p1)
            assert(p0.AbsolutePosition == Vector2.new(-260, 60), tostring(p0.AbsolutePosition))
            assert(p1.AbsolutePosition == Vector2.new(50, 60), tostring(p1.AbsolutePosition))
            assert(p2.AbsolutePosition == Vector2.new(360, 60), tostring(p2.AbsolutePosition))
            assert(pl.AbsoluteContentSize == Vector2.new(920, 200))

            -- Hit test inside clipped container hits active page p1, not off-screen p0/p2
            local hits = pg:GetGuiObjectsAtPosition(100, 100)
            assert(#hits == 2 and hits[1] == p1 and hits[2] == container)

            -- Next() -> p2, then Next() clamps at p2 when Circular == false
            pl:Next()
            assert(pl.CurrentPage == p2)
            assert(p2.AbsolutePosition == Vector2.new(50, 60))
            pl:Next()
            assert(pl.CurrentPage == p2)

            -- JumpToIndex (0-based) clamps when Circular == false
            pl:JumpToIndex(-5)
            assert(pl.CurrentPage == p0)
            pl:JumpToIndex(99)
            assert(pl.CurrentPage == p2)
            pl:JumpToIndex(1)
            assert(pl.CurrentPage == p1)

            -- JumpTo(page) & Previous()
            pl:JumpTo(p2)
            assert(pl.CurrentPage == p2)
            pl:Previous()
            assert(pl.CurrentPage == p1)

            -- Circular wrapping
            pl.Circular = true
            pl:JumpToIndex(2)
            assert(pl.CurrentPage == p2)
            pl:Next()
            assert(pl.CurrentPage == p0, "Circular Next() from last page must wrap to 0")
            pl:Previous()
            assert(pl.CurrentPage == p2, "Circular Previous() from 0 must wrap to last page")
            pl:JumpToIndex(4) -- 4 % 3 == 1
            assert(pl.CurrentPage == p1)
            pl:JumpToIndex(-1) -- (-1) mod 3 == 2
            assert(pl.CurrentPage == p2)

            assert(not pcall(function() pl:JumpTo(Instance.new("Part")) end))
            assert(not pcall(function() pl:JumpToIndex(0/0) end))
            task.wait()

            local expected = {
                "leave:Home", "enter:Combat", "stopped:Combat",
                "leave:Combat", "enter:Settings", "stopped:Settings",
                "leave:Settings", "enter:Home", "stopped:Home",
                "leave:Home", "enter:Settings", "stopped:Settings",
                "leave:Settings", "enter:Combat", "stopped:Combat",
                "leave:Combat", "enter:Settings", "stopped:Settings",
                "leave:Settings", "enter:Combat", "stopped:Combat",
                "leave:Combat", "enter:Settings", "stopped:Settings",
                "leave:Settings", "enter:Home", "stopped:Home",
                "leave:Home", "enter:Settings", "stopped:Settings",
                "leave:Settings", "enter:Combat", "stopped:Combat",
                "leave:Combat", "enter:Settings", "stopped:Settings",
            }
            assert(#events == #expected, "expected " .. #expected .. " page events, got " .. #events)
            for i = 1, #expected do
                assert(events[i] == expected[i], string.format("event %d: %s ~= %s", i, tostring(events[i]), expected[i]))
            end
            done = true
        end)
        "#,
    )
    .exec()
    .unwrap();
    let start = std::time::Instant::now();
    for step in 0..8 {
        let report = super::super::scheduler::step(
            &lua,
            &sched,
            start + std::time::Duration::from_millis(step * 20),
            std::time::Duration::from_millis(100),
        );
        assert!(report.errors.is_empty(), "{:?}", report.errors);
    }
    assert!(lua.globals().get::<bool>("done").unwrap());
}

#[test]
fn ui_table_layout_aligns_rows_columns_and_fills_empty_space() {
    let (lua, _ctx, _sched) = setup_lua_gui_world();
    lua.load(
        r#"
        local pg = game:GetService("Players").tester.PlayerGui
        local sg = Instance.new("ScreenGui", pg)

        local tbl_frame = Instance.new("Frame", sg)
        tbl_frame.Position = UDim2.fromOffset(10, 20)
        tbl_frame.Size = UDim2.fromOffset(210, 110)

        local tl = Instance.new("UITableLayout", tbl_frame)
        tl.MajorAxis = Enum.TableMajorAxis.RowMajor
        tl.SortOrder = Enum.SortOrder.LayoutOrder
        tl.Padding = UDim2.fromOffset(10, 10)

        local r1 = Instance.new("Frame", tbl_frame)
        r1.LayoutOrder = 1
        local r1c1 = Instance.new("Frame", r1)
        r1c1.LayoutOrder = 1
        r1c1.Size = UDim2.fromOffset(60, 30)
        local r1c2 = Instance.new("Frame", r1)
        r1c2.LayoutOrder = 2
        r1c2.Size = UDim2.fromOffset(80, 40)

        local r2 = Instance.new("Frame", tbl_frame)
        r2.LayoutOrder = 2
        local r2c1 = Instance.new("Frame", r2)
        r2c1.LayoutOrder = 1
        r2c1.Size = UDim2.fromOffset(100, 25)
        local r2c2 = Instance.new("Frame", r2)
        r2c2.LayoutOrder = 2
        r2c2.Size = UDim2.fromOffset(50, 50)

        -- Col widths: max(60,100)=100, max(80,50)=80; Row heights: max(30,40)=40, max(25,50)=50
        assert(r1c1.AbsolutePosition == Vector2.new(10, 20), tostring(r1c1.AbsolutePosition))
        assert(r1c2.AbsolutePosition == Vector2.new(120, 20), tostring(r1c2.AbsolutePosition))
        assert(r2c1.AbsolutePosition == Vector2.new(10, 70), tostring(r2c1.AbsolutePosition))
        assert(r2c2.AbsolutePosition == Vector2.new(120, 70), tostring(r2c2.AbsolutePosition))
        assert(tl.AbsoluteContentSize == Vector2.new(190, 100), tostring(tl.AbsoluteContentSize))

        -- FillEmptySpaceColumns & FillEmptySpaceRows distribute leftover (20w -> +10/col, 10h -> +5/row)
        tl.FillEmptySpaceColumns = true
        tl.FillEmptySpaceRows = true
        tl:ApplyLayout()
        assert(r1c1.AbsoluteSize == Vector2.new(110, 45), tostring(r1c1.AbsoluteSize))
        assert(r1c2.AbsoluteSize == Vector2.new(90, 45), tostring(r1c2.AbsoluteSize))
        assert(r2c2.AbsolutePosition == Vector2.new(130, 75), tostring(r2c2.AbsolutePosition))
        "#,
    )
    .exec()
    .unwrap();
}

#[test]
fn gui_service_screen_resolution_selected_object_and_selection_signals() {
    let (lua, _ctx, sched) = setup_lua_gui_world();
    lua.load(
        r#"
        done = false
        task.spawn(function()
            local gs = game:GetService("GuiService")
            local pg = game:GetService("Players").tester.PlayerGui
            local sg = Instance.new("ScreenGui", pg)

            assert(gs:GetScreenResolution() == Vector2.new(800, 600), tostring(gs:GetScreenResolution()))
            assert(gs.AutoSelectGuiEnabled == true)
            assert(gs.SelectedObject == nil)

            local log = {}
            gs.Changed:Connect(function(prop)
                table.insert(log, "gs:" .. prop)
            end)

            gs.AutoSelectGuiEnabled = false
            assert(gs.AutoSelectGuiEnabled == false)
            assert(not pcall(function() gs.AutoSelectGuiEnabled = "no" end))

            local b1 = Instance.new("TextButton", sg)
            b1.Name = "Btn1"
            local b2 = Instance.new("TextButton", sg)
            b2.Name = "Btn2"

            b1.SelectionGained:Connect(function()
                table.insert(log, "b1:Gained")
            end)
            b1.SelectionLost:Connect(function()
                table.insert(log, "b1:Lost")
            end)
            b2.SelectionGained:Connect(function()
                table.insert(log, "b2:Gained")
            end)
            b2.SelectionLost:Connect(function()
                table.insert(log, "b2:Lost")
            end)

            gs.SelectedObject = b1
            assert(gs.SelectedObject == b1)
            gs.SelectedObject = b1 -- idempotent

            gs.SelectedObject = b2
            assert(gs.SelectedObject == b2)

            gs.SelectedObject = nil
            assert(gs.SelectedObject == nil)

            -- Destroying selected object clears SelectedObject cleanly
            gs.SelectedObject = b1
            b1:Destroy()
            assert(gs.SelectedObject == nil)
            assert(not pcall(function() gs.SelectedObject = b1 end))
            assert(not pcall(function() gs.SelectedObject = Instance.new("Part") end))
            task.wait()

            local expected = {
                "gs:AutoSelectGuiEnabled",
                "gs:SelectedObject",
                "b1:Gained",
                "gs:SelectedObject",
                "b1:Lost",
                "b2:Gained",
                "gs:SelectedObject",
                "b2:Lost",
                "gs:SelectedObject",
                "b1:Gained",
            }
            assert(#log == #expected, "unexpected selection log count: " .. #log)
            for i = 1, #expected do
                assert(log[i] == expected[i], string.format("log %d: %s ~= %s", i, tostring(log[i]), expected[i]))
            end
            done = true
        end)
        "#,
    )
    .exec()
    .unwrap();
    let start = std::time::Instant::now();
    for step in 0..8 {
        let report = super::super::scheduler::step(
            &lua,
            &sched,
            start + std::time::Duration::from_millis(step * 20),
            std::time::Duration::from_millis(100),
        );
        assert!(report.errors.is_empty(), "{:?}", report.errors);
    }
    assert!(lua.globals().get::<bool>("done").unwrap());

    // Headless world without display snapshot falls back to 1920x1080
    let headless_lua = mlua::Lua::new();
    let headless_data = json!({
        "version": 1,
        "sequence": 0,
        "services": {"GuiService": "gs"},
        "nodes": [
            {"id": "game", "class_name": "DataModel", "name": "game"},
            {"id": "gs", "class_name": "GuiService", "name": "GuiService", "parent": "game"}
        ]
    });
    let headless_ctx = Rc::new(RefCell::new(
        world::World::from_snapshot(&headless_data, None).unwrap(),
    ));
    super::super::value_types::install(&headless_lua).unwrap();
    super::super::numeric::install(&headless_lua).unwrap();
    world::install(&headless_lua, &headless_ctx).unwrap();
    install(&headless_lua, &headless_ctx).unwrap();
    let res: [f64; 2] = headless_lua
        .load("local r = game:GetService('GuiService'):GetScreenResolution(); return {r.X, r.Y}")
        .eval()
        .unwrap();
    assert_eq!(res, [1920.0, 1080.0]);
}

#[test]
fn projected_ui_constraints_and_page_table_layouts_do_not_materialize_node_wrappers() {
    use crate::engine_world_projection::ProjectionContext;
    use crate::engine_world_view::SharedWorldView;
    use rove_client_core::world::WorldStore;

    let store = WorldStore::from_snapshot(&json!({
        "version": 1,
        "sequence": 4,
        "nodes": [
            {"id": "game", "class_name": "DataModel", "name": "Game", "parent": null, "properties": {}},
            {"id": "players", "class_name": "Players", "name": "Players", "parent": "game", "properties": {}},
            {"id": "player", "class_name": "Player", "name": "tester", "parent": "players", "properties": {}},
            {"id": "pg", "class_name": "PlayerGui", "name": "PlayerGui", "parent": "player", "properties": {}},
            {"id": "sg", "class_name": "ScreenGui", "name": "HubScreen", "parent": "pg", "properties": {"Enabled": true}},
            {"id": "win", "class_name": "Frame", "name": "Window", "parent": "sg", "properties": {
                "Position": {"$udim2": [{"$udim": [0, 20]}, {"$udim": [0, 30]}]},
                "Size": {"$udim2": [{"$udim": [0, 200]}, {"$udim": [0, 150]}]},
                "Visible": true
            }},
            {"id": "win_scale", "class_name": "UIScale", "name": "UIScale", "parent": "win", "properties": {"Scale": 1.5}},
            {"id": "win_sc", "class_name": "UISizeConstraint", "name": "UISizeConstraint", "parent": "win", "properties": {
                "MinSize": {"$vector2": [100, 100]},
                "MaxSize": {"$vector2": [400, 200]}
            }},
            {"id": "win_ar", "class_name": "UIAspectRatioConstraint", "name": "UIAspectRatioConstraint", "parent": "win", "properties": {
                "AspectRatio": 1.5,
                "AspectType": {"$enum": {"value": 0}},
                "DominantAxis": {"$enum": {"value": 0}}
            }},
            {"id": "pages", "class_name": "Frame", "name": "Pages", "parent": "win", "properties": {
                "Position": {"$udim2": [{"$udim": [0, 0]}, {"$udim": [0, 0]}]},
                "Size": {"$udim2": [{"$udim": [1, 0]}, {"$udim": [1, 0]}]},
                "Visible": true
            }},
            {"id": "pl", "class_name": "UIPageLayout", "name": "UIPageLayout", "parent": "pages", "properties": {
                "FillDirection": {"$enum": {"value": 0}},
                "SortOrder": {"$enum": {"value": 2}},
                "Padding": {"$udim": [0, 10]}
            }},
            {"id": "p0", "class_name": "Frame", "name": "Page0", "parent": "pages", "properties": {
                "Size": {"$udim2": [{"$udim": [1, 0]}, {"$udim": [1, 0]}]},
                "LayoutOrder": 1, "Visible": true
            }},
            {"id": "p1", "class_name": "Frame", "name": "Page1", "parent": "pages", "properties": {
                "Size": {"$udim2": [{"$udim": [1, 0]}, {"$udim": [1, 0]}]},
                "LayoutOrder": 2, "Visible": true
            }},
            {"id": "tbl", "class_name": "Frame", "name": "Table", "parent": "p0", "properties": {
                "Size": {"$udim2": [{"$udim": [1, 0]}, {"$udim": [1, 0]}]},
                "Visible": true
            }},
            {"id": "tl", "class_name": "UITableLayout", "name": "UITableLayout", "parent": "tbl", "properties": {
                "MajorAxis": {"$enum": {"value": 0}},
                "SortOrder": {"$enum": {"value": 2}}
            }},
            {"id": "row0", "class_name": "Frame", "name": "Row0", "parent": "tbl", "properties": {
                "LayoutOrder": 1, "Visible": true
            }},
            {"id": "cell0", "class_name": "TextLabel", "name": "Cell0", "parent": "row0", "properties": {
                "Size": {"$udim2": [{"$udim": [0, 40]}, {"$udim": [0, 20]}]},
                "LayoutOrder": 1, "Visible": true, "Text": "Item"
            }}
        ]
    }))
    .unwrap();
    let proj_ctx = ProjectionContext::from_parts(Arc::new(HashMap::new()), HashMap::new());
    let shared = SharedWorldView::projected(store.view(), proj_ctx);
    let header = json!({
        "version": 1,
        "sequence": 4,
        "local_player": "player",
        "display": {"size": [800, 600], "device_insets": [0, 0, 0, 0], "core_insets": [0, 0, 0, 0]},
        "services": {"Players": "players"}
    });
    let lua = mlua::Lua::new();
    let ctx = Rc::new(RefCell::new(
        world::World::from_snapshot(&header, Some(&shared)).unwrap(),
    ));
    super::super::scheduler::install(
        &lua,
        &Rc::new(RefCell::new(super::super::scheduler::Scheduler::new())),
    )
    .unwrap();
    super::super::errors::install(&lua).unwrap();
    super::super::enums::install(&lua).unwrap();
    super::super::numeric::install(&lua).unwrap();
    super::super::value_types::install(&lua).unwrap();
    world::install(&lua, &ctx).unwrap();
    install(&lua, &ctx).unwrap();

    let baseline_materialized = ctx.borrow().nodes.materialized_count();
    let watched = [
        "sg", "win", "win_scale", "win_sc", "win_ar", "pages", "pl", "p0", "p1", "tbl", "tl",
        "row0", "cell0",
    ];
    for id in watched {
        assert!(
            !ctx.borrow().nodes.is_materialized(id),
            "{id} unexpectedly materialized at baseline"
        );
    }

    // win: 200*1.5 = 300, 150*1.5 = 225 -> clamped by MaxSize(400*1.5=600, 200*1.5=300) -> (300, 225) -> AspectRatio 1.5 -> (300, 200)
    assert_eq!(layout_bounds(&ctx, "win").unwrap(), [20., 30., 300., 200., 0.]);
    assert_eq!(layout_bounds(&ctx, "p0").unwrap(), [20., 30., 300., 200., 0.]);
    // p1 sits after p0 (300) + Padding (10 * 1.5 = 15) -> x = 335
    assert_eq!(layout_bounds(&ctx, "p1").unwrap(), [335., 30., 300., 200., 0.]);
    // cell0 inside p0->tbl->row0 has offset size (40, 20) scaled by 1.5 -> (60, 30) at (20, 30)
    assert_eq!(layout_bounds(&ctx, "cell0").unwrap(), [20., 30., 60., 30., 0.]);

    let rendered = render(&ctx).unwrap();
    assert!(!rendered["gui"].as_array().unwrap().is_empty());

    assert_eq!(ctx.borrow().nodes.materialized_count(), baseline_materialized);
    for id in watched {
        assert!(
            !ctx.borrow().nodes.is_materialized(id),
            "{id} materialized during constraint/page/table layout"
        );
    }
}
