//! The account vault. The whole vault file is AES-256-GCM encrypted; its
//! random 256-bit key lives in the OS key store (the macOS Keychain, or the
//! Windows Credential Manager), never on disk. A copied `vault.bin` is
//! unreadable without this user's key-store item. Cookies never leave the
//! backend except in a one-launch private handoff file for a worker.
use crate::util;
use aes_gcm::{
    aead::{Aead, KeyInit},
    Aes256Gcm, Nonce,
};
use base64::{engine::general_purpose::STANDARD as B64, Engine};
use rand::RngCore;
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::{fs, path::{Path, PathBuf}};

const KEYCHAIN_SERVICE: &str = "wtf.rove.desktop";
const KEYCHAIN_ACCOUNT: &str = "vault-key";
const MAGIC: &[u8; 5] = b"RVLT1";

/// Where the vault key lives, as people know it.
const KEY_STORE: &str = if cfg!(windows) { "Windows Credential Manager" } else if cfg!(target_os = "macos") { "Keychain" } else { "system key store" };

#[derive(Serialize, Deserialize, Clone, Default)]
pub struct Account {
    pub id: String,
    pub user_id: u64,
    pub name: String,
    pub display_name: String,
    #[serde(default)]
    pub alias: String,
    #[serde(default)]
    pub note: String,
    #[serde(default)]
    pub group: String,
    #[serde(default)]
    pub color: String,
    #[serde(default)]
    pub favorite: bool,
    #[serde(default)]
    pub order: i64,
    #[serde(default)]
    pub added_at: u64,
    #[serde(default)]
    pub checked_at: u64,
    /// "valid", "expired" or "unchecked".
    #[serde(default)]
    pub status: String,
    #[serde(default)]
    pub robux: Option<i64>,
    pub cookie: String,
    /// SOCKS5 proxy for this account (canonical `socks5h://` URL, may hold a
    /// password), or empty for a direct connection. Encrypted with the vault.
    #[serde(default)]
    pub proxy: String,
}

impl Account {
    /// The account's proxy, if it has one. A stored value that no longer
    /// parses is an error, not "direct", so a launch can't silently go direct.
    pub fn proxy_config(&self) -> Result<Option<crate::socks5::ProxyConfig>, String> {
        if self.proxy.is_empty() {
            return Ok(None);
        }
        crate::socks5::ProxyConfig::parse(&self.proxy)
            .map(Some)
            .map_err(|e| format!("{}'s proxy is invalid: {e}", self.display_name))
    }
}

/// What the interface sees: everything except the cookie.
#[derive(Serialize, Clone)]
pub struct AccountView {
    pub id: String,
    pub user_id: u64,
    pub name: String,
    pub display_name: String,
    pub alias: String,
    pub note: String,
    pub group: String,
    pub color: String,
    pub favorite: bool,
    pub order: i64,
    pub added_at: u64,
    pub checked_at: u64,
    pub status: String,
    pub robux: Option<i64>,
    /// `host:port` of the account's proxy (never the password), or empty.
    pub proxy: String,
    pub proxy_auth: bool,
}

impl From<&Account> for AccountView {
    fn from(a: &Account) -> Self {
        let proxy = a.proxy_config().ok().flatten();
        Self {
            proxy: proxy.as_ref().map(|p| p.redacted()).unwrap_or_else(|| {
                if a.proxy.is_empty() { String::new() } else { "invalid proxy".into() }
            }),
            proxy_auth: proxy.as_ref().is_some_and(|p| p.has_auth()),
            id: a.id.clone(),
            user_id: a.user_id,
            name: a.name.clone(),
            display_name: a.display_name.clone(),
            alias: a.alias.clone(),
            note: a.note.clone(),
            group: a.group.clone(),
            color: a.color.clone(),
            favorite: a.favorite,
            order: a.order,
            added_at: a.added_at,
            checked_at: a.checked_at,
            status: a.status.clone(),
            robux: a.robux,
        }
    }
}

pub struct Vault {
    path: PathBuf,
    key: [u8; 32],
    pub accounts: Vec<Account>,
}

impl Vault {
    pub fn open(dir: &Path) -> Result<Self, String> {
        let key = keychain_key()?;
        let path = dir.join("vault.bin");
        let accounts = if path.exists() {
            let blob = fs::read(&path).map_err(|e| format!("Could not read the vault: {e}"))?;
            let plain = decrypt(&key, &blob)?;
            let value: serde_json::Value = serde_json::from_slice(&plain)
                .map_err(|_| "The vault is damaged".to_owned())?;
            serde_json::from_value(value["accounts"].clone()).unwrap_or_default()
        } else {
            Vec::new()
        };
        Ok(Self { path, key, accounts })
    }

    pub fn save(&self) -> Result<(), String> {
        let plain = serde_json::to_vec(&json!({"version": 1, "accounts": self.accounts}))
            .map_err(|e| e.to_string())?;
        util::write_private_atomic(&self.path, &encrypt(&self.key, &plain)?)
    }

    pub fn views(&self) -> Vec<AccountView> {
        let mut list: Vec<AccountView> = self.accounts.iter().map(AccountView::from).collect();
        list.sort_by(|a, b| a.order.cmp(&b.order).then(a.added_at.cmp(&b.added_at)));
        list
    }

    pub fn get(&self, id: &str) -> Option<&Account> {
        self.accounts.iter().find(|a| a.id == id)
    }

    pub fn get_mut(&mut self, id: &str) -> Option<&mut Account> {
        self.accounts.iter_mut().find(|a| a.id == id)
    }

    pub fn next_order(&self) -> i64 {
        self.accounts.iter().map(|a| a.order).max().unwrap_or(0) + 1
    }
}

fn keychain_key() -> Result<[u8; 32], String> {
    let entry = keyring::Entry::new(KEYCHAIN_SERVICE, KEYCHAIN_ACCOUNT)
        .map_err(|e| format!("The {KEY_STORE} is unavailable: {e}"))?;
    match entry.get_password() {
        Ok(encoded) => {
            let bytes = B64
                .decode(encoded.trim())
                .map_err(|_| format!("The vault key in the {KEY_STORE} is damaged"))?;
            bytes
                .try_into()
                .map_err(|_| format!("The vault key in the {KEY_STORE} is damaged"))
        }
        Err(keyring::Error::NoEntry) => {
            let mut key = [0u8; 32];
            rand::rngs::OsRng.fill_bytes(&mut key);
            entry
                .set_password(&B64.encode(key))
                .map_err(|e| format!("Could not store the vault key in the {KEY_STORE}: {e}"))?;
            Ok(key)
        }
        Err(e) => Err(format!("{KEY_STORE} access was refused: {e}")),
    }
}

fn encrypt(key: &[u8; 32], plain: &[u8]) -> Result<Vec<u8>, String> {
    let cipher = Aes256Gcm::new_from_slice(key).map_err(|e| e.to_string())?;
    let mut nonce = [0u8; 12];
    rand::rngs::OsRng.fill_bytes(&mut nonce);
    let sealed = cipher
        .encrypt(Nonce::from_slice(&nonce), plain)
        .map_err(|_| "Could not encrypt the vault".to_owned())?;
    let mut out = Vec::with_capacity(MAGIC.len() + 12 + sealed.len());
    out.extend_from_slice(MAGIC);
    out.extend_from_slice(&nonce);
    out.extend_from_slice(&sealed);
    Ok(out)
}

fn decrypt(key: &[u8; 32], blob: &[u8]) -> Result<Vec<u8>, String> {
    if blob.len() < MAGIC.len() + 12 + 16 || &blob[..MAGIC.len()] != MAGIC {
        return Err("The vault file is not a Rove vault".into());
    }
    let cipher = Aes256Gcm::new_from_slice(key).map_err(|e| e.to_string())?;
    let nonce = &blob[MAGIC.len()..MAGIC.len() + 12];
    cipher
        .decrypt(Nonce::from_slice(nonce), &blob[MAGIC.len() + 12..])
        .map_err(|_| format!("The vault could not be unlocked with this computer's {KEY_STORE} key"))
}

/// Proxies for `count` accounts from pasted lines (one proxy per line), in
/// order, cycling when there are fewer proxies than accounts. No lines means
/// "direct" for all. Any bad line rejects the whole paste.
pub fn assign_proxies(count: usize, lines: &[String]) -> Result<Vec<String>, String> {
    let mut proxies = Vec::new();
    for (index, line) in lines.iter().enumerate() {
        if line.trim().is_empty() {
            continue;
        }
        let proxy = crate::socks5::ProxyConfig::parse(line).map_err(|e| format!("Line {}: {e}", index + 1))?;
        proxies.push(proxy.to_url());
    }
    if proxies.is_empty() {
        return Ok(vec![String::new(); count]);
    }
    Ok((0..count).map(|i| proxies[i % proxies.len()].clone()).collect())
}

/// Accept the usual shapes people paste: a bare value, `.ROBLOSECURITY=…`,
/// quoted, or a whole `name=value; …` cookie line.
pub fn clean_cookie(raw: &str) -> Option<String> {
    let mut text = raw.trim().trim_matches('"').trim_matches('\'').trim();
    if let Some(start) = text.find(".ROBLOSECURITY=") {
        text = &text[start + ".ROBLOSECURITY=".len()..];
        if let Some(end) = text.find(';') {
            text = &text[..end];
        }
    }
    let text = text.trim();
    (text.len() >= 100 && text.len() <= 4096 && !text.chars().any(|c| c.is_whitespace() || c.is_control()))
        .then(|| text.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// keyring quietly uses an in-memory mock when no native backend is
    /// compiled in: the vault would open once and be unreadable after a
    /// restart. Creating an entry doesn't touch the real key store.
    #[cfg(any(target_os = "macos", windows))]
    #[test]
    fn the_vault_key_lives_in_the_os_key_store_not_a_mock() {
        let entry = keyring::Entry::new(KEYCHAIN_SERVICE, KEYCHAIN_ACCOUNT).unwrap();
        assert!(!entry.get_credential().is::<keyring::mock::MockCredential>());
    }

    #[test]
    fn round_trip_and_tamper() {
        let key = [7u8; 32];
        let blob = encrypt(&key, b"hello").unwrap();
        assert_eq!(decrypt(&key, &blob).unwrap(), b"hello");
        let mut bad = blob.clone();
        *bad.last_mut().unwrap() ^= 1;
        assert!(decrypt(&key, &bad).is_err());
        assert!(decrypt(&[8u8; 32], &blob).is_err());
    }
    #[test]
    fn views_show_where_the_proxy_is_but_never_its_password() {
        let mut account = Account { display_name: "Alt".into(), ..Default::default() };
        let direct = AccountView::from(&account);
        assert_eq!((direct.proxy.as_str(), direct.proxy_auth), ("", false));
        account.proxy = "socks5h://alice:hunter2@10.0.0.1:1080".into();
        let view = AccountView::from(&account);
        assert_eq!((view.proxy.as_str(), view.proxy_auth), ("10.0.0.1:1080", true));
        assert!(!serde_json::to_string(&view).unwrap().contains("hunter2"));
        account.proxy = "http://not-socks:80".into();
        assert!(account.proxy_config().is_err(), "a broken stored proxy must not mean direct");
        assert_eq!(AccountView::from(&account).proxy, "invalid proxy");
    }

    #[test]
    fn proxies_are_assigned_in_order_and_cycle() {
        let lines: Vec<String> = ["1.1.1.1:1080", "", "host.example:9050:user:pw"].map(String::from).to_vec();
        let assigned = assign_proxies(3, &lines).unwrap();
        assert_eq!(assigned, ["socks5h://1.1.1.1:1080", "socks5h://user:pw@host.example:9050", "socks5h://1.1.1.1:1080"]);
        assert_eq!(assign_proxies(2, &[]).unwrap(), ["", ""]);
        assert_eq!(assign_proxies(2, &["  ".into()]).unwrap(), ["", ""]);
        let error = assign_proxies(1, &["1.1.1.1:1080".into(), "http://x:1".into()]).unwrap_err();
        assert!(error.starts_with("Line 2:"), "{error}");
    }

    #[test]
    fn vaults_saved_before_proxies_still_load() {
        let old = serde_json::json!({"id": "a", "user_id": 1, "name": "n", "display_name": "d", "cookie": "c"});
        let account: Account = serde_json::from_value(old).unwrap();
        assert!(account.proxy.is_empty());
    }

    #[test]
    fn cookie_shapes() {
        let value = format!("_|WARNING:-DO-NOT-SHARE-THIS.--{}", "A".repeat(200));
        assert_eq!(clean_cookie(&value).as_deref(), Some(value.as_str()));
        assert_eq!(clean_cookie(&format!(" \".ROBLOSECURITY={value}; path=/\" ")).as_deref(), Some(value.as_str()));
        assert!(clean_cookie("short").is_none());
        assert!(clean_cookie(&format!("{value} {value}")).is_none());
    }
}
