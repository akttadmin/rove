use super::errors;
use mlua::{Lua, MultiValue, Value};

#[test]
fn protected_calls_convert_native_callback_errors_to_strings() {
    let lua = Lua::new();
    lua.globals()
        .set(
            "native_failure",
            lua.create_function(|_, ()| -> mlua::Result<()> {
                Err(mlua::Error::RuntimeError("native callback failed".into()))
            })
            .unwrap(),
        )
        .unwrap();
    let raw: MultiValue = lua.load("return pcall(native_failure)").eval().unwrap();
    assert_eq!(raw.front(), Some(&Value::Boolean(false)));
    let Some(Value::Error(error)) = raw.get(1) else {
        panic!("Rust callback failure was not returned as mlua::Value::Error: {raw:?}");
    };
    assert!(error.to_string().contains("native callback failed"));
    errors::install(&lua).unwrap();
    lua.load(
        r#"
        local ok, message = pcall(native_failure)
        assert(not ok and type(message) == "string",
            "native pcall error type=" .. type(message) .. "; value=" .. tostring(message))
        assert(string.find(message, "native callback failed", 1, true))

        local observed
        local xok, xmessage = xpcall(native_failure, function(err)
            observed = err
            return err
        end)
        assert(not xok and type(observed) == "string" and type(xmessage) == "string",
            "native xpcall error types=" .. type(observed) .. "/" .. type(xmessage) ..
            "; values=" .. tostring(observed) .. "/" .. tostring(xmessage))
        assert(string.find(observed, "native callback failed", 1, true))
        "#,
    )
    .exec()
    .unwrap();
}

#[test]
fn protected_calls_preserve_user_error_values_and_return_tuples() {
    let lua = Lua::new();
    errors::install(&lua).unwrap();
    lua.load(
        r#"
        local payload = {marker = "authored"}
        local ok, err = pcall(function() error(payload) end)
        assert(not ok and rawequal(err, payload))

        local observed
        local xok, xerr = xpcall(function() error(payload) end, function(err)
            observed = err
            return err
        end)
        assert(not xok and rawequal(observed, payload) and rawequal(xerr, payload))

        local result = table.pack(pcall(function() return "first", nil, "third" end))
        assert(result.n == 4 and result[1] and result[2] == "first")
        assert(result[3] == nil and result[4] == "third")
        "#,
    )
    .exec()
    .unwrap();
}

#[test]
fn protected_calls_validate_arity_handler_types_yields_and_stay_unmarked() {
    let lua = Lua::new();
    super::closures::install(&lua).unwrap();
    lua.globals()
        .set(
            "native_failure",
            lua.create_function(|_, ()| -> mlua::Result<()> {
                Err(mlua::Error::RuntimeError("handler native boom".into()))
            })
            .unwrap(),
        )
        .unwrap();
    errors::install(&lua).unwrap();
    // Second install must be a no-op (no double wrapping).
    let first_pcall: mlua::Function = lua.globals().get("pcall").unwrap();
    errors::install(&lua).unwrap();
    let second_pcall: mlua::Function = lua.globals().get("pcall").unwrap();
    assert_eq!(first_pcall, second_pcall);

    lua.load(
        r#"
        -- Engine globals pcall and xpcall must remain unmarked!
        assert(not isexecutorclosure(pcall))
        assert(not isexecutorclosure(xpcall))

        -- 0-arg pcall() and missing/non-function xpcall handler must raise errors BEFORE running callback
        assert(not pcall(pcall))
        local ok_nil, nil_err = pcall(nil)
        assert(not ok_nil and type(nil_err) == "string")

        local ran_callback = false
        assert(not pcall(xpcall))
        assert(not pcall(xpcall, function() ran_callback = true; return 1 end))
        assert(not pcall(xpcall, function() ran_callback = true; return 1 end, 123))
        assert(not pcall(xpcall, function() ran_callback = true; error("x") end, "not_fn"))
        assert(not ran_callback, "xpcall ran callback despite invalid handler")

        -- Forwarding trailing nil arguments and native failure inside xpcall error handler
        local xok, a, b, c = xpcall(function(x, y, z)
            return x, y, z
        end, debug.traceback, "head", nil, "tail")
        assert(xok and a == "head" and b == nil and c == "tail")

        local h_ok, h_err = xpcall(function() error("initial") end, native_failure)
        assert(not h_ok and type(h_err) == "string")

        -- Coroutine yield across both pcall and xpcall
        local co = coroutine.create(function()
            local pok, pv = pcall(function(v)
                return coroutine.yield(v + 1) + 10
            end, 4)
            local xok2, xv = xpcall(function(v)
                return coroutine.yield(v * 2) + 100
            end, debug.traceback, pv)
            return pok and xok2, xv
        end)
        local r1, y1 = coroutine.resume(co)
        assert(r1 and y1 == 5)
        local r2, y2 = coroutine.resume(co, 20)
        assert(r2 and y2 == 60)
        local r3, both_ok, final_v = coroutine.resume(co, 7)
        assert(r3 and both_ok and final_v == 107)

        -- Immune to global `table` tampering
        local saved_table = table
        _G.table = nil
        table = nil
        local tok, tv = pcall(function() return 99 end)
        table = saved_table
        assert(tok and tv == 99)
        "#,
    )
    .exec()
    .unwrap();
}
