//! Small filesystem and time helpers. Everything Rove writes holds account
//! data or scripts, so directories are owner-only and secret files are created
//! private and replaced atomically: mode 0700/0600 on unix, and on Windows the
//! worker's own ACL rules (current user, SYSTEM, administrators; nothing
//! inherited), so a cookie handoff passes the worker's check.
use std::{
    fs::{self, File},
    io::{self, Write},
    path::{Path, PathBuf},
    time::{SystemTime, UNIX_EPOCH},
};

pub fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// Create `dir` (and parents) and make it owner-only. On Windows an existing
/// `dir` that other users can read is refused rather than silently used.
pub fn private_dir(dir: &Path) -> Result<PathBuf, String> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::create_dir_all(dir).map_err(|e| format!("Could not create {}: {e}", dir.display()))?;
        fs::set_permissions(dir, fs::Permissions::from_mode(0o700))
            .map_err(|e| format!("Could not protect {}: {e}", dir.display()))?;
    }
    #[cfg(windows)]
    {
        if let Some(parent) = dir.parent() {
            fs::create_dir_all(parent).map_err(|e| format!("Could not create {}: {e}", parent.display()))?;
        }
        crate::windows_private::create_directory(dir)
            .map_err(|e| format!("Could not protect {}: {e}", dir.display()))?;
    }
    Ok(dir.to_path_buf())
}

/// A new file only this user can read. Fails if `path` exists, so it never
/// follows or overwrites something already there.
fn new_private_file(path: &Path) -> io::Result<File> {
    #[cfg(windows)]
    {
        crate::windows_private::create_file(path, false)
    }
    #[cfg(not(windows))]
    {
        let mut options = fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        options.open(path)
    }
}

/// Write a private file: a fresh private temporary file, then an atomic rename.
pub fn write_private_atomic(path: &Path, bytes: &[u8]) -> Result<(), String> {
    let tmp = path.with_extension(format!("tmp-{}", uuid::Uuid::new_v4().simple()));
    let result = (|| {
        let mut file = new_private_file(&tmp).map_err(|e| e.to_string())?;
        file.write_all(bytes).map_err(|e| e.to_string())?;
        file.sync_all().map_err(|e| e.to_string())?;
        // Closed first: Windows can't replace a file through an open handle.
        drop(file);
        fs::rename(&tmp, path).map_err(|e| e.to_string())
    })();
    if result.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    result.map_err(|e| format!("Could not save {}: {e}", path.display()))
}

/// Create a new private file that must not exist yet (used for one-launch handoffs).
pub fn create_private_file(path: &Path, bytes: &[u8]) -> Result<(), String> {
    let mut file = new_private_file(path).map_err(|e| format!("Could not prepare the sign-in handoff: {e}"))?;
    file.write_all(bytes)
        .and_then(|_| file.sync_all())
        .map_err(|e| format!("Could not prepare the sign-in handoff: {e}"))
}

pub fn read_json(path: &Path) -> Option<serde_json::Value> {
    let bytes = fs::read(path).ok()?;
    serde_json::from_slice(&bytes).ok()
}

pub fn write_json(path: &Path, value: &serde_json::Value) -> Result<(), String> {
    let bytes = serde_json::to_vec_pretty(value).map_err(|e| e.to_string())?;
    write_private_atomic(path, &bytes)
}

/// Deep-merge `patch` into `base` (objects merge, everything else replaces).
pub fn merge(base: &mut serde_json::Value, patch: &serde_json::Value) {
    match (base, patch) {
        (serde_json::Value::Object(base), serde_json::Value::Object(patch)) => {
            for (key, value) in patch {
                merge(base.entry(key.clone()).or_insert(serde_json::Value::Null), value);
            }
        }
        (base, patch) => *base = patch.clone(),
    }
}

#[cfg(all(test, windows))]
mod windows_tests {
    use super::*;
    use crate::windows_private;
    use std::io::Read;

    /// A folder that lets Everyone read whatever is created inside it, the
    /// way a shared or carelessly configured profile folder might.
    fn shared_parent() -> PathBuf {
        let dir = std::env::temp_dir().join(format!("rove-desktop-acl-{}", uuid::Uuid::new_v4().simple()));
        fs::create_dir_all(&dir).unwrap();
        let out = std::process::Command::new("icacls")
            .arg(&dir)
            .args(["/grant", "*S-1-1-0:(OI)(CI)R"])
            .output()
            .unwrap();
        assert!(out.status.success(), "icacls: {}", String::from_utf8_lossy(&out.stdout));
        dir
    }

    fn read_as_worker(path: &Path) -> String {
        let mut text = String::new();
        windows_private::open_read(path, 4096)
            .unwrap_or_else(|e| panic!("the worker would refuse {}: {e}", path.display()))
            .read_to_string(&mut text)
            .unwrap();
        text
    }

    #[test]
    fn handoff_files_pass_the_workers_private_file_check() {
        let parent = shared_parent();
        let data = private_dir(&parent.join("data")).unwrap();
        let handoff = private_dir(&data.join("handoff")).unwrap();
        let cookie = handoff.join("one.cookie");
        create_private_file(&cookie, b"synthetic-cookie").unwrap();
        assert_eq!(read_as_worker(&cookie), "synthetic-cookie");
        assert!(create_private_file(&cookie, b"again").is_err(), "a handoff must never overwrite");
        fs::remove_dir_all(parent).unwrap();
    }

    #[test]
    fn atomic_writes_replace_the_file_and_stay_private() {
        let parent = shared_parent();
        let data = private_dir(&parent.join("data")).unwrap();
        let vault = data.join("vault.bin");
        write_private_atomic(&vault, b"first").unwrap();
        write_private_atomic(&vault, b"second").unwrap();
        assert_eq!(read_as_worker(&vault), "second");
        let names: Vec<_> = fs::read_dir(&data).unwrap().map(|e| e.unwrap().file_name()).collect();
        assert_eq!(names, ["vault.bin"], "no temporary files left behind");
        fs::remove_dir_all(parent).unwrap();
    }

    #[test]
    fn an_existing_folder_other_users_can_read_is_refused() {
        let parent = shared_parent();
        let shared = parent.join("data");
        fs::create_dir(&shared).unwrap(); // inherits the Everyone grant
        assert!(private_dir(&shared).is_err());
        fs::remove_dir_all(parent).unwrap();
    }
}