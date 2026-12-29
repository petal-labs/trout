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
/// - When `path` is a symlink to an existing file inside the link's own directory (or below
///   it), that file is replaced and the link is kept. A dangling link, or a link to a file
///   outside that directory, is refused: a project could otherwise ship
///   `trout.lock -> ~/.bashrc` and have a command overwrite it.
/// - On unix the directory is then flushed so the rename is durable. A failure of that
///   flush is ignored: the rename has already taken effect, so the write did happen.
pub fn write_atomic(path: &Path, contents: &[u8]) -> io::Result<()> {
    replace_with(path, true, |f| f.write_all(contents))
}

/// Guard explicit symlink inputs, retaining in-place writes and hard links on Unix.
/// Windows uses same-directory replacement so a sharing violation keeps the
/// original source intact. Source formatting does not require a lock's fsync.
pub fn write_formatted(path: &Path, contents: &[u8]) -> io::Result<()> {
    #[cfg(unix)]
    return fs::write(write_target(path)?, contents);
    #[cfg(not(unix))]
    replace_with(path, false, |f| f.write_all(contents))
}

fn replace_with(
    path: &Path,
    durable: bool,
    write: impl FnOnce(&mut fs::File) -> io::Result<()>,
) -> io::Result<()> {
    let target = write_target(path)?;
    let existing = match fs::metadata(&target) {
        Ok(meta) => Some(meta.permissions()),
        Err(e) if e.kind() == io::ErrorKind::NotFound => None,
        Err(e) => return Err(e),
    };
    #[cfg(windows)]
    if existing.as_ref().is_some_and(fs::Permissions::readonly) {
        return Err(io::ErrorKind::PermissionDenied.into());
    }
    let (tmp, mut file) = loop {
        let tmp = temp_path(&target)?;
        match create_temp(&tmp, existing.as_ref()) {
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
            other => break (tmp, other?),
        }
    };
    let written = (|| {
        // A restrictive umask may have narrowed the creation mode.
        if let Some(perms) = existing {
            file.set_permissions(perms)?;
        }
        write(&mut file)?;
        if durable {
            file.sync_all()?;
        }
        Ok(())
    })();
    drop(file);
    let result = written.and_then(|()| fs::rename(&tmp, &target));
    if result.is_err() {
        let _ = fs::remove_file(&tmp);
        return result;
    }
    if durable {
        let _ = sync_parent(&target);
    }
    Ok(())
}

/// Creates the temporary file, with the replaced file's permissions when there is one.
fn create_temp(tmp: &Path, perms: Option<&fs::Permissions>) -> io::Result<fs::File> {
    #[cfg(not(unix))]
    let _ = perms;
    let mut opts = fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    if let Some(perms) = perms {
        use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
        opts.mode(perms.mode());
    }
    opts.open(tmp)
}

/// The file to replace: `path`, or the existing file a symlink at `path` resolves to when
/// that file's directory is inside the directory holding the link.
fn write_target(path: &Path) -> io::Result<PathBuf> {
    match fs::symlink_metadata(path) {
        Ok(meta) if crate::paths::is_link(&meta) => {}
        _ => return Ok(path.to_path_buf()),
    }
    let target = fs::canonicalize(path).map_err(|e| {
        io::Error::new(
            e.kind(),
            format!(
                "refusing to write `{}`: it is a symlink whose target does not exist ({e})",
                path.display()
            ),
        )
    })?;
    let link_dir = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."))
        .canonicalize()?;
    let inside = target
        .parent()
        .is_some_and(|parent| parent.starts_with(&link_dir));
    if !inside {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!(
                "refusing to write `{}`: it is a symlink to `{}`, outside `{}`",
                path.display(),
                target.display(),
                link_dir.display()
            ),
        ));
    }
    Ok(target)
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
    let mut tmp_name = std::ffi::OsString::from(".");
    tmp_name.push(name);
    tmp_name.push(format!(".tmp-{}-{n}", std::process::id()));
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
    fn interrupted_write_discards_only_the_private_temp() {
        let dir = fresh("interrupted");
        let path = dir.join("trout.lock.spec");
        fs::write(&path, b"previous lock").unwrap();
        let failed = replace_with(&path, true, |f| {
            f.write_all(b"partial")?;
            Err(io::ErrorKind::Interrupted.into())
        });
        assert_eq!(failed.unwrap_err().kind(), io::ErrorKind::Interrupted);
        assert_eq!(fs::read(&path).unwrap(), b"previous lock");
        assert_eq!(names(&dir), ["trout.lock.spec"]);
        fs::remove_dir_all(dir).unwrap();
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

        // A link into a subdirectory of the project still works.
        fs::create_dir_all(dir.join("sub")).unwrap();
        fs::write(dir.join("sub/inner.lock"), b"old").unwrap();
        let inner = dir.join("trout.lock");
        symlink("sub/inner.lock", &inner).unwrap();
        write_atomic(&inner, b"lock").unwrap();
        assert_eq!(fs::read(dir.join("sub/inner.lock")).unwrap(), b"lock");
        fs::remove_dir_all(&dir).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn refuses_dangling_links_and_links_outside_the_directory() {
        use std::os::unix::fs::symlink;
        let base = fresh("escape");
        let project = base.join("project");
        fs::create_dir_all(&project).unwrap();

        // Dangling: the target is not created.
        let dangling = project.join("trout.lock");
        symlink("missing.lock", &dangling).unwrap();
        let err = write_atomic(&dangling, b"x").unwrap_err();
        assert!(err.to_string().contains("does not exist"), "{err}");
        assert!(!project.join("missing.lock").exists());
        fs::remove_file(&dangling).unwrap();

        // Outside the project directory: refused, the outside file is unchanged.
        let outside = base.join("bashrc");
        fs::write(&outside, b"precious").unwrap();
        let escape = project.join("trout.toml");
        symlink("../bashrc", &escape).unwrap();
        assert!(write_formatted(&escape, b"overwritten").is_err());
        let err = write_atomic(&escape, b"overwritten").unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("outside"), "{msg}");
        assert!(
            msg.contains("trout.toml") && msg.contains("bashrc"),
            "{msg}"
        );
        assert_eq!(fs::read(&outside).unwrap(), b"precious");
        assert_eq!(names(&project), vec!["trout.toml".to_string()]);
        fs::remove_dir_all(&base).unwrap();
    }
}
