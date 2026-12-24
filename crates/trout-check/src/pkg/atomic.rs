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

/// The file to replace: `path`, or the existing file a symlink at `path` resolves to when
/// that file's directory is inside the directory holding the link.
fn write_target(path: &Path) -> io::Result<PathBuf> {
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_symlink() => {}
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
