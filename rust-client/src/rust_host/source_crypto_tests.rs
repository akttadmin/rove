use super::*;
use base64::{engine::general_purpose::STANDARD, Engine as _};
use mlua::{LuaString, Value};

fn crypto_lua() -> Lua {
    let lua = Lua::new();
    let globals = lua.globals();
    let encode = lua
        .create_function(|lua, input: LuaString| {
            lua.create_string(STANDARD.encode(input.as_bytes().as_ref()))
        })
        .unwrap();
    let decode = lua
        .create_function(|lua, input: String| {
            let bytes = STANDARD
                .decode(input)
                .map_err(|_| error("invalid Base64 data"))?;
            lua.create_string(bytes)
        })
        .unwrap();
    install(&lua, &globals, encode, decode).unwrap();
    lua
}

#[test]
fn supported_hashes_and_sha256_hmac_match_known_vectors() {
    let lua = crypto_lua();
    assert_eq!(
        lua.load("return crypt.hash('abc','sha256')")
            .eval::<String>()
            .unwrap(),
        "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
    );
    assert_eq!(
        lua.load("return crypt.hash('abc','sha384')")
            .eval::<String>()
            .unwrap(),
        "cb00753f45a35e8bb5a03d699ac65007272c32ab0eded1631a8b605a43ff5bed8086072ba1e7cc2358baeca134c825a7"
    );
    assert_eq!(
        lua.load("return crypt.hash('abc','sha3-256')")
            .eval::<String>()
            .unwrap(),
        "3a985da74fe225b2045c172d6bd390bd855f086e3e9d525b46bfe24511431532"
    );
    assert_eq!(
        lua.load("return crypt.hmac('The quick brown fox jumps over the lazy dog','key','sha256')")
            .eval::<String>()
            .unwrap(),
        "f7bc83f430538424b13298e6aa6fb143ef4d59a14946175997479dbc2d1a3cd8"
    );
}

#[test]
fn aes_roundtrips_and_gcm_checks_authentication() {
    let lua = crypto_lua();
    let result: mlua::Result<(String, String)> = lua
        .load(
            "local key=base64encode(string.rep('k',32)); local iv=base64encode('0123456789abcdef'); return crypt.encrypt('a\\0b\\255',key,iv,'CBC')",
        )
        .eval();
    let (ciphertext, iv) = result.unwrap();
    let plaintext: LuaString = lua
        .load("return crypt.decrypt(...)")
        .call((ciphertext, STANDARD.encode([b'k'; 32]), iv, "CBC"))
        .unwrap();
    assert_eq!(plaintext.as_bytes().as_ref(), &[b'a', 0, b'b', 255]);

    let (sealed, nonce): (String, String) = lua
        .load(
            "local key=base64encode(string.rep('g',32)); return crypt.encrypt('private',key,nil,'GCM')",
        )
        .eval()
        .unwrap();
    let mut tampered = STANDARD.decode(sealed).unwrap();
    tampered[0] ^= 1;
    let tampered = STANDARD.encode(tampered);
    assert!(lua
        .load("return crypt.decrypt(...)")
        .call::<String>((tampered, STANDARD.encode([b'g'; 32]), nonce, "GCM"))
        .is_err());
}

#[test]
fn secure_generators_base64_aliases_tick_and_gc_count_are_real() {
    let lua = crypto_lua();
    let (bytes, key, aliases_match, tick, gc_kib): (String, String, bool, f64, f64) = lua
        .load(
            "local bytes=crypt.generatebytes(24); local key=crypt.generatekey(); return bytes,key,base64.encode==base64encode and base64.decode==base64decode,tick(),collectgarbage('count')",
        )
        .eval()
        .unwrap();
    assert_eq!(STANDARD.decode(bytes).unwrap().len(), 24);
    assert_eq!(STANDARD.decode(key).unwrap().len(), 32);
    assert!(aliases_match);
    assert!(tick > 1_600_000_000.0);
    assert!(gc_kib > 0.0);
    assert!(lua
        .load("return collectgarbage('collect')")
        .eval::<Value>()
        .is_err());
    assert!(lua
        .load("return crypt.generatebytes(131073)")
        .eval::<Value>()
        .is_err());
}

#[test]
fn aes_modes_match_nist_first_blocks_and_roundtrip_binary_data() {
    fn unhex(text: &str) -> Vec<u8> {
        (0..text.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(&text[i..i + 2], 16).unwrap())
            .collect()
    }
    // NIST SP 800-38A, F: AES-256 examples. Padding adds a second CBC/ECB
    // block, so compare the published first block and verify full decryption.
    let key = unhex("603deb1015ca71be2b73aef0857d77811f352c073b6108d72d9810a30914dff4");
    let plain = unhex("6bc1bee22e409f96e93d7e117393172a");
    for (mode, iv, expected) in [
        (
            "cbc",
            "000102030405060708090a0b0c0d0e0f",
            "f58c4c04d6e5f1ba779eabfb5f7bfbd6",
        ),
        ("ecb", "", "f3eed1bdb5d2a03c064b5a7e3db181f8"),
        (
            "cfb",
            "000102030405060708090a0b0c0d0e0f",
            "dc7e84bfda79164b7ecd8486985d3860",
        ),
        (
            "ofb",
            "000102030405060708090a0b0c0d0e0f",
            "dc7e84bfda79164b7ecd8486985d3860",
        ),
        (
            "ctr",
            "f0f1f2f3f4f5f6f7f8f9fafbfcfdfeff",
            "601ec313775789a5b7a7f504bbf3d228",
        ),
    ] {
        let iv = unhex(iv);
        let encrypted = aes_crypt(&plain, &key, &iv, mode, false).unwrap();
        assert_eq!(hex(&encrypted[..16]), expected, "{mode}");
        assert_eq!(
            aes_crypt(&encrypted, &key, &iv, mode, true).unwrap(),
            plain,
            "{mode}"
        );
        for size in [0, 1, 15, 17, 33, MAX_CRYPTO_INPUT] {
            let plain: Vec<_> = (0..size).map(|n| n as u8).collect();
            let encrypted = aes_crypt(&plain, &key, &iv, mode, false).unwrap();
            assert_eq!(
                aes_crypt(&encrypted, &key, &iv, mode, true).unwrap(),
                plain,
                "{mode}/{size}"
            );
        }
    }
    // AES-256-GCM: all-zero key, nonce, and one-block plaintext.
    let encrypted = aes_crypt(&[0; 16], &[0; 32], &[0; 12], "gcm", false).unwrap();
    assert_eq!(
        hex(&encrypted),
        "cea7403d4d606b6e074ec5d3baf39d18d0d1c8a799996bf0265b98b5d48ab919"
    );
    assert_eq!(
        aes_crypt(&encrypted, &[0; 32], &[0; 12], "gcm", true).unwrap(),
        [0; 16]
    );
    for length in [16, 24, 32] {
        let key = vec![0; length];
        for (mode, iv) in [
            ("cbc", &[0u8; 16][..]),
            ("ecb", &[][..]),
            ("cfb", &[0u8; 16][..]),
            ("ofb", &[0u8; 16][..]),
            ("ctr", &[0u8; 16][..]),
            ("gcm", &[0u8; 12][..]),
        ] {
            let ciphertext = aes_crypt(b"abc\0\xff", &key, iv, mode, false).unwrap();
            assert_eq!(
                aes_crypt(&ciphertext, &key, iv, mode, true).unwrap(),
                b"abc\0\xff",
                "mode={mode} key_len={length}"
            );
        }
    }
}

#[test]
fn crypt_hex_table_and_aliases_roundtrip_binary_and_enforce_1_mib_bound() {
    let lua = crypto_lua();
    let ok: bool = lua
        .load(
            r#"
        assert(type(crypt.hex) == "table")
        assert(table.isfrozen(crypt.hex))
        assert(rawequal(crypt.hex.encode, crypt.hexencode))
        assert(rawequal(crypt.hex.encode, crypt.hex_encode))
        assert(rawequal(crypt.hex.decode, crypt.hexdecode))
        assert(rawequal(crypt.hex.decode, crypt.hex_decode))

        assert(crypt.hex.encode("") == "")
        assert(crypt.hex.decode("") == "")
        local raw = "\0\1\15\16\127\128\254\255Rove"
        local encoded = crypt.hex.encode(raw)
        assert(encoded == "00010f107f80feff526f7665")
        assert(crypt.hex.decode(encoded) == raw)
        assert(crypt.hexdecode(string.upper(encoded)) == raw)
        assert(crypt.hex_decode("00AaFf") == "\0\170\255")

        assert(not pcall(crypt.hex.decode, "abc"))
        assert(not pcall(crypt.hex.decode, "0g"))
        assert(not pcall(crypt.hex.decode, "\255\255"))

        local max_raw = string.rep("\171", 1024 * 1024)
        local max_hex = crypt.hexencode(max_raw)
        assert(#max_hex == 2 * 1024 * 1024)
        assert(crypt.hexdecode(max_hex) == max_raw)
        assert(not pcall(crypt.hexencode, string.rep("x", 1024 * 1024 + 1)))
        assert(not pcall(crypt.hexdecode, string.rep("aa", 1024 * 1024 + 1)))
        return true
    "#,
        )
        .eval()
        .unwrap();
    assert!(ok);
}

#[test]
fn pbkdf2_and_derive_match_rfc_6070_sha256_sha512_sha1_vectors_and_bounds() {
    let lua = crypto_lua();
    // RFC 6070 canonical inputs evaluated with PBKDF2-HMAC-SHA256, SHA-512, and SHA-1.
    let ok: bool = lua
        .load(
            r#"
        local cases = {
            {"password", "salt", 1, 32, "sha256",
                "120fb6cffcf8b32c43e7225256c4f837a86548c92ccc35480805987cb70be17b"},
            {"password", "salt", 2, 32, "sha256",
                "ae4d0c95af6b46d32d0adff928f06dd02a303f8ef3c251dfd6e2d85a95474c43"},
            {"password", "salt", 4096, 32, "sha256",
                "c5e478d59288c841aa530db6845c4c8d962893a001ce4e11a4963873aa98134a"},
            {"passwordPASSWORDpassword", "saltSALTsaltSALTsaltSALTsaltSALTsalt", 4096, 40, "sha256",
                "348c89dbcbd32b2f32d814b8116e84cf2b17347ebc1800181c4e2a1fb8dd53e1c635518c7dac47e9"},
            {"pass\0word", "sa\0lt", 4096, 16, "sha256",
                "89b69d0516f829893c696226650a8687"},
            {"password", "salt", 1, 20, "sha1",
                "0c60c80f961f0e71f3a9b524af6012062fe037a6"},
            {"password", "salt", 2, 20, "sha1",
                "ea6c014dc72d6f8ccd1ed92ace1d41f0d8de8957"},
            {"password", "salt", 4096, 20, "sha1",
                "4b007901b765489abead49d926f721d065a429c1"},
            {"password", "salt", 1, 64, "sha512",
                "867f70cf1ade02cff3752599a3a53dc4af34c7a669815ae5d513554e1c8cf252c02d470a285a0501bad999bfe943c08f050235d7d68b1da55e63f73b60a57fce"},
            {"password", "salt", 4096, 64, "sha512",
                "d197b1b33db0143e018b12f3d1d1479e6cdebdcc97c5c0f87f6902e072f457b5143f30602641b3d55cd335988cb36b84376060ecd532e039b742a239434af2d5"},
        }
        for idx, case in ipairs(cases) do
            local pw, salt, iter, dklen, algo, expected = table.unpack(case)
            local dk = crypt.pbkdf2(pw, salt, iter, dklen, algo)
            assert(#dk == dklen, "unexpected derived length at case " .. idx)
            assert(crypt.hex.encode(dk) == expected, "mismatch at case " .. idx .. ": " .. crypt.hex.encode(dk))
            assert(crypt.derive(pw, dklen, salt, iter, algo) == dk)
        end

        -- Defaults, max bounds (100_000 iterations, 1024 bytes), and AES key derivation roundtrip
        local default_dk = crypt.pbkdf2("secret-pass", "rove-salt")
        assert(#default_dk == 32 and default_dk == crypt.derive("secret-pass", 32, "rove-salt"))
        local bare_derived = crypt.derive("secret-pass", 24)
        assert(#bare_derived == 24 and bare_derived == crypt.pbkdf2("secret-pass", "", 10000, 24, "sha256"))
        local key_b64 = crypt.base64.encode(default_dk)
        local ct, iv = crypt.encrypt("authenticated payload", key_b64, nil, "gcm")
        assert(crypt.decrypt(ct, key_b64, iv, "gcm") == "authenticated payload")

        assert(#crypt.pbkdf2("p", "s", 1, 1024, "sha256") == 1024)
        assert(#crypt.pbkdf2("p", "s", 100000, 16, "sha256") == 16)

        -- Strict bounds enforcement
        assert(not pcall(crypt.pbkdf2, "p", "s", 0, 32))
        assert(not pcall(crypt.pbkdf2, "p", "s", -1, 32))
        assert(not pcall(crypt.pbkdf2, "p", "s", 1.5, 32))
        assert(not pcall(crypt.pbkdf2, "p", "s", 100001, 32))
        assert(not pcall(crypt.pbkdf2, "p", "s", 10, 0))
        assert(not pcall(crypt.pbkdf2, "p", "s", 10, 1025))
        assert(not pcall(crypt.pbkdf2, "p", "s", 10, 32, "unknown"))
        assert(not pcall(crypt.derive, "p", 0))
        assert(not pcall(crypt.derive, "p", 1025))
        return true
    "#,
        )
        .eval()
        .unwrap();
    assert!(ok);
}

#[test]
fn extended_digests_hmac_variants_and_all_executor_closure_markers_work() {
    let lua = Lua::new();
    super::super::super::closures::install(&lua).unwrap();
    let globals = lua.globals();
    let encode = lua
        .create_function(|lua, input: LuaString| {
            lua.create_string(STANDARD.encode(input.as_bytes().as_ref()))
        })
        .unwrap();
    let decode = lua
        .create_function(|lua, input: String| {
            let bytes = STANDARD
                .decode(input)
                .map_err(|_| error("invalid Base64 data"))?;
            lua.create_string(bytes)
        })
        .unwrap();
    install(&lua, &globals, encode, decode).unwrap();

    let ok: bool = lua
        .load(
            r#"
        assert(crypt.hash("abc", "sha3-384") == "ec01498288516fc926459f58e2c6ad8df9b473cb0fc08c2596da7cf0e49be4b298d88cea927ac7f539f1edf228376d25")
        assert(crypt.hash("abc", "keccak256") == "4e03657aea45a94fc7d47ba826c8d667c0d1e6e33a64a036ec44f58fa12d6c45")
        assert(crypt.hash("abc", "blake2s") == "508c5e8c327c14e2e1a72ba34eeb452f37458b209ed63a294d999b4c86675982")
        assert(crypt.hash("abc", "blake2b") == "bddd813c634239723171ef3fee98579b94964e3bb1cb3e427262c8c068d52319")
        assert(crypt.hash("abc", "blake3") == "6437b3ac38465133ffb63b75273a8db548c558465d79db03fd359c6cd5bd9d85")
        assert(crypt.hash("abc") == crypt.hash("abc", "sha256"))

        -- RFC 4231 Test Case 2 for HMAC-SHA512 & HMAC-SHA384 + RFC 2202 HMAC-SHA1/MD5
        assert(crypt.hmac("what do ya want for nothing?", "Jefe", "sha512") ==
            "164b7a7bfcf819e2e395fbe73b56e0a387bd64222e831fd610270cd7ea2505549758bf75c05a994a6d034f65f8f0e6fdcaeab1a34d4a6b4b636e070a38bce737")
        assert(crypt.hmac("what do ya want for nothing?", "Jefe", "SHA384") ==
            "af45d2e376484031617f78d2b58a6b1b9c7ef464f5a01b47e42ec3736322445e8e2240ca5e69e2c78b3239ecfab21649")
        assert(crypt.hmac("what do ya want for nothing?", "Jefe", "sha1") ==
            "effcdf6ae5eb2fa2d27416d5f184df9c259a7c79")
        assert(crypt.hmac("what do ya want for nothing?", "Jefe") ==
            "5bdcc146bf60754e6a042426089575c75a003f089d2739839dec58b964ec3843")

        local marked = {
            base64.encode, base64.decode, base64encode, base64_encode, base64decode, base64_decode,
            hmac, crypt.base64.encode, crypt.base64.decode,
            crypt.base64encode, crypt.base64_encode, crypt.base64decode, crypt.base64_decode,
            crypt.hex.encode, crypt.hex.decode, crypt.hexencode, crypt.hex_encode,
            crypt.hexdecode, crypt.hex_decode,
            crypt.hash, crypt.hmac, crypt.pbkdf2, crypt.derive,
            crypt.generatebytes, crypt.generatekey, crypt.encrypt, crypt.decrypt,
        }
        for i, fn_val in ipairs(marked) do
            assert(type(fn_val) == "function", "expected function at " .. i)
            assert(isexecutorclosure(fn_val), "unmarked executor closure at " .. i)
        end

        for key, val in pairs(crypt) do
            if type(val) == "function" then
                assert(isexecutorclosure(val), "unmarked crypt." .. tostring(key))
            elseif type(val) == "table" then
                assert(table.isfrozen(val), "unfrozen table crypt." .. tostring(key))
                for subk, subv in pairs(val) do
                    if type(subv) == "function" then
                        assert(isexecutorclosure(subv), "unmarked crypt." .. tostring(key) .. "." .. tostring(subk))
                    end
                end
            end
        end

        assert(not isexecutorclosure(tick))
        assert(not isexecutorclosure(time))
        assert(not isexecutorclosure(collectgarbage))
        return true
    "#,
        )
        .eval()
        .unwrap();
    assert!(ok);
}
