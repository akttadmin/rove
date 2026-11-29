//! Standard local cryptography helpers for a single Luau VM.
//!
//! Random bytes come from the operating system. RustCrypto supplies the same
//! AES and digest implementations on Windows, macOS, and Linux.

use aes::cipher::{
    block_padding::Pkcs7, consts::U12, AsyncStreamCipher, BlockDecryptMut, BlockEncryptMut,
    KeyInit, KeyIvInit, StreamCipher,
};
use aes_gcm::aead::Aead;
use blake2::{digest::consts::U32, Blake2b, Blake2b512, Blake2s256};
use mlua::{Function, Lua, LuaString, Table, Value};
use sha2::{Digest, Sha224, Sha256, Sha384, Sha512, Sha512_224, Sha512_256};
use std::time::{SystemTime, UNIX_EPOCH};

const MAX_CRYPTO_INPUT: usize = 256 * 1024;
const MAX_RANDOM_BYTES: usize = 128 * 1024;
const MAX_HEX_BYTES: usize = 1024 * 1024;
const MAX_PBKDF2_ITERATIONS: usize = 100_000;
const MAX_PBKDF2_KEY_LEN: usize = 1024;
const DEFAULT_PBKDF2_ITERATIONS: usize = 10_000;
const DEFAULT_PBKDF2_KEY_LEN: usize = 32;

type Aes192Gcm = aes_gcm::AesGcm<aes::Aes192, U12>;

fn error(message: impl Into<String>) -> mlua::Error {
    mlua::Error::RuntimeError(message.into())
}

fn hex(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut result = Vec::with_capacity(bytes.len() * 2);
    for &byte in bytes {
        result.push(HEX[(byte >> 4) as usize]);
        result.push(HEX[(byte & 15) as usize]);
    }
    // SAFETY: every pushed byte comes from the ASCII `HEX` table.
    unsafe { String::from_utf8_unchecked(result) }
}

fn hex_encode_bounded(bytes: &[u8]) -> mlua::Result<String> {
    if bytes.len() > MAX_HEX_BYTES {
        return Err(error("hex input exceeds 1 MiB"));
    }
    Ok(hex(bytes))
}

fn hex_nibble(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

fn hex_decode_bounded(encoded: &[u8]) -> mlua::Result<Vec<u8>> {
    if encoded.len() > MAX_HEX_BYTES * 2 {
        return Err(error("hex input exceeds 1 MiB decoded limit"));
    }
    if encoded.len() % 2 != 0 {
        return Err(error("hex input must have an even byte length"));
    }
    let mut output = Vec::with_capacity(encoded.len() / 2);
    for pair in encoded.chunks_exact(2) {
        let (Some(hi), Some(lo)) = (hex_nibble(pair[0]), hex_nibble(pair[1])) else {
            return Err(error("invalid hexadecimal character"));
        };
        output.push((hi << 4) | lo);
    }
    Ok(output)
}

fn secure_bytes(size: usize) -> mlua::Result<Vec<u8>> {
    if size > MAX_RANDOM_BYTES {
        return Err(error("random byte count must be at most 131072"));
    }
    let mut bytes = vec![0; size];
    if size > 0 {
        rove_client_core::entropy::fill(&mut bytes).map_err(|_| error("OS entropy unavailable"))?;
    }
    Ok(bytes)
}

struct HmacKey<D: Digest + Clone> {
    inner: D,
    outer: D,
}

impl<D: Digest + Clone> HmacKey<D> {
    fn new(key: &[u8], block_size: usize) -> Self {
        debug_assert!(block_size <= 144);
        let mut key_block = [0u8; 144];
        if key.len() > block_size {
            let hashed = D::digest(key);
            key_block[..hashed.len()].copy_from_slice(&hashed);
        } else {
            key_block[..key.len()].copy_from_slice(key);
        }
        let mut ipad = [0x36u8; 144];
        let mut opad = [0x5cu8; 144];
        for index in 0..block_size {
            ipad[index] ^= key_block[index];
            opad[index] ^= key_block[index];
        }
        let mut inner = D::new();
        inner.update(&ipad[..block_size]);
        let mut outer = D::new();
        outer.update(&opad[..block_size]);
        Self { inner, outer }
    }

    fn compute(&self, parts: &[&[u8]]) -> sha2::digest::Output<D> {
        let mut inner = self.inner.clone();
        for part in parts {
            inner.update(part);
        }
        let inner_digest = inner.finalize();
        let mut outer = self.outer.clone();
        outer.update(&inner_digest);
        outer.finalize()
    }
}

fn hmac(algorithm: &str, key: &[u8], message: &[u8]) -> mlua::Result<Vec<u8>> {
    if message.len() > MAX_CRYPTO_INPUT || key.len() > MAX_CRYPTO_INPUT {
        return Err(error("crypt input exceeds 256 KiB"));
    }
    let normalized = algorithm.trim().to_ascii_lowercase();
    let result = match normalized.as_str() {
        "sha256" | "sha-256" | "hmac-sha256" => {
            HmacKey::<Sha256>::new(key, 64).compute(&[message]).to_vec()
        }
        "sha384" | "sha-384" | "hmac-sha384" => {
            HmacKey::<Sha384>::new(key, 128).compute(&[message]).to_vec()
        }
        "sha512" | "sha-512" | "hmac-sha512" => {
            HmacKey::<Sha512>::new(key, 128).compute(&[message]).to_vec()
        }
        "sha224" | "sha-224" | "hmac-sha224" => {
            HmacKey::<Sha224>::new(key, 64).compute(&[message]).to_vec()
        }
        "sha1" | "sha-1" | "hmac-sha1" => HmacKey::<sha1::Sha1>::new(key, 64)
            .compute(&[message])
            .to_vec(),
        "md5" | "md-5" | "hmac-md5" => HmacKey::<md5::Md5>::new(key, 64)
            .compute(&[message])
            .to_vec(),
        "sha3-224" | "sha3_224" | "hmac-sha3-224" => HmacKey::<sha3::Sha3_224>::new(key, 144)
            .compute(&[message])
            .to_vec(),
        "sha3-256" | "sha3_256" | "hmac-sha3-256" => HmacKey::<sha3::Sha3_256>::new(key, 136)
            .compute(&[message])
            .to_vec(),
        "sha3-384" | "sha3_384" | "hmac-sha3-384" => HmacKey::<sha3::Sha3_384>::new(key, 104)
            .compute(&[message])
            .to_vec(),
        "sha3-512" | "sha3_512" | "hmac-sha3-512" => HmacKey::<sha3::Sha3_512>::new(key, 72)
            .compute(&[message])
            .to_vec(),
        "blake2b" | "blake2b-256" | "blake2b256" => HmacKey::<Blake2b<U32>>::new(key, 128)
            .compute(&[message])
            .to_vec(),
        "blake2b-512" | "blake2b512" => HmacKey::<Blake2b512>::new(key, 128)
            .compute(&[message])
            .to_vec(),
        "blake2s" | "blake2s-256" | "blake2s256" => HmacKey::<Blake2s256>::new(key, 64)
            .compute(&[message])
            .to_vec(),
        _ => return Err(error("unsupported HMAC algorithm")),
    };
    Ok(result)
}

fn pbkdf2_blocks(
    prf: impl Fn(&[&[u8]], &mut [u8]),
    h_len: usize,
    salt: &[u8],
    iterations: usize,
    key_length: usize,
) -> Vec<u8> {
    let blocks = key_length.div_ceil(h_len);
    let mut derived = Vec::with_capacity(key_length);
    let mut u = [0u8; 64];
    let mut t = [0u8; 64];
    for block_index in 1..=blocks {
        let counter = (block_index as u32).to_be_bytes();
        prf(&[salt, &counter], &mut u[..h_len]);
        t[..h_len].copy_from_slice(&u[..h_len]);
        for _ in 1..iterations {
            let prev = u;
            prf(&[&prev[..h_len]], &mut u[..h_len]);
            for (acc, &byte) in t[..h_len].iter_mut().zip(&u[..h_len]) {
                *acc ^= byte;
            }
        }
        let remaining = key_length - derived.len();
        derived.extend_from_slice(&t[..remaining.min(h_len)]);
    }
    derived
}

fn pbkdf2(
    password: &[u8],
    salt: &[u8],
    iterations: usize,
    key_length: usize,
    algorithm: &str,
) -> mlua::Result<Vec<u8>> {
    if password.len() > MAX_CRYPTO_INPUT || salt.len() > MAX_CRYPTO_INPUT {
        return Err(error("crypt input exceeds 256 KiB"));
    }
    if !(1..=MAX_PBKDF2_ITERATIONS).contains(&iterations) {
        return Err(error("PBKDF2 iterations must be in 1..=100000"));
    }
    if !(1..=MAX_PBKDF2_KEY_LEN).contains(&key_length) {
        return Err(error("PBKDF2 key length must be in 1..=1024"));
    }
    let normalized = algorithm.trim().to_ascii_lowercase();
    let derived = match normalized.as_str() {
        "sha256" | "sha-256" | "hmac-sha256" => {
            let keyed = HmacKey::<Sha256>::new(password, 64);
            pbkdf2_blocks(
                |parts, out| out.copy_from_slice(&keyed.compute(parts)),
                32,
                salt,
                iterations,
                key_length,
            )
        }
        "sha512" | "sha-512" | "hmac-sha512" => {
            let keyed = HmacKey::<Sha512>::new(password, 128);
            pbkdf2_blocks(
                |parts, out| out.copy_from_slice(&keyed.compute(parts)),
                64,
                salt,
                iterations,
                key_length,
            )
        }
        "sha384" | "sha-384" | "hmac-sha384" => {
            let keyed = HmacKey::<Sha384>::new(password, 128);
            pbkdf2_blocks(
                |parts, out| out.copy_from_slice(&keyed.compute(parts)),
                48,
                salt,
                iterations,
                key_length,
            )
        }
        "sha1" | "sha-1" | "hmac-sha1" => {
            let keyed = HmacKey::<sha1::Sha1>::new(password, 64);
            pbkdf2_blocks(
                |parts, out| out.copy_from_slice(&keyed.compute(parts)),
                20,
                salt,
                iterations,
                key_length,
            )
        }
        _ => return Err(error("unsupported PBKDF2 algorithm")),
    };
    Ok(derived)
}

fn bounded_usize(value: Value, min: usize, max: usize, label: &str) -> mlua::Result<usize> {
    let parsed = match value {
        Value::Integer(n) => usize::try_from(n).ok(),
        Value::Number(n)
            if n.is_finite() && n.fract() == 0.0 && n >= 0.0 && n <= max as f64 =>
        {
            Some(n as usize)
        }
        _ => None,
    };
    match parsed.filter(|n| (*n >= min) && (*n <= max)) {
        Some(n) => Ok(n),
        None => Err(error(format!("{label} must be an integer in {min}..={max}"))),
    }
}

fn digest(algorithm: &str, bytes: &[u8]) -> mlua::Result<Vec<u8>> {
    if bytes.len() > MAX_CRYPTO_INPUT {
        return Err(error("crypt input exceeds 256 KiB"));
    }
    let result = match algorithm {
        "sha224" | "sha-224" => Sha224::digest(bytes).to_vec(),
        "sha256" | "sha-256" => Sha256::digest(bytes).to_vec(),
        "sha384" | "sha-384" => Sha384::digest(bytes).to_vec(),
        "sha512" | "sha-512" => Sha512::digest(bytes).to_vec(),
        "sha512-224" | "sha512_224" | "sha-512/224" => Sha512_224::digest(bytes).to_vec(),
        "sha512-256" | "sha512_256" | "sha-512/256" => Sha512_256::digest(bytes).to_vec(),
        "sha1" | "sha-1" => sha1::Sha1::digest(bytes).to_vec(),
        "md5" | "md-5" => md5::Md5::digest(bytes).to_vec(),
        "sha3-224" | "sha3_224" => sha3::Sha3_224::digest(bytes).to_vec(),
        "sha3-256" | "sha3_256" => sha3::Sha3_256::digest(bytes).to_vec(),
        "sha3-384" | "sha3_384" => sha3::Sha3_384::digest(bytes).to_vec(),
        "sha3-512" | "sha3_512" => sha3::Sha3_512::digest(bytes).to_vec(),
        "keccak224" | "keccak-224" | "keccak_224" => sha3::Keccak224::digest(bytes).to_vec(),
        "keccak256" | "keccak-256" | "keccak_256" => sha3::Keccak256::digest(bytes).to_vec(),
        "keccak384" | "keccak-384" | "keccak_384" => sha3::Keccak384::digest(bytes).to_vec(),
        "keccak512" | "keccak-512" | "keccak_512" => sha3::Keccak512::digest(bytes).to_vec(),
        "blake2b" | "blake2b-256" | "blake2b256" => Blake2b::<U32>::digest(bytes).to_vec(),
        "blake2b-512" | "blake2b512" => Blake2b512::digest(bytes).to_vec(),
        "blake2s" | "blake2s-256" | "blake2s256" => Blake2s256::digest(bytes).to_vec(),
        "blake3" => blake3::hash(bytes).as_bytes().to_vec(),
        _ => return Err(error("unsupported hash algorithm")),
    };
    Ok(result)
}

fn cipher_mode(mode: Option<&str>) -> mlua::Result<(&'static str, usize, bool)> {
    let raw = mode.unwrap_or("CBC").trim();
    let stripped = raw
        .strip_prefix("AES-")
        .or_else(|| raw.strip_prefix("aes-"))
        .unwrap_or(raw);
    match stripped.to_ascii_uppercase().as_str() {
        "CBC" => Ok(("cbc", 16, false)),
        "CFB" => Ok(("cfb", 16, false)),
        "OFB" => Ok(("ofb", 16, false)),
        "CTR" => Ok(("ctr", 16, false)),
        "ECB" => Ok(("ecb", 0, false)),
        "GCM" => Ok(("gcm", 12, true)),
        _ => Err(error("unsupported AES mode")),
    }
}

fn normalize_iv(input: &[u8], size: usize, encrypt: bool) -> mlua::Result<Vec<u8>> {
    if size == 0 {
        return Ok(Vec::new());
    }
    if input.is_empty() {
        if encrypt {
            return secure_bytes(size);
        }
        return Err(error("decryption requires an IV"));
    }
    if input.len() == size {
        return Ok(input.to_vec());
    }
    Ok((0..size).map(|index| input[index % input.len()]).collect())
}

fn aes_crypt(
    input: &[u8],
    key: &[u8],
    iv: &[u8],
    mode: &str,
    decrypt: bool,
) -> mlua::Result<Vec<u8>> {
    // Encryption can add one padding block or an authentication tag.
    let limit = MAX_CRYPTO_INPUT + if decrypt { 16 } else { 0 };
    if input.len() > limit {
        return Err(error("crypt input exceeds configured limits"));
    }
    let invalid_key = || error("invalid AES key or IV length");
    let invalid_ciphertext = || error("AES operation failed (invalid ciphertext or padding)");
    macro_rules! cbc_op {
        ($cipher:ty) => {
            if decrypt {
                cbc::Decryptor::<$cipher>::new_from_slices(key, iv)
                    .map_err(|_| invalid_key())?
                    .decrypt_padded_vec_mut::<Pkcs7>(input)
                    .map_err(|_| invalid_ciphertext())
            } else {
                Ok(cbc::Encryptor::<$cipher>::new_from_slices(key, iv)
                    .map_err(|_| invalid_key())?
                    .encrypt_padded_vec_mut::<Pkcs7>(input))
            }
        };
    }
    macro_rules! ecb_op {
        ($cipher:ty) => {
            if decrypt {
                ecb::Decryptor::<$cipher>::new_from_slice(key)
                    .map_err(|_| invalid_key())?
                    .decrypt_padded_vec_mut::<Pkcs7>(input)
                    .map_err(|_| invalid_ciphertext())
            } else {
                Ok(ecb::Encryptor::<$cipher>::new_from_slice(key)
                    .map_err(|_| invalid_key())?
                    .encrypt_padded_vec_mut::<Pkcs7>(input))
            }
        };
    }
    macro_rules! gcm_op {
        ($cipher:ty) => {{
            let cipher = <$cipher>::new_from_slice(key).map_err(|_| invalid_key())?;
            let nonce = aes_gcm::Nonce::from_slice(iv);
            if decrypt {
                cipher
                    .decrypt(nonce, input)
                    .map_err(|_| error("AES-GCM authentication failed"))
            } else {
                cipher
                    .encrypt(nonce, input)
                    .map_err(|_| error("AES-GCM encryption failed"))
            }
        }};
    }
    macro_rules! stream_op {
        ($cipher:ty) => {{
            let mut output = input.to_vec();
            match mode {
                "cfb" if decrypt => cfb_mode::Decryptor::<$cipher>::new_from_slices(key, iv)
                    .map_err(|_| invalid_key())?
                    .decrypt(&mut output),
                "cfb" => cfb_mode::Encryptor::<$cipher>::new_from_slices(key, iv)
                    .map_err(|_| invalid_key())?
                    .encrypt(&mut output),
                "ofb" => ofb::Ofb::<$cipher>::new_from_slices(key, iv)
                    .map_err(|_| invalid_key())?
                    .apply_keystream(&mut output),
                _ => ctr::Ctr128BE::<$cipher>::new_from_slices(key, iv)
                    .map_err(|_| invalid_key())?
                    .apply_keystream(&mut output),
            }
            Ok(output)
        }};
    }
    match mode {
        "cbc" => match key.len() {
            16 => cbc_op!(aes::Aes128),
            24 => cbc_op!(aes::Aes192),
            32 => cbc_op!(aes::Aes256),
            _ => Err(invalid_key()),
        },
        "gcm" => {
            if iv.len() != 12 {
                return Err(invalid_key());
            }
            match key.len() {
                16 => gcm_op!(aes_gcm::Aes128Gcm),
                24 => gcm_op!(Aes192Gcm),
                32 => gcm_op!(aes_gcm::Aes256Gcm),
                _ => Err(invalid_key()),
            }
        }
        "ecb" => {
            if !iv.is_empty() {
                return Err(invalid_key());
            }
            match key.len() {
                16 => ecb_op!(aes::Aes128),
                24 => ecb_op!(aes::Aes192),
                32 => ecb_op!(aes::Aes256),
                _ => Err(invalid_key()),
            }
        }
        "cfb" | "ofb" | "ctr" => match key.len() {
            16 => stream_op!(aes::Aes128),
            24 => stream_op!(aes::Aes192),
            32 => stream_op!(aes::Aes256),
            _ => Err(invalid_key()),
        },
        _ => Err(error("unsupported AES mode")),
    }
}

fn install_crypt(
    lua: &Lua,
    globals: &Table,
    encode: Function,
    decode: Function,
) -> mlua::Result<()> {
    super::super::closures::mark_executor_closure(lua, &encode)?;
    super::super::closures::mark_executor_closure(lua, &decode)?;

    let base64 = lua.create_table()?;
    base64.set("encode", encode.clone())?;
    base64.set("decode", decode.clone())?;
    base64.set_readonly(true);
    globals.set("base64", base64.clone())?;
    for name in ["base64encode", "base64_encode"] {
        globals.set(name, encode.clone())?;
    }
    for name in ["base64decode", "base64_decode"] {
        globals.set(name, decode.clone())?;
    }

    let crypt = lua.create_table()?;
    crypt.set("base64", base64)?;
    for name in ["base64encode", "base64_encode"] {
        crypt.set(name, encode.clone())?;
    }
    for name in ["base64decode", "base64_decode"] {
        crypt.set(name, decode.clone())?;
    }

    let hex_encode = lua.create_function(|lua, input: LuaString| {
        lua.create_string(hex_encode_bounded(input.as_bytes().as_ref())?)
    })?;
    super::super::closures::mark_executor_closure(lua, &hex_encode)?;
    let hex_decode = lua.create_function(|lua, input: LuaString| {
        lua.create_string(hex_decode_bounded(input.as_bytes().as_ref())?)
    })?;
    super::super::closures::mark_executor_closure(lua, &hex_decode)?;
    let hex_table = lua.create_table()?;
    hex_table.set("encode", hex_encode.clone())?;
    hex_table.set("decode", hex_decode.clone())?;
    hex_table.set_readonly(true);
    crypt.set("hex", hex_table)?;
    for name in ["hexencode", "hex_encode"] {
        crypt.set(name, hex_encode.clone())?;
    }
    for name in ["hexdecode", "hex_decode"] {
        crypt.set(name, hex_decode.clone())?;
    }

    let set_crypt_fn = |name: &str, func: Function| -> mlua::Result<Function> {
        super::super::closures::mark_executor_closure(lua, &func)?;
        crypt.set(name, func.clone())?;
        Ok(func)
    };

    set_crypt_fn(
        "hash",
        lua.create_function(
            |lua, (input, algorithm): (LuaString, Option<String>)| {
                let algo = algorithm
                    .as_deref()
                    .unwrap_or("sha256")
                    .trim()
                    .to_ascii_lowercase();
                let output = digest(&algo, input.as_bytes().as_ref())?;
                lua.create_string(hex(&output))
            },
        )?,
    )?;
    let hmac_fn = set_crypt_fn(
        "hmac",
        lua.create_function(
            |lua, (input, key, algorithm): (LuaString, LuaString, Option<String>)| {
                let algo = algorithm.as_deref().unwrap_or("sha256");
                let mac = hmac(algo, key.as_bytes().as_ref(), input.as_bytes().as_ref())?;
                lua.create_string(hex(&mac))
            },
        )?,
    )?;
    globals.set("hmac", hmac_fn)?;

    set_crypt_fn(
        "pbkdf2",
        lua.create_function(
            |lua,
             (password, salt, iterations, key_length, algorithm): (
                LuaString,
                LuaString,
                Option<Value>,
                Option<Value>,
                Option<String>,
            )| {
                let iterations = match iterations {
                    None | Some(Value::Nil) => DEFAULT_PBKDF2_ITERATIONS,
                    Some(v) => bounded_usize(v, 1, MAX_PBKDF2_ITERATIONS, "PBKDF2 iterations")?,
                };
                let key_length = match key_length {
                    None | Some(Value::Nil) => DEFAULT_PBKDF2_KEY_LEN,
                    Some(v) => bounded_usize(v, 1, MAX_PBKDF2_KEY_LEN, "PBKDF2 key length")?,
                };
                let algo = algorithm.as_deref().unwrap_or("sha256");
                let derived = pbkdf2(
                    password.as_bytes().as_ref(),
                    salt.as_bytes().as_ref(),
                    iterations,
                    key_length,
                    algo,
                )?;
                lua.create_string(derived)
            },
        )?,
    )?;

    set_crypt_fn(
        "derive",
        lua.create_function(
            |lua,
             (secret, length, salt, iterations, algorithm): (
                LuaString,
                Value,
                Option<LuaString>,
                Option<Value>,
                Option<String>,
            )| {
                let key_length =
                    bounded_usize(length, 1, MAX_PBKDF2_KEY_LEN, "derived key length")?;
                let iterations = match iterations {
                    None | Some(Value::Nil) => DEFAULT_PBKDF2_ITERATIONS,
                    Some(v) => bounded_usize(v, 1, MAX_PBKDF2_ITERATIONS, "PBKDF2 iterations")?,
                };
                let salt_bytes = salt
                    .as_ref()
                    .map(|s| s.as_bytes())
                    .map(|b| b.as_ref().to_vec())
                    .unwrap_or_default();
                let algo = algorithm.as_deref().unwrap_or("sha256");
                let derived = pbkdf2(
                    secret.as_bytes().as_ref(),
                    &salt_bytes,
                    iterations,
                    key_length,
                    algo,
                )?;
                lua.create_string(derived)
            },
        )?,
    )?;

    let encode_for_bytes = encode.clone();
    set_crypt_fn(
        "generatebytes",
        lua.create_function(move |lua, size: usize| {
            if size > MAX_RANDOM_BYTES {
                return Err(error("random byte count must be 0..131072"));
            }
            let raw = secure_bytes(size)?;
            encode_for_bytes.call::<LuaString>(lua.create_string(raw)?)
        })?,
    )?;
    let encode_for_key = encode.clone();
    set_crypt_fn(
        "generatekey",
        lua.create_function(move |lua, ()| {
            let raw = secure_bytes(32)?;
            encode_for_key.call::<LuaString>(lua.create_string(raw)?)
        })?,
    )?;

    let decode_for_encrypt = decode.clone();
    let encode_for_encrypt = encode.clone();
    set_crypt_fn(
        "encrypt",
        lua.create_function(
            move |lua,
                  (input, encoded_key, encoded_iv, mode): (
                LuaString,
                String,
                Option<String>,
                Option<String>,
            )| {
                if input.as_bytes().len() > MAX_CRYPTO_INPUT {
                    return Err(error("crypt input exceeds 256 KiB"));
                }
                let key = decode_for_encrypt.call::<LuaString>(encoded_key)?;
                let key = key.as_bytes();
                if !matches!(key.len(), 16 | 24 | 32) {
                    return Err(error("AES key must decode to 16, 24, or 32 bytes"));
                }
                let (mode_name, iv_size, _) = cipher_mode(mode.as_deref())?;
                let decoded_iv = encoded_iv
                    .map(|value| decode_for_encrypt.call::<LuaString>(value))
                    .transpose()?;
                let iv_bytes = decoded_iv
                    .as_ref()
                    .map(|value| value.as_bytes().as_ref().to_vec())
                    .unwrap_or_default();
                let iv = normalize_iv(&iv_bytes, iv_size, true)?;
                let encrypted = aes_crypt(
                    input.as_bytes().as_ref(),
                    key.as_ref(),
                    &iv,
                    mode_name,
                    false,
                )?;
                let encoded_ciphertext: LuaString =
                    encode_for_encrypt.call(lua.create_string(encrypted)?)?;
                let encoded_iv: LuaString = encode_for_encrypt.call(lua.create_string(iv)?)?;
                Ok((encoded_ciphertext, encoded_iv))
            },
        )?,
    )?;

    let decode_for_decrypt = decode;
    set_crypt_fn(
        "decrypt",
        lua.create_function(
            move |lua,
                  (encoded_input, encoded_key, encoded_iv, mode): (
                String,
                String,
                Option<String>,
                Option<String>,
            )| {
                let input = decode_for_decrypt.call::<LuaString>(encoded_input)?;
                let key = decode_for_decrypt.call::<LuaString>(encoded_key)?;
                let key = key.as_bytes();
                if !matches!(key.len(), 16 | 24 | 32) {
                    return Err(error("AES key must decode to 16, 24, or 32 bytes"));
                }
                let (mode_name, iv_size, _) = cipher_mode(mode.as_deref())?;
                let decoded_iv = encoded_iv
                    .map(|value| decode_for_decrypt.call::<LuaString>(value))
                    .transpose()?;
                let iv_bytes = decoded_iv
                    .as_ref()
                    .map(|value| value.as_bytes().as_ref().to_vec())
                    .unwrap_or_default();
                let iv = normalize_iv(&iv_bytes, iv_size, false)?;
                let decrypted = aes_crypt(
                    input.as_bytes().as_ref(),
                    key.as_ref(),
                    &iv,
                    mode_name,
                    true,
                )?;
                lua.create_string(decrypted)
            },
        )?,
    )?;
    crypt.set_readonly(true);
    globals.set("crypt", crypt)?;
    Ok(())
}

/// Installs local host crypto and the legacy VM timing/GC aliases.
pub(super) fn install(
    lua: &Lua,
    globals: &Table,
    encode: Function,
    decode: Function,
) -> mlua::Result<()> {
    let now = lua.create_function(|_, ()| {
        let seconds = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_err(mlua::Error::external)?
            .as_secs_f64();
        Ok(seconds)
    })?;
    globals.set("tick", now)?;
    // `time()` is seconds since the VM started, unlike epoch-based `tick()`.
    // It must be monotonic and start near zero for interval comparisons.
    let started = std::time::Instant::now();
    globals.set(
        "time",
        lua.create_function(move |_, ()| Ok(started.elapsed().as_secs_f64()))?,
    )?;
    globals.set(
        "collectgarbage",
        lua.create_function(|lua, option: String| {
            if option != "count" {
                return Err(error("collectgarbage only supports the count option"));
            }
            let whole_kib = unsafe { mlua::ffi::lua_gc(lua.state(), mlua::ffi::LUA_GCCOUNT, 0) };
            let remainder = unsafe { mlua::ffi::lua_gc(lua.state(), mlua::ffi::LUA_GCCOUNTB, 0) };
            Ok(whole_kib as f64 + remainder as f64 / 1024.0)
        })?,
    )?;
    install_crypt(lua, globals, encode, decode)
}

#[cfg(test)]
#[path = "source_crypto_tests.rs"]
mod tests;
