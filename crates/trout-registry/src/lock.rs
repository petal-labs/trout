//! Exclusive lock files shared by processes and threads, and unique temporary names.
//!
//! A lock is a file created with `create_new` holding the owner's pid and a nonce. It is
//! removed on drop only while it still holds that token, so a lock taken over after it went
//! stale is never removed by its former owner.

use std::fs;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use crate::error::{ErrorKind, RegistryError, Result};

/// A lock file older than this belongs to a process that died; it is taken over.
const STALE_AFTER: Duration = Duration::from_secs(10 * 60);
/// How long to wait. Longer than the stale timeout, so a stale lock is always taken over
/// before giving up.
const WAIT: Duration = Duration::from_secs(11 * 60);
const POLL: Duration = Duration::from_millis(25);

static UNIQUE: AtomicU64 = AtomicU64::new(0);

/// A name no other process or thread uses: pid, time and a counter.
pub(crate) fn unique_name() -> String {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let n = UNIQUE.fetch_add(1, Ordering::Relaxed);
    format!("{}-{nanos}-{n}", std::process::id())
}

fn io_err(what: &str, path: &Path, e: std::io::Error) -> RegistryError {
    RegistryError::new(
        ErrorKind::State,
        format!("cannot {what} `{}`: {e}", path.display()),
    )
}

/// An exclusive lock file, released when dropped.
pub(crate) struct LockFile {
    path: PathBuf,
    token: String,
}

impl LockFile {
    /// Waits, with bounded retries, until `path` can be created exclusively.
    pub(crate) fn acquire(path: &Path) -> Result<Self> {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).map_err(|e| io_err("create", parent, e))?;
        }
        let token = format!("{}\n", unique_name());
        let deadline = Instant::now() + WAIT;
        loop {
            match fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(path)
            {
                Ok(mut f) => {
                    if let Err(e) = f.write_all(token.as_bytes()) {
                        drop(f);
                        // Never leave an ownerless lock behind for others to wait on.
                        let _ = fs::remove_file(path);
                        return Err(io_err("write lock", path, e));
                    }
                    return Ok(Self {
                        path: path.to_path_buf(),
                        token,
                    });
                }
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                    if is_stale(path) {
                        let _ = fs::remove_file(path);
                        continue;
                    }
                    if Instant::now() >= deadline {
                        return Err(RegistryError::new(
                            ErrorKind::State,
                            format!("timed out waiting for the lock `{}`", path.display()),
                        ));
                    }
                    std::thread::sleep(POLL);
                }
                Err(e) => return Err(io_err("create lock", path, e)),
            }
        }
    }
}

fn is_stale(path: &Path) -> bool {
    fs::metadata(path)
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| t.elapsed().ok())
        .is_some_and(|age| age > STALE_AFTER)
}

impl Drop for LockFile {
    fn drop(&mut self) {
        if fs::read_to_string(&self.path).is_ok_and(|t| t == self.token) {
            let _ = fs::remove_file(&self.path);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exclusive_and_released_only_by_owner() {
        let dir = std::env::temp_dir().join(format!("trout-lock-{}", unique_name()));
        let path = dir.join(".lock");
        let a = LockFile::acquire(&path).unwrap();
        assert!(path.exists());
        // Another owner took the lock over: dropping `a` must leave it in place.
        fs::write(&path, "someone else\n").unwrap();
        drop(a);
        assert!(path.exists());
        fs::remove_file(&path).unwrap();
        let b = LockFile::acquire(&path).unwrap();
        drop(b);
        assert!(!path.exists());
        fs::remove_dir_all(&dir).unwrap();
    }
}
