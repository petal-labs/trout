use super::*;

/// A private snapshot keeps offsets valid if another file descriptor truncates the source.
// Wasm has no file mappings, so nothing creates the slot there.
#[cfg_attr(target_family = "wasm", allow(dead_code))]
#[derive(Debug)]
pub(super) enum Mapping {
    #[cfg(not(target_family = "wasm"))]
    Bytes(Box<[u8]>),
    #[cfg(any(unix, windows))]
    Anonymous(memmap2::Mmap),
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    Reflink { view: memmap2::MmapRaw, file: File },
}

#[cfg(target_os = "linux")]
fn private_clone(source: &File) -> io::Result<File> {
    let clone_in = |file: File| -> io::Result<File> {
        rustix::fs::ioctl_ficlone(&file, source)?;
        Ok(file)
    };
    tempfile::tempfile().and_then(clone_in).or_else(|_| {
        use std::os::fd::AsRawFd;
        let path = fs::read_link(format!("/proc/self/fd/{}", source.as_raw_fd()))?;
        clone_in(tempfile::tempfile_in(
            path.parent().ok_or(ErrorKind::NotFound)?,
        )?)
    })
}

#[cfg(target_os = "macos")]
fn private_clone(source: &File) -> io::Result<File> {
    let dir = tempfile::Builder::new()
        .permissions(fs::Permissions::from_mode(0o700))
        .tempdir()?;
    let parent = File::open(dir.path())?;
    rustix::fs::fclonefileat(
        source,
        &parent,
        "snapshot",
        rustix::fs::CloneFlags::NOOWNERCOPY,
    )?;
    let file = File::open(dir.path().join("snapshot"))?;
    dir.close()?;
    Ok(file)
}

#[cfg(not(target_family = "wasm"))]
impl Mapping {
    fn parts(&self) -> (*const u8, usize) {
        match self {
            Self::Bytes(bytes) => (bytes.as_ptr(), bytes.len()),
            #[cfg(any(unix, windows))]
            Self::Anonymous(map) => (map.as_ptr(), map.len()),
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            Self::Reflink { view, .. } => (view.as_ptr(), view.len()),
        }
    }

    #[cfg(any(unix, windows))]
    fn snapshot(file: &File, limit: usize) -> io::Result<Self> {
        #[cfg(unix)]
        use rustix::fs::{OFlags, fcntl_getfl};
        #[cfg(unix)]
        if fcntl_getfl(file)?.contains(OFlags::WRONLY) {
            return Err(ErrorKind::PermissionDenied.into());
        }
        let meta = file.metadata()?;
        if !meta.is_file() {
            return Err(ErrorKind::InvalidInput.into());
        }
        let len = usize::try_from(meta.len()).map_err(|_| ErrorKind::OutOfMemory)?;
        if len > limit {
            return Err(ErrorKind::OutOfMemory.into());
        }
        if len == 0 {
            return Ok(Self::Bytes(Box::default()));
        }
        // Clone extents without copying the file on filesystems with native cloning.
        // The private, unlinked descriptor is never exposed and cannot be truncated.
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        if let Ok(private) = private_clone(file) {
            if private.metadata()?.len() != len as u64 {
                return Err(ErrorKind::InvalidData.into());
            }
            let view = memmap2::MmapOptions::new()
                .len(len)
                .map_raw_read_only(&private)?;
            return Ok(Self::Reflink {
                view,
                file: private,
            });
        }
        let mut map = memmap2::MmapOptions::new().len(len).map_anon()?;
        #[cfg(unix)]
        file.read_exact_at(&mut map, 0)?;
        #[cfg(windows)]
        {
            let mut reader = file;
            let cur = reader.stream_position()?;
            reader.rewind()?;
            let result = reader.read_exact(&mut map);
            reader.seek(SeekFrom::Start(cur))?;
            result?;
        }
        Ok(Self::Anonymous(map.make_read_only()?))
    }
}

/// Live mapping snapshots. Mappings are reached through the Fs entry point, but only a
/// program that maps a file creates this slot.
// Wasm has no file mappings, so nothing creates the slot there.
#[cfg_attr(target_family = "wasm", allow(dead_code))]
#[derive(Debug, Default)]
pub(super) struct Mappings(BTreeMap<i64, (usize, Mapping)>);

impl SubsystemState for Mappings {
    fn subsystem(&self) -> Subsystem {
        Subsystem::Fs
    }
    fn last_owned(&self, start: usize, extent: usize) -> Option<i64> {
        last_owned(&self.0, start, extent)
    }
    fn close(&mut self, core: &mut CoreCtx<'_>, id: i64) -> bool {
        if self.0.remove(&id).is_none() {
            return false;
        }
        core.released(id);
        core.services.record(|| format!("fs.mmap.close {id}"));
        true
    }
    fn active(&self) -> usize {
        self.0.len()
    }
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
    fn as_any_mut(&mut self) -> &mut dyn std::any::Any {
        self
    }
}

impl FileTable {
    #[cfg(not(target_family = "wasm"))]
    fn mapping(&self, id: i64) -> Option<&Mapping> {
        self.slots.get::<Mappings>()?.0.get(&id).map(|(_, m)| m)
    }

    #[cfg(not(target_family = "wasm"))]
    fn open_mapping(&mut self, id: i64, owner: usize, limit: usize) -> io::Result<i64> {
        // Each live handle also costs one word, including a mapping of an empty file.
        let limit = self
            .slots
            .get::<Mappings>()
            .into_iter()
            .flat_map(|m| m.0.values())
            .filter(|(p, _)| *p == owner)
            .try_fold(limit, |remaining, (_, m)| {
                remaining.checked_sub(m.parts().1)?.checked_sub(8)
            })
            .and_then(|remaining| remaining.checked_sub(8))
            .ok_or(ErrorKind::OutOfMemory)?;
        let (_, file) = self.files.get(&id).ok_or(ErrorKind::InvalidInput)?;
        let mapping = match file {
            OpenFile::Virtual { location, mode, .. } => {
                if !mode.read {
                    return Err(ErrorKind::PermissionDenied.into());
                }
                let data = self
                    .virtual_fs
                    .as_mut()
                    .and_then(|fs| fs.data(location))
                    .ok_or(ErrorKind::NotFound)?;
                if data.len() > limit {
                    return Err(ErrorKind::OutOfMemory.into());
                }
                let mut bytes = Vec::new();
                bytes
                    .try_reserve_exact(data.len())
                    .map_err(|_| ErrorKind::OutOfMemory)?;
                bytes.extend_from_slice(data);
                Mapping::Bytes(bytes.into_boxed_slice())
            }
            #[cfg(windows)]
            OpenFile::Host(_) if self.write_only.contains(&id) => {
                return Err(ErrorKind::PermissionDenied.into());
            }
            #[cfg(any(unix, windows))]
            OpenFile::Host(file) => Mapping::snapshot(file, limit)?,
            #[cfg(not(any(unix, windows)))]
            OpenFile::Host(_) => return Err(ErrorKind::Unsupported.into()),
        };
        let handle = self.services.new_id().ok_or(ErrorKind::OutOfMemory)?;
        self.slots
            .get_or_insert::<Mappings>()
            .0
            .insert(handle, (owner, mapping));
        if let Some(scope) = &mut self.services.scope {
            scope.acquired(handle);
        }
        self.services.record(|| format!("fs.mmap.open {handle}"));
        Ok(handle)
    }

    pub(super) fn close_mapping(&mut self, id: i64) -> bool {
        self.close_slot(Subsystem::Fs, id)
    }

    pub(super) fn mapping_op(&mut self, op: i64, buf: &[u8], id: i64, owner: usize) -> i64 {
        #[cfg(target_family = "wasm")]
        {
            let _ = (op, buf, id, owner);
            io_error_code(ErrorKind::Unsupported)
        }
        #[cfg(not(target_family = "wasm"))]
        {
            if op == Op::MmapOpen as i64 {
                let Some(limit) = buf
                    .try_into()
                    .ok()
                    .map(i64::from_le_bytes)
                    .and_then(|n| usize::try_from(n).ok())
                else {
                    return io_error_code(ErrorKind::InvalidInput);
                };
                return self
                    .open_mapping(id, owner, limit)
                    .unwrap_or_else(|e| io_error_code(e.kind()));
            }
            if op == Op::MmapClose as i64 {
                return if self.close_mapping(id) { 0 } else { -5 };
            }
            let Some(mapping) = self.mapping(id) else {
                return -5;
            };
            let (ptr, len) = mapping.parts();
            if op == Op::MmapLength as i64 {
                len as i64
            } else {
                ptr as usize as i64
            }
        }
    }

    /// The reference interpreter reads the same snapshot using its own checked address space.
    pub fn mapping_byte(&self, id: i64, offset: usize) -> Option<u8> {
        #[cfg(target_family = "wasm")]
        {
            let _ = (id, offset);
            None
        }
        #[cfg(not(target_family = "wasm"))]
        match self.mapping(id)? {
            Mapping::Bytes(b) => b.get(offset).copied(),
            #[cfg(any(unix, windows))]
            Mapping::Anonymous(m) => m.get(offset).copied(),
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            Mapping::Reflink { file, .. } => {
                let mut byte = [0];
                file.read_exact_at(&mut byte, offset as u64).ok()?;
                Some(byte[0])
            }
        }
    }
}
