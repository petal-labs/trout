//! Named temporary files retain a cleanup record for exactly the lifetime of
//! their ordinary file handle, including pool rollback and task cancellation.
use super::{FileLocation, FileTable, OPEN_CREATE_NEW, OPEN_READ, OPEN_WRITE, OpenFile};
use std::fs;
use std::io::{self, ErrorKind};
use std::path::{Path, PathBuf};

pub(super) const PRIVATE_TEMP: i64 = 64;

#[cfg(unix)]
use std::os::unix::fs::MetadataExt;

fn parent_of(path: &Path) -> &Path {
    path.parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."))
}

// Native cwd can change while a pool is alive. WASI Preview 1 paths already
// resolve against fixed host preopens, and its std canonicalize is unsupported.
fn directory_path(path: &Path) -> io::Result<PathBuf> {
    #[cfg(target_os = "wasi")]
    {
        Ok(path.to_owned())
    }
    #[cfg(not(target_os = "wasi"))]
    {
        fs::canonicalize(path)
    }
}

#[cfg(windows)]
fn windows_identity(path: &Path, follow: bool) -> io::Result<(u64, u64)> {
    use std::os::windows::fs::OpenOptionsExt;
    const FILE_FLAG_BACKUP_SEMANTICS: u32 = 0x0200_0000;
    const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
    let flags = FILE_FLAG_BACKUP_SEMANTICS
        | if follow {
            0
        } else {
            FILE_FLAG_OPEN_REPARSE_POINT
        };
    // Query directory identities without asking for data or backup privileges.
    let file = fs::OpenOptions::new()
        .access_mode(0)
        .custom_flags(flags)
        .open(path)?;
    open_identity(&file)
}

fn name_identity(path: &Path) -> io::Result<(u64, u64)> {
    #[cfg(windows)]
    return windows_identity(path, false);
    #[cfg(unix)]
    {
        let md = fs::symlink_metadata(path)?;
        Ok((md.dev(), md.ino()))
    }
    #[cfg(target_os = "wasi")]
    {
        let st = rustix::fs::lstat(path)?;
        Ok((st.st_dev, st.st_ino))
    }
    #[cfg(not(any(unix, windows, target_os = "wasi")))]
    {
        let _ = path;
        Err(ErrorKind::Unsupported.into())
    }
}

fn open_identity(file: &fs::File) -> io::Result<(u64, u64)> {
    #[cfg(windows)]
    {
        let info = winapi_util::file::information(file)?;
        Ok((info.volume_serial_number(), info.file_index()))
    }
    #[cfg(unix)]
    {
        let md = file.metadata()?;
        Ok((md.dev(), md.ino()))
    }
    #[cfg(target_os = "wasi")]
    {
        let st = rustix::fs::fstat(file)?;
        Ok((st.st_dev, st.st_ino))
    }
    #[cfg(not(any(unix, windows, target_os = "wasi")))]
    {
        let _ = file;
        Err(ErrorKind::Unsupported.into())
    }
}

impl FileTable {
    pub(super) fn create_temp(&mut self, bytes: &[u8], owner: usize) -> io::Result<i64> {
        let input = Self::path(bytes).ok_or(ErrorKind::InvalidInput)?;
        let path = if let Some(vfs) = &self.virtual_fs {
            vfs.resolve_path(input, false)?
        } else if !cfg!(any(unix, windows, target_os = "wasi")) {
            return Err(ErrorKind::Unsupported.into());
        } else {
            // Resolving the parent keeps cleanup independent of subsequent cwd changes.
            directory_path(parent_of(input))?
                .join(input.file_name().ok_or(ErrorKind::InvalidInput)?)
        };
        let actual = path.to_str().ok_or(ErrorKind::InvalidData)?.as_bytes();
        let id = self.open_with_flags(
            actual,
            OPEN_READ | OPEN_WRITE | OPEN_CREATE_NEW | PRIVATE_TEMP,
            owner,
            false,
            1,
        )?;
        self.temporary.insert(id, path);
        Ok(id)
    }

    fn check_temp(&self, id: i64, path: &Path) -> io::Result<()> {
        match &self.files.get(&id).ok_or(ErrorKind::NotFound)?.1 {
            OpenFile::Virtual {
                location: FileLocation::Linked(current),
                ..
            } if current == path => Ok(()),
            OpenFile::Host(f) if name_identity(path)? == open_identity(f)? => Ok(()),
            _ => Err(ErrorKind::NotFound.into()),
        }
    }

    pub(super) fn unlink_temp(&mut self, id: i64, path: &Path) -> io::Result<()> {
        self.check_temp(id, path)?;
        if let Some(vfs) = &mut self.virtual_fs {
            vfs.unlink(path, &mut self.files)
        } else {
            fs::remove_file(path)
        }
    }

    pub(super) fn persist_temp(&mut self, id: i64, target: &[u8]) -> io::Result<()> {
        let source = self
            .temporary
            .get(&id)
            .ok_or(ErrorKind::InvalidInput)?
            .clone();
        let result = self.install_temp(id, &source, target);
        if result.is_err() {
            self.close(id);
        }
        result
    }

    /// Gives the temporary the permission bits of the file it will replace. This is the last
    /// step before the rename, so the contents are never readable by anyone that the final
    /// file excludes. Renaming over a symbolic link would detach it from its target, so that
    /// is refused, as it is on Windows.
    fn keep_target_mode(&self, id: i64, target: &Path) -> io::Result<()> {
        #[cfg(unix)]
        if self.virtual_fs.is_none() {
            use std::os::unix::fs::PermissionsExt;
            let current = match fs::symlink_metadata(target) {
                Ok(md) => md,
                Err(e) if e.kind() == ErrorKind::NotFound => return Ok(()),
                Err(e) => return Err(e),
            };
            if current.is_symlink() {
                return Err(ErrorKind::Unsupported.into());
            }
            if current.is_file()
                && let Some((_, OpenFile::Host(file))) = self.files.get(&id)
            {
                // Set-user-ID and set-group-ID would apply to a different owner.
                let mode = current.permissions().mode() & 0o777;
                file.set_permissions(fs::Permissions::from_mode(mode))?;
            }
        }
        #[cfg(not(unix))]
        let _ = (id, target);
        Ok(())
    }

    fn install_temp(&mut self, id: i64, source: &Path, target: &[u8]) -> io::Result<()> {
        self.check_temp(id, source)?;
        let target = Self::path(target).ok_or(ErrorKind::InvalidInput)?;
        if Self::requires_directory(target) {
            return Err(ErrorKind::IsADirectory.into());
        }
        self.keep_target_mode(id, target)?;
        self.sync_io(id, false)?;
        if let Some(vfs) = &self.virtual_fs {
            let dest = vfs.resolve_path(target, false)?;
            if vfs.symlinks.contains_key(&dest) {
                return Err(ErrorKind::Unsupported.into());
            }
            self.temporary.remove(&id);
            self.close(id);
            let vfs = self.virtual_fs.as_mut().expect("virtual filesystem");
            let result = vfs.rename(source, &dest, &mut self.files);
            if result.is_err() {
                let _ = vfs.unlink(source, &mut self.files);
            }
            return result;
        }

        let dest_dir = directory_path(parent_of(target))?;
        let dest = dest_dir.join(target.file_name().ok_or(ErrorKind::InvalidInput)?);
        #[cfg(unix)]
        let directories = {
            let src_dir = parent_of(source);
            (
                fs::File::open(&dest_dir)?,
                if src_dir != dest_dir {
                    Some(fs::File::open(src_dir)?)
                } else {
                    None
                },
            )
        };
        #[cfg(windows)]
        {
            use std::os::windows::fs::MetadataExt;
            const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
            if windows_identity(&dest_dir, true)?.0 != name_identity(source)?.0 {
                return Err(ErrorKind::Unsupported.into());
            }
            match fs::symlink_metadata(&dest) {
                Ok(md) if md.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 => {
                    return Err(ErrorKind::Unsupported.into());
                }
                Ok(md) if md.is_dir() => return Err(ErrorKind::IsADirectory.into()),
                Ok(md) if md.permissions().readonly() => {
                    return Err(ErrorKind::PermissionDenied.into());
                }
                Err(e) if e.kind() != ErrorKind::NotFound => return Err(e),
                _ => {}
            }
        }
        let expected = name_identity(source)?;
        self.temporary.remove(&id);
        self.close(id);
        if let Err(error) = fs::rename(source, dest) {
            // Only clean up a name that still denotes the file we synced.
            if name_identity(source).is_ok_and(|id| id == expected) {
                let _ = fs::remove_file(source);
            }
            return Err(error);
        }
        // Preview 1 does not grant FD_SYNC on directory descriptors.
        #[cfg(unix)]
        {
            directories.0.sync_all()?;
            if let Some(src) = directories.1 {
                src.sync_all()?;
            }
        }
        Ok(())
    }

    /// Return the reached directory's identity, following the final symlink. A
    /// missing target or regular file cannot form a directory traversal edge.
    pub(super) fn dir_identity(&mut self, buf: &mut [u8]) -> io::Result<i64> {
        let path = self.fs_target.take().ok_or(ErrorKind::InvalidInput)?;
        let out = buf.get_mut(..16).ok_or(ErrorKind::InvalidInput)?;
        let (device, inode) = if let Some(vfs) = &self.virtual_fs {
            let resolved = vfs.resolve_path(&path, true)?;
            let Some(index) = vfs.directories.iter().position(|p| p == &resolved) else {
                return Ok(0);
            };
            (0u64, index as u64)
        } else {
            let md = match fs::metadata(&path) {
                Ok(md) if md.is_dir() => md,
                Ok(_) => return Ok(0),
                Err(e) if e.kind() == ErrorKind::NotFound => return Ok(0),
                Err(e) => return Err(e),
            };
            #[cfg(windows)]
            {
                let _ = md;
                windows_identity(&path, true)?
            }
            #[cfg(unix)]
            {
                (md.dev(), md.ino())
            }
            #[cfg(target_os = "wasi")]
            {
                let _ = md;
                let st = rustix::fs::stat(&path)?;
                (st.st_dev, st.st_ino)
            }
            #[cfg(not(any(unix, windows, target_os = "wasi")))]
            {
                let _ = md;
                return Err(ErrorKind::Unsupported.into());
            }
        };
        out[..8].copy_from_slice(&device.to_le_bytes());
        out[8..].copy_from_slice(&inode.to_le_bytes());
        Ok(16)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exclusive_creation_preserves_an_existing_temp_and_its_owner() {
        let mut table = FileTable::simulated();
        let id = table.create_temp(b"candidate", 11).unwrap();
        assert_eq!(
            table.create_temp(b"candidate", 22).unwrap_err().kind(),
            ErrorKind::AlreadyExists
        );
        table.release(22, 1);
        assert!(table.files.contains_key(&id));
        assert_eq!(table.simulated_files().unwrap().len(), 1);
        table.release(11, 1);
        assert!(table.simulated_files().unwrap().is_empty());
    }
}
