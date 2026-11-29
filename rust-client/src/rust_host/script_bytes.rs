//! Script bytes from this VM's admitted catalog or locally authored source.
//! No historical session payloads or placeholder bytecode are used.
use super::{lifecycle, world::WorldRef};
use mlua::{chunk::Compiler, Lua, Value};
use serde_json::Value as Json;
use sha2::{Digest, Sha256, Sha384};
use std::rc::Rc;

const MAX_BYTES: usize = crate::bytecode_format::MAX_BYTES;
/// `dumpstring` compiles authored text on the calling thread; keep it bounded.
const MAX_DUMPSTRING: usize = 128 * 1024;

fn error(text: &str) -> mlua::Error {
    mlua::Error::RuntimeError(text.into())
}

fn decode(item: &Json, field: &str, digest: &str) -> mlua::Result<Vec<u8>> {
    let hex = item[field].as_str().ok_or_else(|| error("script bytecode is unavailable"))?;
    if hex.is_empty() || hex.len() % 2 != 0 || hex.len() > MAX_BYTES * 2 {
        return Err(error("invalid script bytecode size"));
    }
    let bytes = hex.as_bytes().chunks_exact(2).map(|p| {
        let a = (p[0] as char).to_digit(16).ok_or_else(|| error("invalid script bytecode encoding"))?;
        let b = (p[1] as char).to_digit(16).ok_or_else(|| error("invalid script bytecode encoding"))?;
        Ok((a * 16 + b) as u8)
    }).collect::<mlua::Result<Vec<_>>>()?;
    if let Some(expected) = item.get(digest) {
        if expected.as_str() != Some(format!("{:x}", Sha256::digest(&bytes)).as_str()) {
            return Err(error("script bytecode digest mismatch"));
        }
    }
    Ok(bytes)
}

fn item_bytes(item: &Json, normalized: bool) -> mlua::Result<Vec<u8>> {
    // Pinned builtins retain the compiler/version represented by their catalog.
    if item.get("bytecode_provenance").is_some() {
        return decode(item, "bytecode_hex", "bytecode_sha256");
    }
    if let Some(source) = item["source"].as_str() {
        if source.len() > MAX_BYTES { return Err(error("script source exceeds limit")); }
        // Received Source is often raw bytecode, not text.
        if super::lifecycle::looks_like_bytecode(source.as_bytes()) {
            return Ok(source.as_bytes().to_vec());
        }
        return Compiler::new().set_debug_level(2).compile(source.as_bytes());
    }
    if !normalized && item.get("original_bytecode_hex").is_some() {
        return decode(item, "original_bytecode_hex", "original_sha256");
    }
    decode(item, "bytecode_hex", "normalized_sha256")
}

pub(super) fn bytes(lua: &Lua, ctx: &WorldRef, value: Value, normalized: bool) -> mlua::Result<Vec<u8>> {
    let item = lifecycle::script_code(lua, ctx, value)?;
    super::integrity::check_load_thread(lua)?;
    item_bytes(&item, normalized)
}

fn script_bytecode_value(lua: &Lua, ctx: &WorldRef, value: Value) -> mlua::Result<Value> {
    let code = match bytes(lua, ctx, value, true) {
        Err(mlua::Error::RuntimeError(message)) if message == "code_unavailable" => {
            return Ok(Value::Nil);
        }
        result => result?,
    };
    Ok(Value::String(lua.create_string(code)?))
}

pub(super) fn install(lua: &Lua, ctx: &WorldRef) -> mlua::Result<()> {
    let weak = Rc::downgrade(ctx);
    let get_bytecode = lua.create_function(move |lua, value: Value| {
        let ctx = weak.upgrade().ok_or_else(|| error("world has been released"))?;
        // `getscriptbytecode` exposes the admitted, VM-ready form.
        script_bytecode_value(lua, &ctx, value)
    })?;
    super::closures::mark_executor_closure(lua, &get_bytecode)?;
    lua.globals().set("getscriptbytecode", get_bytecode)?;

    let weak = Rc::downgrade(ctx);
    let get_hash = lua.create_function(move |lua, value: Value| {
        let ctx = weak.upgrade().ok_or_else(|| error("world has been released"))?;
        // The hash API intentionally uses the untouched session payload.
        let code = bytes(lua, &ctx, value, false)?;
        let string = lua.create_string(format!("{:x}", Sha384::digest(&code)))?;
        Ok(Value::String(string))
    })?;
    super::closures::mark_executor_closure(lua, &get_hash)?;
    lua.globals().set("getscripthash", get_hash)?;

    let weak = Rc::downgrade(ctx);
    let dump = lua.create_function(move |lua, target: Value| match target {
        Value::String(source) => {
            super::integrity::check_load_thread(lua)?;
            let raw = source.as_bytes();
            if raw.len() > MAX_DUMPSTRING {
                return Err(error("dumpstring source exceeds 128 KiB"));
            }
            let bytecode = Compiler::new()
                .set_debug_level(2)
                .compile(&*raw)
                .map_err(|err| error(&format!("dumpstring failed to compile Luau source: {err}")))?;
            Ok(Value::String(lua.create_string(bytecode)?))
        }
        value @ Value::UserData(_) => {
            let ctx = weak.upgrade().ok_or_else(|| error("world has been released"))?;
            script_bytecode_value(lua, &ctx, value)
        }
        _ => Err(error("dumpstring expects a Luau string or script Instance")),
    })?;
    super::closures::mark_executor_closure(lua, &dump)?;
    lua.globals().set("dumpstring", dump)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;
    use serde_json::json;

    #[test]
    fn admitted_bytecode_selection_preserves_original_and_checks_digest() {
        // This catalog entry is a local fixture representing an entry that
        // has already passed admission. Its normalized payload is executable
        // bytecode produced by the official Luau compiler; the original field
        // remains a separate, deliberately different transport payload.
        let normalized = Compiler::new().set_debug_level(2).compile(b"return 42").unwrap();
        let original = [0x52, 0x53, 0x42, 0x31, 0x00, 0xfe];
        let mut item = json!({
            "bytecode_hex": normalized.iter().map(|b| format!("{b:02x}")).collect::<String>(),
            "original_bytecode_hex": original.iter().map(|b| format!("{b:02x}")).collect::<String>(),
            "signature_verified": true,
            "normalized_sha256": format!("{:x}", Sha256::digest(&normalized)),
            "original_sha256": format!("{:x}", Sha256::digest(original)),
        });
        assert_eq!(item_bytes(&item, false).unwrap(), original);
        let admitted = item_bytes(&item, true).unwrap();
        assert_eq!(admitted, normalized);

        // Validate the selected normalized bytes with the official VM using
        // only this test-owned constant return chunk.
        let lua = Lua::new();
        assert_eq!(lua.load(&admitted).set_mode(mlua::chunk::ChunkMode::Binary).eval::<i64>().unwrap(), 42);
        assert_ne!(Sha384::digest(&item_bytes(&item, false).unwrap()), Sha384::digest(&admitted));

        item["original_sha256"] = json!("wrong");
        assert!(item_bytes(&item, false).is_err());
        item["original_sha256"] = json!(format!("{:x}", Sha256::digest(original)));
        item["normalized_sha256"] = json!("wrong");
        assert!(item_bytes(&item, true).is_err());
        assert!(item_bytes(&json!({"reason":"code_unavailable"}),false).is_err());
    }

    fn pack_rsb1_uncompressed(body: &[u8]) -> Vec<u8> {
        let mut raw = b"RSB1\0\0\0\0".to_vec();
        raw.extend_from_slice(body);
        let key = crate::login::ticket_hash(&raw, 42).to_le_bytes();
        raw.iter()
            .enumerate()
            .map(|(i, b)| b ^ key[i % 4].wrapping_add((i.wrapping_mul(41)) as u8))
            .collect()
    }

    #[test]
    fn authored_script_bytes_execute_and_hash_tracks_source_without_admitting_server_source() {
        let lua = Lua::new();
        let ctx = Rc::new(RefCell::new(super::super::world::World::from_snapshot(&json!({
            "version":1,"sequence":0,"nodes":[
                {"id":"game","class_name":"DataModel","name":"game"},
                {"id":"remote","class_name":"LocalScript","name":"Unavailable","parent":"game",
                 "server_owned":true,"properties":{"Source":"return 'not admitted'"}}
            ]}),None).unwrap()));
        super::super::install_bindings(&lua,&ctx).unwrap();
        let code: mlua::LuaString = lua.load(r#"
            assert(isexecutorclosure(getscriptbytecode))
            assert(isexecutorclosure(getscripthash))
            assert(isexecutorclosure(dumpstring))
            assert(iscclosure(getscriptbytecode) and iscclosure(getscripthash) and iscclosure(dumpstring))
            local renv = getrenv()
            assert(renv.getscriptbytecode == nil and renv.getscripthash == nil and renv.dumpstring == nil)

            local script=Instance.new('LocalScript')
            script.Source='return 42'
            local before=getscriptbytecode(script)
            assert(dumpstring(script)==before)
            assert(dumpstring('return 42')==before)
            local hash=getscripthash(script)
            assert(#hash==96 and hash==getscripthash(script))
            script.Source='return 43'
            assert(getscriptbytecode(script)~=before and getscripthash(script)~=hash)
            assert(dumpstring(script)==getscriptbytecode(script))
            assert(not pcall(getscriptbytecode,game))
            assert(not pcall(dumpstring,game))
            assert(not pcall(dumpstring,123))
            assert(not pcall(dumpstring,{}))
            local syn_ok, syn_err = pcall(dumpstring, 'local =')
            assert(not syn_ok and type(syn_err)=='string' and #syn_err>0)
            local over_ok, over_err = pcall(dumpstring, string.rep('a', 128 * 1024 + 1))
            assert(not over_ok and string.find(tostring(over_err), '128 KiB') ~= nil)
            -- A received Source is usable even on a server-owned node.
            assert(getscriptbytecode(game.Unavailable)~=nil)
            assert(dumpstring(game.Unavailable)==getscriptbytecode(game.Unavailable))
            assert(getscriptbytecode(Instance.new('LocalScript'))==nil)
            assert(dumpstring(Instance.new('LocalScript'))==nil)
            local ok, fn, message=pcall(loadstring,before)
            assert(ok and fn==nil and type(message)=='string')
            local invalid, reason=loadstring(string.char(255,0,128))
            assert(invalid==nil and type(reason)=='string')
            local authored=loadstring('return function() return 7 end')
            assert(isexecutorclosure(authored) and isexecutorclosure(authored()))
            writefile('binary-source.luau', 'return "'..string.char(255)..'"')
            assert(loadfile('binary-source.luau')()==string.char(255))
            return before
        "#).eval().unwrap();
        assert_eq!(lua.load(code.as_bytes().as_ref()).set_mode(mlua::chunk::ChunkMode::Binary).eval::<i32>().unwrap(),42);
        let dumped_str: mlua::LuaString = lua.load("return dumpstring('return 77')").eval().unwrap();
        assert_eq!(
            lua.load(dumped_str.as_bytes().as_ref())
                .set_mode(mlua::chunk::ChunkMode::Binary)
                .eval::<i32>()
                .unwrap(),
            77
        );

        // Non-UTF-8 received bytecode stored as `$bytes_hex` in Source must
        // resolve cleanly in both `getscriptbytecode` and `require`.
        let binary = Compiler::new()
            .set_debug_level(2)
            .compile(b"return { value = 99, leaked = getscriptbytecode ~= nil or getscripthash ~= nil or dumpstring ~= nil }")
            .unwrap();
        let hex: String = binary.iter().map(|b| format!("{b:02x}")).collect();
        let ctx_bin = Rc::new(RefCell::new(super::super::world::World::from_snapshot(&json!({
            "version":1,"sequence":0,"nodes":[
                {"id":"game","class_name":"DataModel","name":"game"},
                {"id":"mod","class_name":"ModuleScript","name":"BinMod","parent":"game",
                 "server_owned":true,"properties":{"Source":{"$bytes_hex":hex}}}
            ]}),None).unwrap()));
        let lua_bin = Lua::new();
        let sched_bin = Rc::new(RefCell::new(super::super::scheduler::Scheduler::new()));
        super::super::scheduler::install(&lua_bin, &sched_bin).unwrap();
        super::super::install_bindings(&lua_bin, &ctx_bin).unwrap();
        let got: mlua::LuaString = lua_bin.load("return getscriptbytecode(game.BinMod)").eval().unwrap();
        assert_eq!(got.as_bytes().as_ref(), binary.as_slice());
        lua_bin
            .load("task.spawn(function() local r = require(game.BinMod); bin_mod_value = r.value; bin_mod_leaked = r.leaked end)")
            .exec()
            .unwrap();
        let report = super::super::scheduler::step(
            &lua_bin,
            &sched_bin,
            std::time::Instant::now(),
            std::time::Duration::from_millis(50),
        );
        assert!(report.errors.is_empty(), "{:?}", report.errors);
        assert_eq!(lua_bin.globals().get::<i32>("bin_mod_value").unwrap(), 99);
        assert!(!lua_bin.globals().get::<bool>("bin_mod_leaked").unwrap());

        // Opcode-encoded Luau bytecode (multiplier 227 -> decode multiplier 203)
        // inside a genuine RSB1 container (both single `$bytes_hex` and 2-element
        // `$bytes_hex` array Source forms) normalizes cleanly for `getscriptbytecode`
        // and yieldable `require`, while `getscripthash` hashes the unpacked payload.
        let v9_plain = include_bytes!("../../../tests/fixtures/luau-v9/tiny.luac");
        let mut v9_encoded = v9_plain.to_vec();
        let normalized_check = crate::bytecode_format::normalize(v9_plain, Some(1)).unwrap();
        assert_eq!(normalized_check.bytes, v9_plain);
        let count = normalized_check.metadata["instruction_count"].as_u64().unwrap() as usize;
        let code_start = (0..=v9_plain.len() - count * 4)
            .find(|&start| {
                let mut candidate = v9_plain.to_vec();
                for word_idx in 0..count {
                    let pos = start + word_idx * 4;
                    candidate[pos] = candidate[pos].wrapping_mul(227);
                }
                crate::bytecode_format::normalize(&candidate, Some(203))
                    .is_ok_and(|out| out.bytes == v9_plain)
            })
            .expect("single-word opcode block in tiny.luac");
        for word_idx in 0..count {
            let pos = code_start + word_idx * 4;
            v9_encoded[pos] = v9_encoded[pos].wrapping_mul(227);
        }
        let rsb1_blob = pack_rsb1_uncompressed(&v9_encoded);
        assert_eq!(crate::program_check::unpack_container(&rsb1_blob).unwrap(), v9_encoded);
        let rsb1_hex: String = rsb1_blob.iter().map(|b| format!("{b:02x}")).collect();
        let split_at = rsb1_blob.len() / 2;
        let part_a_hex: String = rsb1_blob[..split_at].iter().map(|b| format!("{b:02x}")).collect();
        let part_b_hex: String = rsb1_blob[split_at..].iter().map(|b| format!("{b:02x}")).collect();
        let digest_prefix_hex: String = Sha256::digest(&rsb1_blob)[..16]
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect();
        let ctx_enc = Rc::new(RefCell::new(super::super::world::World::from_snapshot(&json!({
            "version":1,"sequence":0,"nodes":[
                {"id":"game","class_name":"DataModel","name":"game"},
                {"id":"mod","class_name":"ModuleScript","name":"EncMod","parent":"game",
                 "server_owned":true,"properties":{"Source":{"$bytes_hex":rsb1_hex}}},
                {"id":"mod_split","class_name":"ModuleScript","name":"SplitEncMod","parent":"game",
                 "server_owned":true,"properties":{"Source":[{"$bytes_hex":part_a_hex},{"$bytes_hex":part_b_hex}]}},
                {"id":"mod_tuple","class_name":"ModuleScript","name":"TupleEncMod","parent":"game",
                 "server_owned":true,"properties":{"Source":[{"$bytes_hex":digest_prefix_hex},{"$bytes_hex":rsb1_hex}]}}
            ]}),None).unwrap()));
        let lua_enc = Lua::new();
        let sched_enc = Rc::new(RefCell::new(super::super::scheduler::Scheduler::new()));
        super::super::scheduler::install(&lua_enc, &sched_enc).unwrap();
        super::super::install_bindings(&lua_enc, &ctx_enc).unwrap();
        let expected_hash = format!("{:x}", Sha384::digest(&v9_encoded));
        for name in ["EncMod", "SplitEncMod", "TupleEncMod"] {
            let normalized_out: mlua::LuaString = lua_enc
                .load(format!("return getscriptbytecode(game.{name})"))
                .eval()
                .unwrap();
            assert_eq!(normalized_out.as_bytes().as_ref(), v9_plain, "bytecode for {name}");
            let dumped_mod: mlua::LuaString = lua_enc
                .load(format!("return dumpstring(game.{name})"))
                .eval()
                .unwrap();
            assert_eq!(dumped_mod.as_bytes().as_ref(), v9_plain, "dumpstring for {name}");
            let hash_out: String = lua_enc
                .load(format!("return getscripthash(game.{name})"))
                .eval()
                .unwrap();
            assert_eq!(hash_out, expected_hash, "hash for {name}");
        }
        lua_enc
            .load(
                "task.spawn(function() \
                    enc_results = { require(game.EncMod), require(game.SplitEncMod), require(game.TupleEncMod) } \
                 end)",
            )
            .exec()
            .unwrap();
        let enc_report = super::super::scheduler::step(
            &lua_enc,
            &sched_enc,
            std::time::Instant::now(),
            std::time::Duration::from_millis(50),
        );
        assert!(enc_report.errors.is_empty(), "{:?}", enc_report.errors);
        let enc_values: Vec<i32> = lua_enc.globals().get("enc_results").unwrap();
        assert_eq!(enc_values, vec![19, 19, 19]);
    }
}
