//! Advisory design locks for files in shared or synced folders.
//!
//! While an app has a design open it keeps a small JSON file beside it,
//! `.~<file>.rcad.lock`, naming the process and when it last refreshed it.
//! A lock not refreshed for [`STALE_SECS`] belongs to an app that crashed or
//! lost its connection, so it is ignored instead of blocking anyone. The lock
//! is advisory: a folder that cannot hold one still opens the design.
//!
//! The app holds its locks in a process-wide registry and releases them on
//! exit ([`release_all`]); a lock left by a crash goes stale by time.

use std::path::{Path, PathBuf};
use std::sync::Mutex;

use serde::{Deserialize, Serialize};

/// How often an open design's lock is refreshed.
pub const REFRESH_SECS: i64 = 60;
/// A lock not refreshed for this long belongs to an app that is gone.
pub const STALE_SECS: i64 = 3 * REFRESH_SECS;

/// What a lock file holds.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct LockInfo {
    /// The process that holds the lock.
    pub pid: u32,
    /// When the design was opened (Unix seconds).
    pub opened_at: i64,
    /// When the lock was last refreshed (Unix seconds).
    pub refreshed_at: i64,
    /// The computer's name, when the environment names it.
    pub computer: String,
    /// The user's name, when the environment names it.
    pub user: String,
    /// The application version.
    pub app_version: String,
}

/// The state of a design's lock.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LockStatus {
    /// No lock file.
    Free,
    /// A live lock, held by another process (or this one).
    Live(LockInfo),
    /// A lock whose refresher stopped; it may be removed.
    Stale(LockInfo),
    /// A lock file that cannot be parsed; treat it as stale.
    Unreadable,
}

/// The lock file beside `file`: `.~<name>.rcad.lock`.
pub fn lock_path(file: &Path) -> PathBuf {
    let name = file
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    file.with_file_name(format!(".~{name}.rcad.lock"))
}

fn now() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

fn env_name(keys: &[&str]) -> String {
    keys.iter()
        .find_map(|key| std::env::var(key).ok().filter(|v| !v.is_empty()))
        .unwrap_or_default()
}

fn ours() -> LockInfo {
    let now = now();
    LockInfo {
        pid: std::process::id(),
        opened_at: now,
        refreshed_at: now,
        computer: env_name(&["COMPUTERNAME", "HOSTNAME"]),
        user: env_name(&["USER", "USERNAME"]),
        app_version: env!("CARGO_PKG_VERSION").to_string(),
    }
}

fn write(file: &Path, info: &LockInfo) -> Result<(), String> {
    let path = lock_path(file);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    }
    let bytes = serde_json::to_vec(info).map_err(|e| e.to_string())?;
    product_kit_atomic_write(&path, &bytes)
}

// The native writer replaces the file atomically; the browser has no
// `crate::atomic` (and no local designs to lock), so it uses the stub.
#[cfg(not(target_family = "wasm"))]
fn product_kit_atomic_write(path: &Path, bytes: &[u8]) -> Result<(), String> {
    crate::atomic::write(path, bytes).map_err(|e| e.to_string())
}

#[cfg(target_family = "wasm")]
fn product_kit_atomic_write(path: &Path, bytes: &[u8]) -> Result<(), String> {
    std::fs::write(path, bytes).map_err(|e| e.to_string())
}

/// The state of the lock beside `file`.
pub fn inspect(file: &Path) -> LockStatus {
    let path = lock_path(file);
    let Ok(bytes) = std::fs::read(&path) else {
        return LockStatus::Free;
    };
    let Ok(info) = serde_json::from_slice::<LockInfo>(&bytes) else {
        return LockStatus::Unreadable;
    };
    if now() - info.refreshed_at > STALE_SECS {
        LockStatus::Stale(info)
    } else {
        LockStatus::Live(info)
    }
}

/// Why a lock could not be taken.
#[derive(Debug)]
pub enum AcquireError {
    /// Another live process holds it.
    Held(LockInfo),
    /// The lock file could not be written (a read-only folder, a full disk).
    /// The design can still be edited; the lock is advisory.
    Io(String),
}

/// A lock this process holds.
#[derive(Clone, Debug)]
pub struct Guard {
    /// The design file the lock is beside.
    pub file: PathBuf,
    /// What the lock file says.
    pub info: LockInfo,
}

impl Guard {
    /// Refresh the lock's timestamp.
    pub fn refresh(&self) {
        let mut info = self.info.clone();
        info.refreshed_at = now();
        let _ = write(&self.file, &info);
    }

    /// Remove the lock file if it is still this process's.
    pub fn release(&self) {
        let path = lock_path(&self.file);
        let Ok(bytes) = std::fs::read(&path) else {
            return;
        };
        let Ok(info) = serde_json::from_slice::<LockInfo>(&bytes) else {
            return;
        };
        if info.pid == self.info.pid && info.opened_at == self.info.opened_at {
            let _ = std::fs::remove_file(path);
        }
    }
}

static HELD: Mutex<Vec<Guard>> = Mutex::new(Vec::new());

/// Take the lock beside `file`, or return the live lock another process holds.
/// A stale or unreadable lock is replaced.
pub fn acquire(file: &Path) -> Result<Guard, AcquireError> {
    match inspect(file) {
        LockStatus::Live(info) if info.pid != std::process::id() => {
            return Err(AcquireError::Held(info));
        }
        _ => {}
    }
    let info = ours();
    write(file, &info).map_err(AcquireError::Io)?;
    let guard = Guard {
        file: file.to_path_buf(),
        info,
    };
    if let Ok(mut held) = HELD.lock() {
        held.push(guard.clone());
    }
    Ok(guard)
}

/// Refresh every lock this process holds (the app's periodic tick).
pub fn refresh_all() {
    let guards: Vec<Guard> = match HELD.lock() {
        Ok(held) => held.clone(),
        Err(poisoned) => poisoned.into_inner().clone(),
    };
    for guard in guards {
        guard.refresh();
    }
}

/// Release every lock this process holds (the app's exit path).
pub fn release_all() {
    let guards: Vec<Guard> = match HELD.lock() {
        Ok(mut held) => held.drain(..).collect(),
        Err(poisoned) => poisoned.into_inner().drain(..).collect(),
    };
    for guard in guards {
        guard.release();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_file(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "rcad_design_lock_{tag}_{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir.join("part.rcad")
    }

    #[test]
    fn a_lock_is_live_until_it_goes_stale() {
        let file = temp_file("live");
        let guard = acquire(&file).expect("first lock");
        assert!(matches!(inspect(&file), LockStatus::Live(_)));
        // Another process sees it live.
        let other = LockInfo {
            pid: 999_999,
            opened_at: now(),
            refreshed_at: now(),
            computer: "other".into(),
            user: "other".into(),
            app_version: "0".into(),
        };
        write(&file, &other).unwrap();
        assert!(acquire(&file).is_err());
        // A stale lock is replaced.
        let mut stale = other;
        stale.refreshed_at = now() - STALE_SECS - 1;
        write(&file, &stale).unwrap();
        assert!(matches!(inspect(&file), LockStatus::Stale(_)));
        assert!(acquire(&file).is_ok());
        guard.release();
        let _ = std::fs::remove_dir_all(file.parent().unwrap());
    }

    #[test]
    fn release_removes_only_our_lock() {
        let file = temp_file("release");
        let guard = acquire(&file).expect("lock");
        guard.release();
        assert!(matches!(inspect(&file), LockStatus::Free));
        let _ = std::fs::remove_dir_all(file.parent().unwrap());
    }
}
