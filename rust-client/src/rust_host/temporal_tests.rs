use super::{install, local_offset_ms};
use crate::rust_host::values;
use mlua::Lua;
use serde_json::json;

fn runtime() -> Lua {
    let lua = Lua::new();
    install(&lua).expect("DateTime and Random install");
    lua
}

#[test]
fn datetime_handles_leap_days_epoch_flooring_and_iso_format() {
    let lua = runtime();
    let (stamp, iso, year, month, day, ms): (f64, String, i64, i64, i64, i64) = lua
        .load(
            r#"
            local d = DateTime.fromUniversalTime(2024, 2, 29, 23, 59, 58, 123)
            local parts = d:ToUniversalTime()
            local preEpoch = DateTime.fromUnixTimestamp(-0.0001)
            return d.UnixTimestampMillis, d:ToIsoDate(), parts.Year, parts.Month,
                parts.Day, DateTime.fromUnixTimestampMillis(-1).UnixTimestampMillis
        "#,
        )
        .eval()
        .expect("UTC DateTime behavior");
    assert_eq!(iso, "2024-02-29T23:59:58Z");
    assert_eq!((year, month, day, ms), (2024, 2, 29, -1));
    assert!(stamp > 1_700_000_000_000.0);
    let epoch: f64 = lua
        .load("return DateTime.fromUnixTimestamp(-0.0001).UnixTimestampMillis")
        .eval()
        .expect("negative subsecond behavior");
    assert_eq!(epoch, 0.0);
    let formatted: String = lua
        .load("return DateTime.fromIsoDate('2020-02-29T03:04:05.006Z'):FormatUniversalTime('%Y-%m-%d %H:%M:%S.%L')")
        .eval()
        .expect("DateTime format");
    assert_eq!(formatted, "2020-02-29 03:04:05.006");
    let invalid: bool = lua
        .load("return DateTime.fromIsoDate('2023-02-29') == nil and not pcall(function() DateTime.fromUniversalTime(2023, 2, 29) end)")
        .eval()
        .expect("invalid calendar date");
    assert!(invalid);
}

#[test]
fn datetime_local_constructors_use_the_host_current_offset() {
    let lua = runtime();
    let (local, utc): (f64, f64) = lua
        .load(r#"
            local d = DateTime.fromLocalTime(2024, 6, 1, 12, 30, 0, 250)
            local p = d:ToLocalTime()
            assert(p.Year == 2024 and p.Month == 6 and p.Day == 1)
            assert(p.Hour == 12 and p.Minute == 30 and p.Millisecond == 250)
            return d.UnixTimestampMillis, DateTime.fromUniversalTime(2024, 6, 1, 12, 30, 0, 250).UnixTimestampMillis
        "#)
        .eval()
        .expect("local DateTime behavior");
    assert_eq!(local + local_offset_ms() as f64, utc);
}

#[test]
fn datetime_codec_round_trip_and_range_validation() {
    let lua = runtime();
    let tag = json!({"$datetime": 1_577_934_245_006i64});
    let decoded = values::from_json(&lua, &tag).expect("DateTime decode");
    assert_eq!(
        values::to_json(&lua, &decoded).expect("DateTime encode"),
        tag
    );
    assert!(values::from_json(&lua, &json!({"$datetime": 1_000_000_000_000_000i64})).is_err());
}

#[test]
fn random_clone_seed_truncation_distributions_and_shuffle_are_deterministic() {
    let lua = runtime();
    let (same_seed, clone_next, in_range, same_shuffle): (bool, bool, bool, bool) = lua
        .load(
            r#"
            local a = Random.new(123.9)
            local b = Random.new(123)
            local sameSeed = a:NextNumber() == b:NextNumber()
            local c = a:Clone()
            local cloneNext = a:NextNumber() == c:NextNumber()
            local n = a:NextInteger(9, -4)
            local inRange = n >= -4 and n <= 9
            local x, y = Random.new(7), Random.new(7)
            local ax, ay = {1,2,3,4,5,6}, {1,2,3,4,5,6}
            x:Shuffle(ax); y:Shuffle(ay)
            local sameShuffle = true
            for i=1,#ax do if ax[i] ~= ay[i] then sameShuffle = false end end
            return sameSeed, cloneNext, inRange, sameShuffle
        "#,
        )
        .eval()
        .expect("Random compatibility behavior");
    assert!(same_seed && clone_next && in_range && same_shuffle);
    let rejected: bool = lua
        .load("local r=Random.new(1); local frozen=table.freeze({1,2,3}); return not pcall(function() r:Shuffle(frozen) end)")
        .eval()
        .expect("frozen shuffle rejection");
    assert!(rejected);
}

#[test]
fn random_clone_forks_independent_midstream_state_and_next_unit_vector_is_spherical() {
    let lua = runtime();
    crate::rust_host::numeric::install(&lua).expect("Vector3 bindings");
    let ok: bool = lua
        .load(
            r#"
            local base = Random.new(20261127)
            assert(typeof(base) == "Random" and tostring(base) == "Random")
            assert(base == base)

            -- Advance internal PCG state across multiple generator methods before cloning.
            local _ = base:NextNumber()
            local _ = base:NextInteger(-500, 500)
            local _ = base:NextUnitVector()

            local fork1 = base:Clone()
            local fork2 = base:Clone()
            assert(typeof(fork1) == "Random")
            assert(not rawequal(base, fork1) and base ~= fork1 and fork1 ~= fork2)

            -- Advancing fork1 must match base step-for-step while leaving fork2 untouched!
            for step = 1, 16 do
                assert(base:NextNumber() == fork1:NextNumber(), "NextNumber diverged at " .. step)
                assert(base:NextNumber(-100.5, 250.25) == fork1:NextNumber(-100.5, 250.25))
                assert(base:NextInteger(-2147483648, 2147483647) == fork1:NextInteger(-2147483648, 2147483647))
                local u1 = base:NextUnitVector()
                local u2 = fork1:NextUnitVector()
                assert(u1 == u2, "NextUnitVector diverged at " .. step)
            end

            -- fork2 is still at the pre-loop checkpoint; cloning fork1 now forks post-loop state.
            local fresh = Random.new(20261127)
            fresh:NextNumber(); fresh:NextInteger(-500, 500); fresh:NextUnitVector()
            assert(fork2:NextNumber() == fresh:NextNumber())
            assert(fork2:NextUnitVector() == fresh:NextUnitVector())

            local arr_a, arr_b = {10, 20, 30, 40, 50, 60, 70}, {10, 20, 30, 40, 50, 60, 70}
            local fork3 = fork1:Clone()
            fork1:Shuffle(arr_a)
            fork3:Shuffle(arr_b)
            for i = 1, #arr_a do
                assert(arr_a[i] == arr_b[i])
            end
            assert(fork1:NextInteger(1, 1000000) == fork3:NextInteger(1, 1000000))

            -- NextUnitVector lies on the unit sphere across all 8 octants.
            local octants = {}
            for _ = 1, 256 do
                local v = base:NextUnitVector()
                assert(typeof(v) == "Vector3")
                local mag = math.sqrt(v.X * v.X + v.Y * v.Y + v.Z * v.Z)
                assert(math.abs(mag - 1.0) < 1e-5, "non-unit magnitude: " .. tostring(mag))
                local key = (if v.X >= 0 then 4 else 0) + (if v.Y >= 0 then 2 else 0) + (if v.Z >= 0 then 1 else 0)
                octants[key] = true
            end
            for octant = 0, 7 do
                assert(octants[octant], "missing octant " .. octant)
            end

            -- Argument & immutability validation
            assert(not pcall(function() Random.new(1, 2) end))
            assert(not pcall(function() Random.new("bad") end))
            assert(not pcall(function() Random.new(math.huge) end))
            assert(not pcall(function() base:Clone(1) end))
            assert(not pcall(function() base:NextUnitVector(1) end))
            assert(not pcall(function() base:NextNumber(1) end))
            assert(not pcall(function() base:NextInteger(1) end))
            assert(not pcall(function() base.State = 1 end))
            return true
        "#,
        )
        .eval()
        .expect("Random:Clone and NextUnitVector verification");
    assert!(ok);
}

#[test]
fn datetime_boundary_years_iso_offsets_and_overflow_guards_hold() {
    let lua = runtime();
    let ok: bool = lua
        .load(
            r#"
            local min_utc = DateTime.fromUniversalTime(1400, 1, 1, 0, 0, 0, 0)
            local max_utc = DateTime.fromUniversalTime(9999, 12, 31, 23, 59, 59, 999)
            assert(min_utc.UnixTimestampMillis == -17987443200000)
            assert(max_utc.UnixTimestampMillis == 253402300799999)
            assert(min_utc:ToIsoDate() == "1400-01-01T00:00:00Z")
            assert(max_utc:ToIsoDate() == "9999-12-31T23:59:59Z")
            assert(min_utc == DateTime.fromUnixTimestampMillis(-17987443200000))
            assert(min_utc ~= max_utc)

            -- Local boundary dates roundtrip in every host UTC offset
            local min_local = DateTime.fromLocalTime(1400, 1, 1, 0, 0, 0, 0):ToLocalTime()
            local max_local = DateTime.fromLocalTime(9999, 12, 31, 23, 59, 59, 999):ToLocalTime()
            assert(min_local.Year == 1400 and min_local.Month == 1 and min_local.Day == 1 and min_local.Hour == 0)
            assert(max_local.Year == 9999 and max_local.Month == 12 and max_local.Day == 31 and max_local.Millisecond == 999)

            -- ISO-8601 colon & compact timezone offsets and invalid hour/minute rejection
            local colon_off = DateTime.fromIsoDate("2024-03-15T10:30:00+05:30")
            local compact_off = DateTime.fromIsoDate("2024-03-15T10:30:00+0530")
            local expected_utc = DateTime.fromUniversalTime(2024, 3, 15, 5, 0, 0, 0)
            assert(colon_off == expected_utc and compact_off == expected_utc)
            assert(DateTime.fromIsoDate("2024-03-15T25:00:00Z") == nil)
            assert(DateTime.fromIsoDate("2024-03-15T10:60:00Z") == nil)
            assert(DateTime.fromIsoDate("2024-03-15T10:00:00+12:99") == nil)

            -- Extreme component values error cleanly without integer overflow panics
            assert(not pcall(function() DateTime.fromUniversalTime(2024, 1, 1, 1e12, 1e12, 1e12, 1e12) end))
            assert(not pcall(function() DateTime.fromUniversalTime(1399, 12, 31) end))
            assert(not pcall(function() DateTime.fromUniversalTime(10000, 1, 1) end))
            assert(not pcall(function() min_utc.UnixTimestampMillis = 0 end))
            return true
        "#,
        )
        .eval()
        .expect("DateTime edge cases");
    assert!(ok);
}
