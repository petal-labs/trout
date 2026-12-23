//! Atomic file replacement for `trout.toml` and `trout.lock`.

use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

/// Replaces `path` with `contents` atomically: the bytes go to a temporary file in the same
/// directory, which is flushed to disk and then renamed over the file. Readers see either
/// the old file or the new one, never a partial write. The temporary file is removed on
/// failure.
///
/// - An existing file keeps its permissions: the temporary file is created with them.
/// - When `path` is a symlink, the file it points to is replaced and the link is kept. A
///   dangling link is written through to the path it names.
/// - On unix the directory is then flushed so the rename is durable. A failure of that
///   flush is ignored: the rename has already taken effect, so the write did happen.
pub fn write_atomic(path: &Path, contents: &[u8]) -> io::Result<()> {
    let target = write_target(path)?;
    let existing = match fs::metadata(&target) {
        Ok(meta) => Some(meta.permissions()),
        Err(e) if e.kind() == io::ErrorKind::NotFound => None,
        Err(e) => return Err(e),
    };
    let tmp = temp_path(&target)?;
    let result = (|| {
        let mut file = create_temp(&tmp, existing.as_ref())?;
        file.write_all(contents)?;
        file.sync_all()?;
        fs::rename(&tmp, &target)
    })();
    if result.is_err() {
        let _ = fs::remove_file(&tmp);
        return result;
    }
    let _ = sync_parent(&target);
    Ok(())
}

/// Creates the temporary file, with the replaced file's permissions when there is one.
fn create_temp(tmp: &Path, perms: Option<&fs::Permissions>) -> io::Result<fs::File> {
    let mut opts = fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    if let Some(perms) = perms {
        use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
        opts.mode(perms.mode());
    }
    let file = opts.open(tmp)?;
    // The creation mode is narrowed by the umask; set it exactly before any byte is written.
    if let Some(perms) = perms {
        file.set_permissions(perms.clone())?;
    }
    Ok(file)
}

/// The file to replace: `path`, or the path a symlink at `path` finally names (followed
/// link by link, each relative target resolved against its link's directory).
fn write_target(path: &Path) -> io::Result<PathBuf> {
    let mut cur = path.to_path_buf();
    for _ in 0..40 {
        match fs::symlink_metadata(&cur) {
            Ok(meta) if meta.file_type().is_symlink() => {
                let next = fs::read_link(&cur)?;
                cur = if next.is_absolute() {
                    next
                } else {
                    cur.parent().unwrap_or_else(|| Path::new(".")).join(next)
                };
            }
            _ => return Ok(cur),
        }
    }
    Err(io::Error::other(format!(
        "too many levels of symbolic links at `{}`",
        path.display()
    )))
}

#[cfg(unix)]
fn sync_parent(path: &Path) -> io::Result<()> {
    let parent = match path.parent() {
        Some(p) if !p.as_os_str().is_empty() => p,
        _ => Path::new("."),
    };
    fs::File::open(parent)?.sync_all()
}

#[cfg(not(unix))]
fn sync_parent(_path: &Path) -> io::Result<()> {
    Ok(())
}

/// `.<name>.tmp-<pid>-<n>` next to `path`.
fn temp_path(path: &Path) -> io::Result<PathBuf> {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let name = path.file_name().ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("`{}` names no file", path.display()),
        )
    })?;
    let n = COUNTER.fetch_add(1, Ordering::Relaxed);
    let tmp_name = format!(".{}.tmp-{}-{n}", name.to_string_lossy(), std::process::id());
    Ok(path.with_file_name(tmp_name))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fresh(label: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("trout-atomic-{label}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn names(dir: &Path) -> Vec<String> {
        let mut v: Vec<String> = fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        v.sort();
        v
    }

    #[test]
    fn replaces_the_file_and_leaves_no_temp_file() {
        let dir = fresh("replace");
        let path = dir.join("trout.lock");
        fs::write(&path, b"old").unwrap();
        write_atomic(&path, b"new").unwrap();
        assert_eq!(fs::read(&path).unwrap(), b"new");
        assert_eq!(names(&dir), vec!["trout.lock".to_string()]);

        // A failed rename (the target is a directory) removes the temporary file.
        let blocked = dir.join("blocked");
        fs::create_dir_all(blocked.join("inner")).unwrap();
        assert!(write_atomic(&blocked, b"x").is_err());
        assert_eq!(
            names(&dir),
            vec!["blocked".to_string(), "trout.lock".to_string()]
        );
        fs::remove_dir_all(&dir).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn keeps_permissions_and_writes_through_symlinks() {
        use std::os::unix::fs::{PermissionsExt, symlink};
        let dir = fresh("perms");
        let real = dir.join("real.toml");
        fs::write(&real, b"old").unwrap();
        fs::set_permissions(&real, fs::Permissions::from_mode(0o640)).unwrap();
        let link = dir.join("trout.toml");
        symlink(&real, &link).unwrap();

        write_atomic(&link, b"new").unwrap();
        assert!(
            fs::symlink_metadata(&link)
                .unwrap()
                .file_type()
                .is_symlink(),
            "the symlink was replaced"
        );
        assert_eq!(fs::read(&real).unwrap(), b"new");
        assert_eq!(
            fs::metadata(&real).unwrap().permissions().mode() & 0o777,
            0o640
        );
        assert_eq!(
            names(&dir),
            vec!["real.toml".to_string(), "trout.toml".to_string()]
        );

        // A dangling relative link is written through to the path it names.
        let dangling = dir.join("trout.lock");
        symlink("sub/../made.lock", &dangling).unwrap();
        fs::create_dir_all(dir.join("sub")).unwrap();
        write_atomic(&dangling, b"lock").unwrap();
        assert!(
            fs::symlink_metadata(&dangling)
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert_eq!(fs::read(dir.join("made.lock")).unwrap(), b"lock");
        fs::remove_dir_all(&dir).unwrap();
    }
}
