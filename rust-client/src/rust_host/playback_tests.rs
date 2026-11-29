use super::*;
use std::{
    cell::Cell,
    time::{Duration, Instant},
};
use std::{cell::RefCell, rc::Rc};

fn test_world() -> WorldRef {
    let snapshot = json!({"version":1,"sequence":0,"nodes":[{"id":"part","class_name":"Part","properties":{"Transparency":0.0}}]});
    Rc::new(RefCell::new(
        world::World::from_snapshot(&snapshot, None).unwrap(),
    ))
}

fn local_tween(ctx: &WorldRef, info: TweenInfo) -> Rc<RefCell<TweenState>> {
    Rc::new(RefCell::new(TweenState {
        id: "tween-test".into(),
        target: "part".into(),
        world: ctx.clone(),
        goals: vec![("Transparency".into(), json!(1.0))],
        starts: vec![("Transparency".into(), json!(0.0))],
        info,
        elapsed: 0.,
        state: 2,
        last: 0.,
        last_error: None,
        retired: std::rc::Weak::new(),
    }))
}

fn install_test_signals(lua: &Lua, ctx: &WorldRef) {
    // Property writes emit Changed/property signals even when the test has no
    // listeners. Install the real signal hub so those engine notifications
    // don't make `step` cancel an otherwise valid tween.
    super::super::signals::install(lua, ctx).unwrap();
    // Tween Completed carries the engine PlaybackState enum item.
    super::super::enums::install(lua).unwrap();
}

fn assert_tween_state(state: &Rc<RefCell<TweenState>>, expected: i32) {
    let tween = state.borrow();
    assert_eq!(
        tween.state, expected,
        "tween state mismatch at elapsed {} (last error: {:?})",
        tween.elapsed, tween.last_error
    );
    assert!(
        tween.last_error.is_none(),
        "tween failed at elapsed {}: {:?}",
        tween.elapsed,
        tween.last_error
    );
}

#[test]
fn ease_modes_hit_endpoints_and_midpoints() {
    for style in 0..=10 {
        assert_eq!(ease(style, 0, 0.), 0.);
        assert_eq!(ease(style, 1, 1.), 1.);
        assert!(ease(style, 2, 0.5).is_finite());
    }
    assert_eq!(ease(0, 0, 0.25), 0.25);
    assert_eq!(ease(3, 0, 0.5), 0.25);
    assert_eq!(ease(3, 1, 0.5), 0.75);
}

#[test]
fn deterministic_step_interpolates_then_completes() {
    let lua = Lua::new();
    let ctx = test_world();
    install_test_signals(&lua, &ctx);
    let state = local_tween(
        &ctx,
        TweenInfo {
            time: 2.,
            style: 0,
            direction: 0,
            repeats: 0,
            reverses: false,
            delay: 0.,
        },
    );
    ensure_store(&lua).tweens.push(state.clone());
    step(&lua, &ctx, 0.5).unwrap();
    assert_eq!(
        world::get_property(&ctx, "part", "Transparency").unwrap(),
        json!(0.25)
    );
    step(&lua, &ctx, 1.5).unwrap();
    assert_eq!(
        world::get_property(&ctx, "part", "Transparency").unwrap(),
        json!(1.0)
    );
    assert_tween_state(&state, 4);
}

#[test]
fn delay_and_pause_do_not_consume_tween_time() {
    let lua = Lua::new();
    let ctx = test_world();
    install_test_signals(&lua, &ctx);
    let state = local_tween(
        &ctx,
        TweenInfo {
            time: 1.,
            style: 0,
            direction: 0,
            repeats: 0,
            reverses: false,
            delay: 0.5,
        },
    );
    state.borrow_mut().state = 1;
    ensure_store(&lua).tweens.push(state.clone());
    step(&lua, &ctx, 0.25).unwrap();
    assert_eq!(
        world::get_property(&ctx, "part", "Transparency").unwrap(),
        json!(0.0)
    );
    step(&lua, &ctx, 0.5).unwrap();
    assert_eq!(
        world::get_property(&ctx, "part", "Transparency").unwrap(),
        json!(0.25)
    );
    state.borrow_mut().state = 3;
    step(&lua, &ctx, 1.).unwrap();
    assert_eq!(
        world::get_property(&ctx, "part", "Transparency").unwrap(),
        json!(0.25)
    );
}

#[test]
fn reverse_repeat_returns_to_start_on_final_cycle() {
    let lua = Lua::new();
    let ctx = test_world();
    install_test_signals(&lua, &ctx);
    let state = local_tween(
        &ctx,
        TweenInfo {
            time: 1.,
            style: 0,
            direction: 0,
            repeats: 1,
            reverses: true,
            delay: 0.,
        },
    );
    ensure_store(&lua).tweens.push(state.clone());
    step(&lua, &ctx, 1.).unwrap();
    assert_eq!(
        world::get_property(&ctx, "part", "Transparency").unwrap(),
        json!(1.)
    );
    step(&lua, &ctx, 1.).unwrap();
    assert_eq!(
        world::get_property(&ctx, "part", "Transparency").unwrap(),
        json!(0.)
    );
    assert_tween_state(&state, 2);
    step(&lua, &ctx, 2.).unwrap();
    assert_eq!(
        world::get_property(&ctx, "part", "Transparency").unwrap(),
        json!(0.)
    );
    assert_tween_state(&state, 4);
}

#[test]
fn invalid_elapsed_is_rejected() {
    let lua = Lua::new();
    let ctx = test_world();
    assert!(step(&lua, &ctx, f64::NAN).is_err());
    assert!(step(&lua, &ctx, -0.1).is_err());
}

#[test]
fn workspace_wave_metadata_yields_deterministic_local_duration() {
    let data_bytes = 16_000u32;
    let mut bytes = Vec::new();
    bytes.extend_from_slice(b"RIFF");
    bytes.extend_from_slice(&(36 + data_bytes).to_le_bytes());
    bytes.extend_from_slice(b"WAVEfmt ");
    bytes.extend_from_slice(&16u32.to_le_bytes());
    bytes.extend_from_slice(&1u16.to_le_bytes());
    bytes.extend_from_slice(&1u16.to_le_bytes());
    bytes.extend_from_slice(&8_000u32.to_le_bytes());
    bytes.extend_from_slice(&16_000u32.to_le_bytes());
    bytes.extend_from_slice(&2u16.to_le_bytes());
    bytes.extend_from_slice(&16u16.to_le_bytes());
    bytes.extend_from_slice(b"data");
    bytes.extend_from_slice(&data_bytes.to_le_bytes());
    bytes.resize(bytes.len() + data_bytes as usize, 0);
    assert_eq!(audio_duration(&bytes), Some(1.0));
    assert_eq!(audio_duration(b"RIFFbad"), None);
    let result = queue_audio_decode(bytes)
        .unwrap()
        .recv_timeout(Duration::from_secs(2))
        .unwrap();
    assert_eq!(result, Some(1.0));
}

#[cfg(target_os = "macos")]
#[test]
fn workspace_mp3_custom_asset_advances_sound_position() {
    let lua = Lua::new();
    let snapshot = json!({
        "version": 1,
        "sequence": 0,
        "services": {"Workspace": "workspace"},
        "nodes": [
            {"id": "game", "class_name": "DataModel", "name": "game"},
            {"id": "workspace", "class_name": "Workspace", "name": "Workspace", "parent": "game"}
        ]
    });
    let ctx = Rc::new(RefCell::new(
        world::World::from_snapshot(&snapshot, None).unwrap(),
    ));
    super::super::install_bindings(&lua, &ctx).unwrap();
    let bytes = include_bytes!("fixtures/test-tone.mp3");
    let writefile: mlua::Function = lua.globals().get("writefile").unwrap();
    writefile
        .call::<()>(
            ("tone.mp3", lua.create_string(bytes.as_slice()).unwrap()),
        )
        .unwrap();
    lua.load(
        "sound=Instance.new('Sound');sound.Parent=workspace;sound.SoundId=getcustomasset('tone.mp3');sound:Play()",
    )
    .exec()
    .unwrap();

    // Audio metadata is decoded on a worker thread. Pump real playback frames
    // until it reports the duration and advances the playing timeline. The
    // budget is generous because parallel test load can starve the worker.
    for _ in 0..1200 {
        step(&lua, &ctx, 0.01).unwrap();
        let (loaded, position): (bool, f64) = lua
            .load("return sound.IsLoaded,sound.TimePosition")
            .eval()
            .unwrap();
        if loaded && position > 0.0 {
            return;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    panic!("local MP3 did not load and advance after the playback budget");
}

fn animation_content_test_world(animation_id: &str, animation_content: &str) -> (Lua, WorldRef) {
    let snapshot = json!({
        "version": 1,
        "sequence": 0,
        "services": {"Workspace": "workspace"},
        "nodes": [
            {"id": "game", "class_name": "DataModel", "name": "game"},
            {"id": "workspace", "class_name": "Workspace", "name": "Workspace", "parent": "game"},
            {"id": "animation", "class_name": "Animation", "name": "IncomingAnimation", "parent": "workspace",
             "properties": {"AnimationId": animation_id, "AnimationContent": animation_content}}
        ]
    });
    let ctx = Rc::new(RefCell::new(
        world::World::from_snapshot(&snapshot, None).unwrap(),
    ));
    let lua = Lua::new();
    super::super::install_bindings(&lua, &ctx).unwrap();
    lua.load(
        "rig=Instance.new('Model',workspace);controller=Instance.new('AnimationController',rig);animator=Instance.new('Animator',controller)",
    )
    .exec()
    .unwrap();
    (lua, ctx)
}

#[test]
fn animation_load_uses_received_content_when_legacy_id_is_empty() {
    let (lua, ctx) = animation_content_test_world("", "rbxassetid://12345");
    lua.load("track=animator:LoadAnimation(workspace.IncomingAnimation)")
        .exec()
        .unwrap();
    let requests = ctx.borrow().effects["animation_requests"]
        .as_array()
        .unwrap()
        .clone();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0]["reference"], "rbxassetid://12345");
}

#[test]
fn animation_load_accepts_an_empty_reference_as_an_empty_track() {
    let (lua, ctx) = animation_content_test_world("", "");
    let reference: String = lua
        .load("return animator:LoadAnimation(workspace.IncomingAnimation).Animation.AnimationId")
        .eval()
        .unwrap();
    assert_eq!(reference, "");
    // An empty reference needs no asset request.
    assert!(ctx.borrow().effects.get("animation_requests").is_none());
}

#[test]
fn animation_response_drives_keyframe_and_marker_signals() {
    let lua = Lua::new();
    let ctx = test_world();
    let signals = Rc::new(RefCell::new(super::super::signals::SignalHub::new()));
    lua.set_app_data(signals);
    let scheduler = Rc::new(RefCell::new(super::super::scheduler::Scheduler::new()));
    super::super::scheduler::install(&lua, &scheduler).unwrap();
    let reached = Rc::new(Cell::new(false));
    let marker = reached.clone();
    let callback = lua
        .create_function(move |_, value: String| {
            if value == "left" {
                marker.set(true)
            }
            Ok(())
        })
        .unwrap();
    super::super::signals::connect_owned(
        &lua,
        &ctx,
        "track-test",
        "marker:step",
        callback,
        "test",
        false,
    )
    .unwrap();
    let reference = "rbxassetid://test";
    ensure_store(&lua)
        .animation_requested
        .insert(reference.into());
    let clip = json!({"version":1,"kind":"KeyframeSequence","length":2.0,"looped":false,"priority":null,"keyframes":[
        {"time":0.0,"name":"Keyframe","markers":[]},
        {"time":1.0,"name":"Footstep","markers":[{"name":"step","value":"left"}]}
    ]});
    complete_animation_requests(&lua, &json!([{"reference":reference,"clip":clip}])).unwrap();
    let track = Rc::new(RefCell::new(TrackState {
        id: "track-test".into(),
        world: ctx.clone(),
        animator: "humanoid".into(),
        animation: "animation".into(),
        reference: reference.into(),
        position: 0.,
        length: Some(2.),
        playing: true,
        active: true,
        looped: false,
        speed: 1.,
        weight: 1.,
        fade_from: 1.,
        target_weight: 1.,
        fade_elapsed: 0.,
        fade_duration: 0.,
        start_pending: true,
        priority: 1000,
        priority_override: false,
        loop_override: false,
    }));
    ensure_store(&lua).tracks.push(track);
    step(&lua, &ctx, 1.25).unwrap();
    super::super::scheduler::step(&lua, &scheduler, Instant::now(), Duration::from_millis(50));
    assert!(reached.get());
    assert_eq!(track_position(&lua), 1.25);
}

fn track_position(lua: &Lua) -> f64 {
    lua.app_data_ref::<Store>().unwrap().tracks[0]
        .borrow()
        .position
}

#[test]
fn tween_service_get_value_evaluates_real_curves_and_validates_inputs() {
    let snapshot = json!({
        "version": 1,
        "sequence": 0,
        "services": {"Workspace": "workspace"},
        "nodes": [
            {"id": "game", "class_name": "DataModel", "name": "game"},
            {"id": "workspace", "class_name": "Workspace", "name": "Workspace", "parent": "game"}
        ]
    });
    let ctx = Rc::new(RefCell::new(
        world::World::from_snapshot(&snapshot, None).unwrap(),
    ));
    let lua = Lua::new();
    super::super::install_bindings(&lua, &ctx).unwrap();

    lua.load(
        r#"
        local ts = game:GetService("TweenService")
        assert(ts:GetValue(0, Enum.EasingStyle.Linear, Enum.EasingDirection.In) == 0)
        assert(ts:GetValue(1, Enum.EasingStyle.Linear, Enum.EasingDirection.Out) == 1)
        assert(ts:GetValue(0.25, Enum.EasingStyle.Linear, Enum.EasingDirection.InOut) == 0.25)
        assert(ts:GetValue(0.5, Enum.EasingStyle.Quad, Enum.EasingDirection.In) == 0.25)
        assert(ts:GetValue(0.5, Enum.EasingStyle.Quad, Enum.EasingDirection.Out) == 0.75)
        assert(ts:GetValue(0.5, Enum.EasingStyle.Cubic, Enum.EasingDirection.In) == 0.125)
        assert(ts:GetValue(0.5, Enum.EasingStyle.Quart, Enum.EasingDirection.In) == 0.0625)
        assert(ts:GetValue(0.5, Enum.EasingStyle.Quint, Enum.EasingDirection.In) == 0.03125)
        -- Back In overshoots negative before rising to 1
        assert(ts:GetValue(0.25, Enum.EasingStyle.Back, Enum.EasingDirection.In) < 0)

        for _, style in ipairs(Enum.EasingStyle:GetEnumItems()) do
            for _, dir in ipairs(Enum.EasingDirection:GetEnumItems()) do
                local v0 = ts:GetValue(0, style, dir)
                local vm = ts:GetValue(0.5, style, dir)
                local v1 = ts:GetValue(1, style, dir)
                assert(v0 == 0 and v1 == 1 and vm == vm and math.abs(vm) < 10)
            end
        end

        assert(not pcall(function() ts:GetValue(0/0, Enum.EasingStyle.Linear, Enum.EasingDirection.In) end))
        assert(not pcall(function() ts:GetValue(math.huge, Enum.EasingStyle.Linear, Enum.EasingDirection.In) end))
        assert(not pcall(function() ts:GetValue("0.5", Enum.EasingStyle.Linear, Enum.EasingDirection.In) end))
        assert(not pcall(function() ts:GetValue(0.5, Enum.Material.Plastic, Enum.EasingDirection.In) end))
        assert(not pcall(function() ts:GetValue(0.5, Enum.EasingStyle.Linear, Enum.Material.Plastic) end))
        assert(not pcall(function() ts:GetValue(0.5, Enum.EasingStyle.Linear) end))
        assert(not pcall(function() ts:GetValue(0.5, Enum.EasingStyle.Linear, Enum.EasingDirection.In, 99) end))
        assert(not pcall(function() ts.GetValue(workspace, 0.5, Enum.EasingStyle.Linear, Enum.EasingDirection.In) end))
    "#,
    )
    .exec()
    .unwrap();
}

#[test]
fn sound_session_playback_advances_time_and_fires_all_lifecycle_signals() {
    let snapshot = json!({
        "version": 1,
        "sequence": 0,
        "services": {"Workspace": "workspace"},
        "nodes": [
            {"id": "game", "class_name": "DataModel", "name": "game"},
            {"id": "workspace", "class_name": "Workspace", "name": "Workspace", "parent": "game"},
            {"id": "timed_sound", "class_name": "Sound", "name": "TimedSound", "parent": "workspace",
             "properties": {"SoundId": "rbxassetid://9001", "TimeLength": 1.0, "Volume": 0.5, "PlaybackSpeed": 1.0, "Looped": true}}
        ]
    });
    let ctx = Rc::new(RefCell::new(
        world::World::from_snapshot(&snapshot, None).unwrap(),
    ));
    let lua = Lua::new();
    let sched = Rc::new(RefCell::new(super::super::scheduler::Scheduler::new()));
    super::super::scheduler::install(&lua, &sched).unwrap();
    super::super::install_bindings(&lua, &ctx).unwrap();

    // 1. Session-timed Sound created via Instance.new (unknown asset duration)
    lua.load(
        r#"
        s = Instance.new("Sound", workspace)
        s.SoundId = "rbxassetid://4242"
        assert(s.IsPlaying == false and s.Playing == false and s.IsPaused == true)
        assert(s.Volume == 0.5 and s.PlaybackSpeed == 1.0 and s.Looped == false and s.TimeLength == 0)

        -- Read-only guards and writable bounds
        assert(not pcall(function() s.IsPlaying = true end))
        assert(not pcall(function() s.IsPaused = false end))
        assert(not pcall(function() s.TimeLength = 5 end))
        assert(not pcall(function() s.IsLoaded = true end))
        assert(not pcall(function() s.Volume = -0.1 end))
        assert(not pcall(function() s.Volume = 10.1 end))
        assert(not pcall(function() s.PlaybackSpeed = -1 end))
        assert(not pcall(function() s.TimePosition = -1 end))

        s.Volume = 0.75
        s.PlaybackSpeed = 2.0
        s.TimePosition = 0.25
        assert(math.abs(s.Volume - 0.75) < 1e-6 and s.PlaybackSpeed == 2.0 and s.TimePosition == 0.25)

        events = {}
        s.Played:Connect(function(id) table.insert(events, "played:" .. id) end)
        s.Paused:Connect(function(id) table.insert(events, "paused:" .. id) end)
        s.Resumed:Connect(function(id) table.insert(events, "resumed:" .. id) end)
        s.Stopped:Connect(function(id) table.insert(events, "stopped:" .. id) end)

        s:Play()
        assert(s.IsPlaying == true and s.Playing == true and s.IsPaused == false)
        assert(s.TimePosition == 0.25)
    "#,
    )
    .exec()
    .unwrap();

    step(&lua, &ctx, 0.5).unwrap();
    assert!(super::super::scheduler::step(&lua, &sched, Instant::now(), Duration::from_millis(50))
        .errors
        .is_empty());
    lua.load(
        r#"
        -- Advanced 0.5s * 2.0x speed = +1.0s -> 1.25s
        assert(math.abs(s.TimePosition - 1.25) < 1e-6)
        s:Pause()
        assert(s.IsPlaying == false and s.Playing == false and s.IsPaused == true)
    "#,
    )
    .exec()
    .unwrap();

    // Paused sound does not advance
    step(&lua, &ctx, 1.0).unwrap();
    lua.load(
        r#"
        assert(math.abs(s.TimePosition - 1.25) < 1e-6)
        s:Resume()
        assert(s.IsPlaying == true and s.Playing == true and s.IsPaused == false)
    "#,
    )
    .exec()
    .unwrap();

    step(&lua, &ctx, 0.25).unwrap();
    lua.load(
        r#"
        assert(math.abs(s.TimePosition - 1.75) < 1e-6)
        s:Stop()
        assert(s.IsPlaying == false and s.Playing == false and s.IsPaused == true and s.TimePosition == 0)
    "#,
    )
    .exec()
    .unwrap();
    assert!(super::super::scheduler::step(&lua, &sched, Instant::now(), Duration::from_millis(50))
        .errors
        .is_empty());
    let log: String = lua.load("return table.concat(events, ',')").eval().unwrap();
    assert_eq!(
        log,
        "played:rbxassetid://4242,paused:rbxassetid://4242,resumed:rbxassetid://4242,stopped:rbxassetid://4242"
    );

    // 2. Finite-duration Sound fires DidLoop when Looped=true and Ended when Looped=false
    lua.load(
        r#"
        t = workspace.TimedSound
        assert(t.TimeLength == 1.0 and t.Looped == true)
        timed_events = {}
        t.Played:Connect(function(id) table.insert(timed_events, "played:" .. id) end)
        t.DidLoop:Connect(function(id, count) table.insert(timed_events, "loop:" .. id .. ":" .. tostring(count)) end)
        t.Ended:Connect(function(id) table.insert(timed_events, "ended:" .. id) end)
        t:Play()
    "#,
    )
    .exec()
    .unwrap();

    step(&lua, &ctx, 1.25).unwrap();
    assert!(super::super::scheduler::step(&lua, &sched, Instant::now(), Duration::from_millis(50))
        .errors
        .is_empty());
    lua.load(
        r#"
        assert(t.IsPlaying == true and math.abs(t.TimePosition - 0.25) < 1e-6)
        t.Looped = false
    "#,
    )
    .exec()
    .unwrap();

    step(&lua, &ctx, 0.8).unwrap();
    assert!(super::super::scheduler::step(&lua, &sched, Instant::now(), Duration::from_millis(50))
        .errors
        .is_empty());
    lua.load(
        r#"
        assert(t.IsPlaying == false and t.Playing == false and t.IsPaused == true and t.TimePosition == 0)
    "#,
    )
    .exec()
    .unwrap();
    let timed_log: String = lua
        .load("return table.concat(timed_events, ',')")
        .eval()
        .unwrap();
    assert_eq!(
        timed_log,
        "played:rbxassetid://9001,loop:rbxassetid://9001:1,ended:rbxassetid://9001"
    );
}

#[test]
fn tween_service_interpolates_udim_udim2_rect_number_range_vectors_color3_and_bool() {
    let snapshot = json!({
        "version": 1,
        "sequence": 0,
        "services": {"Workspace": "workspace"},
        "nodes": [
            {"id": "game", "class_name": "DataModel", "name": "game"},
            {"id": "workspace", "class_name": "Workspace", "name": "Workspace", "parent": "game"},
            {
                "id": "holder",
                "class_name": "Part",
                "name": "Holder",
                "parent": "workspace",
                "properties": {
                    "Transparency": 0.0,
                    "Anchored": false,
                    "Position": {"$vector3": [2.0, 4.0, 6.0]},
                    "Color": {"$color3": [0.2, 0.4, 0.8]},
                    "Grid2": {"$vector2int16": [0, -5]},
                    "Grid3": {"$vector3int16": [10, 0, -3]}
                }
            }
        ]
    });
    let ctx = Rc::new(RefCell::new(
        world::World::from_snapshot(&snapshot, None).unwrap(),
    ));
    let lua = Lua::new();
    let sched = Rc::new(RefCell::new(super::super::scheduler::Scheduler::new()));
    super::super::scheduler::install(&lua, &sched).unwrap();
    super::super::install_bindings(&lua, &ctx).unwrap();

    lua.load(
        r#"
        ts = game:GetService("TweenService")
        info = TweenInfo.new(1.0, Enum.EasingStyle.Linear, Enum.EasingDirection.In)

        corner = Instance.new("UICorner", workspace)
        corner.CornerRadius = UDim.new(0.1, 0)

        frame = Instance.new("Frame", workspace)
        frame.Size = UDim2.new(0.0, 10, 0.2, -5)
        frame.AnchorPoint = Vector2.new(0.0, 0.2)

        img = Instance.new("ImageLabel", workspace)
        img.SliceCenter = Rect.new(0, 10, 20, 50)

        emitter = Instance.new("ParticleEmitter", workspace)
        emitter.Lifetime = NumberRange.new(1, 4)

        holder = workspace.Holder

        t_corner = ts:Create(corner, info, { CornerRadius = UDim.new(0.9, 3) })
        t_frame = ts:Create(frame, info, {
            Size = UDim2.new(1.0, 21, 0.8, 6),
            AnchorPoint = Vector2.new(1.0, 0.8),
        })
        t_rect = ts:Create(img, info, { SliceCenter = Rect.new(10, 30, 60, 90) })
        t_range = ts:Create(emitter, info, { Lifetime = NumberRange.new(3, 10) })
        t_holder = ts:Create(holder, info, {
            Transparency = 0.8,
            Anchored = true,
            Position = Vector3.new(10, 12, 14),
            Color = Color3.new(0.6, 0.8, 0.0),
            Grid2 = Vector2int16.new(3, 5),
            Grid3 = Vector3int16.new(20, 3, 4),
        })

        t_corner:Play()
        t_frame:Play()
        t_rect:Play()
        t_range:Play()
        t_holder:Play()
    "#,
    )
    .exec()
    .unwrap();

    // Midpoint (alpha = 0.5): UDim.Offset rounds (1.5 -> 2, 15.5 -> 16, 0.5 -> 1).
    step(&lua, &ctx, 0.5).unwrap();
    lua.load(
        r#"
        assert(math.abs(corner.CornerRadius.Scale - 0.5) < 1e-6)
        assert(corner.CornerRadius.Offset == 2)

        assert(math.abs(frame.Size.X.Scale - 0.5) < 1e-6 and frame.Size.X.Offset == 16)
        assert(math.abs(frame.Size.Y.Scale - 0.5) < 1e-6 and frame.Size.Y.Offset == 1)
        assert(math.abs(frame.AnchorPoint.X - 0.5) < 1e-6 and math.abs(frame.AnchorPoint.Y - 0.5) < 1e-6)

        assert(img.SliceCenter == Rect.new(5, 20, 40, 70))
        assert(emitter.Lifetime == NumberRange.new(2, 7))

        assert(math.abs(holder.Transparency - 0.4) < 1e-6)
        assert(holder.Anchored == true)
        assert((holder.Position - Vector3.new(6, 8, 10)).Magnitude < 1e-5)
        assert(math.abs(holder.Color.R - 0.4) < 1e-6)
        assert(math.abs(holder.Color.G - 0.6) < 1e-6)
        assert(math.abs(holder.Color.B - 0.4) < 1e-6)
    "#,
    )
    .exec()
    .unwrap();
    assert_eq!(
        world::get_property(&ctx, "holder", "Grid2").unwrap(),
        json!({"$vector2int16": [2, 0]})
    );
    assert_eq!(
        world::get_property(&ctx, "holder", "Grid3").unwrap(),
        json!({"$vector3int16": [15, 2, 1]})
    );

    // Endpoint (alpha = 1.0): all tweens hit exact goals and complete.
    step(&lua, &ctx, 0.5).unwrap();
    lua.load(
        r#"
        assert(corner.CornerRadius == UDim.new(0.9, 3))
        assert(frame.Size == UDim2.new(1.0, 21, 0.8, 6))
        assert(frame.AnchorPoint == Vector2.new(1.0, 0.8))
        assert(img.SliceCenter == Rect.new(10, 30, 60, 90))
        assert(emitter.Lifetime == NumberRange.new(3, 10))
        assert(math.abs(holder.Transparency - 0.8) < 1e-9)
        assert(holder.Anchored == true)
        assert(holder.Position == Vector3.new(10, 12, 14))
        assert(holder.Color == Color3.new(0.6, 0.8, 0.0))
        assert(t_corner.PlaybackState == Enum.PlaybackState.Completed)
        assert(t_frame.PlaybackState == Enum.PlaybackState.Completed)
        assert(t_rect.PlaybackState == Enum.PlaybackState.Completed)
        assert(t_range.PlaybackState == Enum.PlaybackState.Completed)
        assert(t_holder.PlaybackState == Enum.PlaybackState.Completed)
    "#,
    )
    .exec()
    .unwrap();
    assert_eq!(
        world::get_property(&ctx, "holder", "Grid2").unwrap(),
        json!({"$vector2int16": [3, 5]})
    );
    assert_eq!(
        world::get_property(&ctx, "holder", "Grid3").unwrap(),
        json!({"$vector3int16": [20, 3, 4]})
    );

    // Overshoot safety: Back Out on collapsing NumberRange and Rect never violates min <= max.
    lua.load(
        r#"
        emitter.Lifetime = NumberRange.new(0, 10)
        img.SliceCenter = Rect.new(0, 0, 100, 100)
        back_info = TweenInfo.new(1.0, Enum.EasingStyle.Back, Enum.EasingDirection.Out)
        t_back_range = ts:Create(emitter, back_info, { Lifetime = NumberRange.new(5, 5) })
        t_back_rect = ts:Create(img, back_info, { SliceCenter = Rect.new(50, 50, 50, 50) })
        t_back_range:Play()
        t_back_rect:Play()
    "#,
    )
    .exec()
    .unwrap();
    for _ in 0..8 {
        step(&lua, &ctx, 0.125).unwrap();
        lua.load(
            "assert(emitter.Lifetime.Min <= emitter.Lifetime.Max and img.SliceCenter.Width >= 0)",
        )
        .exec()
        .unwrap();
    }
    lua.load(
        r#"
        assert(t_back_range.PlaybackState == Enum.PlaybackState.Completed)
        assert(t_back_rect.PlaybackState == Enum.PlaybackState.Completed)
        assert(emitter.Lifetime == NumberRange.new(5, 5))
        assert(img.SliceCenter == Rect.new(50, 50, 50, 50))
    "#,
    )
    .exec()
    .unwrap();
}

#[test]
fn tween_service_cframe_slerps_shortest_path_and_near_parallel_orthonormal_rotations() {
    let snapshot = json!({
        "version": 1,
        "sequence": 0,
        "services": {"Workspace": "workspace"},
        "nodes": [
            {"id": "game", "class_name": "DataModel", "name": "game"},
            {"id": "workspace", "class_name": "Workspace", "name": "Workspace", "parent": "game"},
            {
                "id": "part_a",
                "class_name": "Part",
                "name": "PartA",
                "parent": "workspace",
                "properties": {
                    "CFrame": {"$cframe": {"position": [0.0, 2.0, 4.0], "rotation": [1.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 1.0]}}
                }
            },
            {
                "id": "part_b",
                "class_name": "Part",
                "name": "PartB",
                "parent": "workspace",
                "properties": {
                    "CFrame": {"$cframe": {"position": [0.0, 0.0, 0.0], "rotation": [1.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 1.0]}}
                }
            },
            {
                "id": "part_c",
                "class_name": "Part",
                "name": "PartC",
                "parent": "workspace",
                "properties": {
                    "CFrame": {"$cframe": {"position": [1.0, 2.0, 3.0], "rotation": [1.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 1.0]}}
                }
            }
        ]
    });
    let ctx = Rc::new(RefCell::new(
        world::World::from_snapshot(&snapshot, None).unwrap(),
    ));
    let lua = Lua::new();
    super::super::install_bindings(&lua, &ctx).unwrap();

    lua.load(
        r#"
        local ts = game:GetService("TweenService")
        local info = TweenInfo.new(1.0, Enum.EasingStyle.Linear, Enum.EasingDirection.In)

        -- 1. Standard 90-degree Y rotation + translation
        goal_a = CFrame.new(10, 6, -4) * CFrame.Angles(0, math.pi / 2, 0)
        tween_a = ts:Create(workspace.PartA, info, { CFrame = goal_a })
        tween_a:Play()

        -- 2. Negative-dot quaternion representation of -90 deg Y (3*pi/2 yaw has cos(3*pi/4) < 0):
        -- shortest-path SLERP must rotate through -45 deg at alpha=0.5, NOT +135 deg!
        goal_b = CFrame.Angles(0, 3 * math.pi / 2, 0)
        tween_b = ts:Create(workspace.PartB, info, { CFrame = goal_b })
        tween_b:Play()

        -- 3. Near-parallel tiny rotation (1e-10 rad) linear fallback + orthonormalization
        goal_c = CFrame.new(5, 6, 7) * CFrame.fromAxisAngle(Vector3.new(0, 1, 0), 1e-10)
        tween_c = ts:Create(workspace.PartC, info, { CFrame = goal_c })
        tween_c:Play()
    "#,
    )
    .exec()
    .unwrap();

    step(&lua, &ctx, 0.5).unwrap();
    lua.load(
        r#"
        local expected_mid_a = CFrame.new(5, 4, 0) * CFrame.Angles(0, math.pi / 4, 0)
        assert(workspace.PartA.CFrame:FuzzyEq(expected_mid_a, 1e-5))

        local expected_mid_b = CFrame.Angles(0, -math.pi / 4, 0)
        assert(workspace.PartB.CFrame:FuzzyEq(expected_mid_b, 1e-5))

        local cf_c = workspace.PartC.CFrame
        assert((cf_c.Position - Vector3.new(3, 4, 5)).Magnitude < 1e-5)
        local rx, ry, rz = cf_c.RightVector, cf_c.UpVector, cf_c.ZVector
        assert(math.abs(rx.Magnitude - 1) < 1e-6)
        assert(math.abs(ry.Magnitude - 1) < 1e-6)
        assert(math.abs(rz.Magnitude - 1) < 1e-6)
        assert(math.abs(rx:Dot(ry)) < 1e-6 and math.abs(ry:Dot(rz)) < 1e-6 and math.abs(rx:Dot(rz)) < 1e-6)
    "#,
    )
    .exec()
    .unwrap();

    step(&lua, &ctx, 0.5).unwrap();
    lua.load(
        r#"
        assert(workspace.PartA.CFrame:FuzzyEq(goal_a, 1e-5))
        assert(workspace.PartB.CFrame:FuzzyEq(goal_b, 1e-5))
        assert(workspace.PartC.CFrame:FuzzyEq(goal_c, 1e-5))
        assert(tween_a.PlaybackState == Enum.PlaybackState.Completed)
        assert(tween_b.PlaybackState == Enum.PlaybackState.Completed)
        assert(tween_c.PlaybackState == Enum.PlaybackState.Completed)
    "#,
    )
    .exec()
    .unwrap();
}

#[test]
fn tween_lifecycle_play_pause_cancel_conflict_and_completed_signal_states() {
    let snapshot = json!({
        "version": 1,
        "sequence": 0,
        "services": {"Workspace": "workspace"},
        "nodes": [
            {"id": "game", "class_name": "DataModel", "name": "game"},
            {"id": "workspace", "class_name": "Workspace", "name": "Workspace", "parent": "game"},
            {"id": "part", "class_name": "Part", "name": "Part", "parent": "workspace", "properties": {"Transparency": 0.0}}
        ]
    });
    let ctx = Rc::new(RefCell::new(
        world::World::from_snapshot(&snapshot, None).unwrap(),
    ));
    let lua = Lua::new();
    let sched = Rc::new(RefCell::new(super::super::scheduler::Scheduler::new()));
    super::super::scheduler::install(&lua, &sched).unwrap();
    super::super::install_bindings(&lua, &ctx).unwrap();

    lua.load(
        r#"
        ts = game:GetService("TweenService")
        info = TweenInfo.new(1.0, Enum.EasingStyle.Linear, Enum.EasingDirection.In)
        states = {}

        t1 = ts:Create(workspace.Part, info, { Transparency = 1.0 })
        assert(t1.PlaybackState == Enum.PlaybackState.Begin)
        t1.Completed:Connect(function(st)
            table.insert(states, "t1:" .. st.Name)
        end)

        t1:Play()
        assert(t1.PlaybackState == Enum.PlaybackState.Playing)
    "#,
    )
    .exec()
    .unwrap();

    // Advance halfway, Pause, ensure paused time does not advance, then Resume via Play and Complete.
    step(&lua, &ctx, 0.5).unwrap();
    lua.load(
        r#"
        assert(math.abs(workspace.Part.Transparency - 0.5) < 1e-6)
        t1:Pause()
        assert(t1.PlaybackState == Enum.PlaybackState.Paused)
    "#,
    )
    .exec()
    .unwrap();
    step(&lua, &ctx, 1.0).unwrap();
    lua.load(
        r#"
        assert(math.abs(workspace.Part.Transparency - 0.5) < 1e-6)
        t1:Play()
        assert(t1.PlaybackState == Enum.PlaybackState.Playing)
    "#,
    )
    .exec()
    .unwrap();
    step(&lua, &ctx, 0.5).unwrap();
    assert!(super::super::scheduler::step(&lua, &sched, Instant::now(), Duration::from_millis(50))
        .errors
        .is_empty());
    lua.load(
        r#"
        assert(math.abs(workspace.Part.Transparency - 1.0) < 1e-6)
        assert(t1.PlaybackState == Enum.PlaybackState.Completed)

        -- Re-playing the same Tween handle after Completed restarts from current property value!
        workspace.Part.Transparency = 0.0
        t1:Play()
        assert(t1.PlaybackState == Enum.PlaybackState.Playing)
    "#,
    )
    .exec()
    .unwrap();

    // Explicit Cancel midway preserves current interpolated value and emits PlaybackState.Cancelled.
    step(&lua, &ctx, 0.25).unwrap();
    lua.load(
        r#"
        assert(math.abs(workspace.Part.Transparency - 0.25) < 1e-6)
        t1:Cancel()
        assert(t1.PlaybackState == Enum.PlaybackState.Cancelled)
    "#,
    )
    .exec()
    .unwrap();
    step(&lua, &ctx, 1.0).unwrap();
    assert!(super::super::scheduler::step(&lua, &sched, Instant::now(), Duration::from_millis(50))
        .errors
        .is_empty());
    lua.load(
        r#"
        assert(math.abs(workspace.Part.Transparency - 0.25) < 1e-6)

        -- Conflicting tween on same property cancels active t1 automatically!
        t1:Play()
        t2 = ts:Create(workspace.Part, info, { Transparency = 0.75 })
        t2.Completed:Connect(function(st)
            table.insert(states, "t2:" .. st.Name)
        end)
        t2:Play()
        assert(t1.PlaybackState == Enum.PlaybackState.Cancelled)
        assert(t2.PlaybackState == Enum.PlaybackState.Playing)
    "#,
    )
    .exec()
    .unwrap();
    step(&lua, &ctx, 1.0).unwrap();
    assert!(super::super::scheduler::step(&lua, &sched, Instant::now(), Duration::from_millis(50))
        .errors
        .is_empty());

    let log: String = lua.load("return table.concat(states, ',')").eval().unwrap();
    assert_eq!(
        log,
        "t1:Completed,t1:Cancelled,t1:Cancelled,t2:Completed"
    );
}

#[test]
fn playback_keeps_projected_stubs_lazy_and_reclaims_completed_tweens_and_destroyed_sounds() {
    use crate::{engine_world_projection::ProjectionContext, engine_world_view::SharedWorldView};
    use rove_client_core::{schema::Schema, world::WorldStore};

    let mut nodes = vec![
        json!({"id": "game", "class_name": "DataModel", "name": "game"}),
        json!({"id": "workspace", "class_name": "Workspace", "name": "Workspace", "parent": "game"}),
        json!({"id": "tween_service", "class_name": "TweenService", "name": "TweenService", "parent": "game"}),
        json!({"id": "rig_outer", "class_name": "Model", "name": "Outer", "parent": "workspace"}),
        json!({"id": "rig_inner", "class_name": "Model", "name": "Inner", "parent": "rig_outer"}),
        json!({"id": "rig_ctrl", "class_name": "AnimationController", "name": "Controller", "parent": "rig_inner"}),
        json!({"id": "rig_anim", "class_name": "Animator", "name": "Animator", "parent": "rig_ctrl"}),
        json!({"id": "anim_asset", "class_name": "Animation", "name": "Idle", "parent": "workspace", "properties": {"AnimationId": ""}}),
        json!({"id": "part", "class_name": "Part", "name": "Part", "parent": "workspace", "properties": {"Transparency": 0.0}}),
    ];
    for i in 0..600 {
        nodes.push(json!({
            "id": format!("bg_sound_{i}"),
            "class_name": "Sound",
            "name": format!("BgSound{i}"),
            "parent": "workspace",
            "properties": {"SoundId": "rbxassetid://100", "Playing": false, "Volume": 0.5}
        }));
    }
    let snapshot = json!({
        "version": 1,
        "sequence": 0,
        "services": {"Workspace": "workspace", "TweenService": "tween_service"},
        "nodes": nodes
    });
    let store = WorldStore::from_snapshot(&snapshot).unwrap();
    let schema = Schema {
        version: 3,
        flags: 0,
        enums: vec![],
        classes: vec![],
        properties: vec![],
        events: vec![],
        strings: vec![],
        names: vec![],
        lr_types: vec![],
        parent_property_id: 0,
        decoded_bytes: 0,
    };
    let view = SharedWorldView::projected(
        store.view(),
        ProjectionContext::new(&schema, HashMap::new()).unwrap(),
    );
    let ctx = Rc::new(RefCell::new(
        world::World::from_snapshot(
            &json!({"version": 1, "sequence": 0, "services": {"Workspace": "workspace", "TweenService": "tween_service"}, "nodes": []}),
            Some(&view),
        )
        .unwrap(),
    ));
    let lua = Lua::new();
    let sched = Rc::new(RefCell::new(super::super::scheduler::Scheduler::new()));
    super::super::scheduler::install(&lua, &sched).unwrap();
    super::super::install_bindings(&lua, &ctx).unwrap();

    // 1. TweenService:GetValue and Animator hierarchy validation must not materialize stubs.
    assert!(ctx.borrow().nodes.peek("tween_service").is_none());
    assert!(ctx.borrow().nodes.peek("rig_outer").is_none());
    assert!(ctx.borrow().nodes.peek("rig_inner").is_none());
    assert!(ctx.borrow().nodes.peek("rig_ctrl").is_none());
    assert!(ctx.borrow().nodes.peek("rig_anim").is_none());

    lua.load(
        r#"
        local ts = game:GetService("TweenService")
        assert(ts:GetValue(0.5, Enum.EasingStyle.Quad, Enum.EasingDirection.In) == 0.25)
        local animator = workspace.Outer.Inner.Controller.Animator
        local track = animator:LoadAnimation(workspace.Idle)
        assert(track.IsPlaying == false)
    "#,
    )
    .exec()
    .unwrap();

    assert!(
        ctx.borrow().nodes.peek("tween_service").is_none(),
        "TweenService stub should stay unmaterialized"
    );
    assert!(
        ctx.borrow().nodes.peek("rig_outer").is_none()
            && ctx.borrow().nodes.peek("rig_inner").is_none()
            && ctx.borrow().nodes.peek("rig_ctrl").is_none()
            && ctx.borrow().nodes.peek("rig_anim").is_none(),
        "Animator hierarchy walk should not materialize ancestor stubs"
    );

    // 2. Inspecting 600 untouched Sounds does not allocate SoundState entries or hit the 512 limit.
    lua.load(
        r#"
        for i = 0, 599 do
            local s = workspace["BgSound" .. i]
            assert(s.IsPlaying == false and s.IsPaused == true and s.Volume == 0.5)
        end
    "#,
    )
    .exec()
    .unwrap();
    assert_eq!(lua.app_data_ref::<Store>().unwrap().sounds.len(), 0);

    // 3. Creating & completing 400 tweens (> TWEEN_LIMIT=256) with Completed listeners reclaims
    // both Store::tweens capacity and SignalHub connection records.
    let baseline_connections = super::super::signals::diagnostics(&lua)
        .unwrap()
        .active_connections;
    for batch in 0..4 {
        lua.load(&format!(
            r#"
            do
                local ts = game:GetService("TweenService")
                local info = TweenInfo.new(0.05, Enum.EasingStyle.Linear, Enum.EasingDirection.In)
                for i = 1, 100 do
                    local tw = ts:Create(workspace.Part, info, {{ Transparency = {} }})
                    tw.Completed:Connect(function() end)
                    tw:Play()
                end
            end
        "#,
            (batch + 1) as f64 * 0.2
        ))
        .exec()
        .unwrap();
        // Conflicting tweens on the same property auto-cancel earlier ones; final one completes on step.
        step(&lua, &ctx, 0.1).unwrap();
        let _ = super::super::scheduler::step(&lua, &sched, Instant::now(), Duration::from_millis(50));
        lua.gc_collect().unwrap();
        step(&lua, &ctx, 0.1).unwrap();
    }
    {
        let st = lua.app_data_ref::<Store>().unwrap();
        assert_eq!(st.tweens.len(), 0);
        assert!(st.tweens.capacity() <= 8, "tweens capacity did not shrink: {}", st.tweens.capacity());
    }
    assert_eq!(
        super::super::signals::diagnostics(&lua)
            .unwrap()
            .active_connections,
        baseline_connections
    );

    // 4. Playing, stopping, and destroying 600 temporary Sounds (> 512 limit) reclaims Store::sounds.
    for _ in 0..3 {
        lua.load(
            r#"
            do
                local batch = {}
                for i = 1, 200 do
                    local s = Instance.new("Sound", workspace)
                    s.SoundId = "rbxassetid://777"
                    s:Play()
                    batch[i] = s
                end
                for i = 1, 200 do
                    batch[i]:Stop()
                    batch[i]:Destroy()
                end
            end
        "#,
        )
        .exec()
        .unwrap();
        step(&lua, &ctx, 0.05).unwrap();
        let _ = super::super::scheduler::step(&lua, &sched, Instant::now(), Duration::from_millis(50));
    }
    {
        let st = lua.app_data_ref::<Store>().unwrap();
        assert_eq!(st.sounds.len(), 0);
        assert!(st.sounds.capacity() <= 8, "sounds capacity did not shrink: {}", st.sounds.capacity());
    }
}

// Roblox's RbxCharacterSounds keeps writing to sounds after the character
// that owned them was destroyed. Roblox allows it (only Parent is locked) and
// the sound stays silent; Rove used to throw "Sound is destroyed" here.
#[test]
fn destroyed_sound_accepts_property_writes_and_stays_silent() {
    let snapshot = json!({
        "version": 1,
        "sequence": 0,
        "services": {"Workspace": "workspace"},
        "nodes": [
            {"id": "game", "class_name": "DataModel", "name": "game"},
            {"id": "workspace", "class_name": "Workspace", "name": "Workspace", "parent": "game"}
        ]
    });
    let ctx = Rc::new(RefCell::new(
        world::World::from_snapshot(&snapshot, None).unwrap(),
    ));
    let lua = Lua::new();
    let sched = Rc::new(RefCell::new(super::super::scheduler::Scheduler::new()));
    super::super::scheduler::install(&lua, &sched).unwrap();
    super::super::install_bindings(&lua, &ctx).unwrap();
    lua.load(
        r#"
        local s = Instance.new("Sound", workspace)
        s.SoundId = "rbxassetid://4242"
        s:Destroy()

        s.Playing = true
        s.Volume = 0.3
        s.PlaybackSpeed = 1.5
        s.TimePosition = 0.5
        s.Looped = true
        s.SoundId = "rbxassetid://777"
        s:Play()
        s:Resume()
        s:Pause()
        s:Stop()

        assert(math.abs(s.Volume - 0.3) < 1e-6, "Volume kept")
        assert(s.PlaybackSpeed == 1.5, "PlaybackSpeed kept")
        assert(s.Looped == true, "Looped kept")
        assert(s.SoundId == "rbxassetid://777", "SoundId kept")
        assert(s.IsPlaying == false, "a destroyed sound never plays")
        assert(not pcall(function() s.Parent = workspace end), "Parent stays locked")
        assert(not pcall(function() s.Volume = 11 end), "bounds still apply")
    "#,
    )
    .exec()
    .unwrap();
}
