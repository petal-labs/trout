//! Scalar and byte-buffer operations shared by both native backends and MIR.
mod compression;
mod crypto_slots;
mod file_locks;
mod mappings;
mod processes;
mod slots;
mod subsystem;
mod temp_files;
pub mod vectored;
pub(crate) use slots::{CoreCtx, SubsystemState};
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::fs::{self, File, OpenOptions};
use std::io::{self, ErrorKind, Read, Seek, SeekFrom, Write};
#[cfg(unix)]
use std::os::unix::fs::{FileExt, PermissionsExt};
use std::path::{Component, Path, PathBuf};
pub use subsystem::{Subsystem, UNKNOWN_OP};

/// Deterministic negative status codes shared across native, WASI, and `SimRuntime`.
/// `-2` is reserved for `IO_PENDING`; `-3` (`TimedOut`) and `-4` (`Unsupported`) match
/// existing network/TLS conventions.
pub fn io_error_code(kind: ErrorKind) -> i64 {
    match kind {
        ErrorKind::TimedOut => -3,
        ErrorKind::Unsupported => -4,
        ErrorKind::InvalidInput => -5,
        ErrorKind::NotFound => -10,
        ErrorKind::PermissionDenied => -11,
        ErrorKind::AlreadyExists => -12,
        ErrorKind::WouldBlock => -13,
        ErrorKind::ConnectionRefused => -14,
        ErrorKind::ConnectionReset => -15,
        ErrorKind::BrokenPipe => -16,
        ErrorKind::AddrInUse => -17,
        ErrorKind::AddrNotAvailable => -18,
        ErrorKind::InvalidData => -19,
        ErrorKind::IsADirectory => -20,
        ErrorKind::NotADirectory => -21,
        ErrorKind::DirectoryNotEmpty => -22,
        ErrorKind::UnexpectedEof => -23,
        ErrorKind::OutOfMemory => -24,
        _ => -1,
    }
}

fn fs_error_code(error: io::Error) -> i64 {
    #[cfg(windows)]
    if error.raw_os_error() == Some(1314) {
        // ERROR_PRIVILEGE_NOT_HELD when creating a symlink without permission.
        return io_error_code(ErrorKind::PermissionDenied);
    }
    #[cfg(windows)]
    if matches!(error.raw_os_error(), Some(32 | 33)) {
        // ERROR_SHARING_VIOLATION or ERROR_LOCK_VIOLATION.
        return io_error_code(ErrorKind::WouldBlock);
    }
    io_error_code(error.kind())
}

const OPEN_READ: i64 = 1;
const OPEN_WRITE: i64 = 2;
const OPEN_APPEND: i64 = 4;
const OPEN_CREATE: i64 = 8;
const OPEN_CREATE_NEW: i64 = 16;
const OPEN_TRUNCATE: i64 = 32;

const FT_REGULAR: i64 = 0;
const FT_DIRECTORY: i64 = 1;
const FT_SYMLINK: i64 = 2;
const FT_OTHER: i64 = 3;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct FileMode {
    read: bool,
    write: bool,
    append: bool,
}

#[derive(Debug, PartialEq, Eq)]
enum FileLocation {
    Linked(PathBuf),
    Unlinked(i64),
}

#[derive(Debug)]
enum OpenFile {
    Host(File),
    Virtual {
        location: FileLocation,
        offset: usize,
        mode: FileMode,
    },
}

#[derive(Debug)]
enum OpenDir {
    #[cfg(not(windows))]
    Host(fs::ReadDir),
    // WIN32_FIND_DATA is much larger than a virtual directory iterator.
    #[cfg(windows)]
    Host(Box<fs::ReadDir>),
    Virtual(VecDeque<(String, u8)>),
}

#[derive(Debug, Default, PartialEq, Eq)]
struct VirtualFs {
    files: BTreeMap<PathBuf, Vec<u8>>,
    directories: BTreeSet<PathBuf>,
    symlinks: BTreeMap<PathBuf, PathBuf>,
    // Paths sharing a hard link map to the same inode ID; all linked paths stay
    // mirrored in `files` so `simulated_files()` keeps its existing API.
    inodes: BTreeMap<PathBuf, u64>,
    next_inode: u64,
    mtimes: BTreeMap<PathBuf, i64>,
    // An unlinked or replaced file remains accessible through its existing handles.
    unlinked: BTreeMap<i64, Vec<u8>>,
}

type Handles = BTreeMap<i64, (usize, OpenFile)>;
type DirHandles = BTreeMap<i64, (usize, OpenDir)>;

/// Whether `a == b`, in time that depends only on the lengths. Serves the Core `ct_eq_word`
/// op and the CryptoHash `secret_eq` op. As in `subtle`'s slice compare, each byte's
/// difference passes through `std::hint::black_box` before it is folded in, so the compiler
/// must compute every byte's difference and cannot stop the loop at the first one that
/// differs. The only branches are on the public lengths and on the final result.
/// Core keeps its own copy because `subtle`'s shared `black_box::<u8>` instance would link
/// curve25519-dalek's code.
pub(crate) fn ct_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (x, y) in a.iter().zip(b) {
        diff |= std::hint::black_box(x ^ y);
    }
    diff == 0
}

fn last_owned<T>(handles: &BTreeMap<i64, (usize, T)>, start: usize, extent: usize) -> Option<i64> {
    handles
        .iter()
        .rev()
        .find(|(_, (owner, _))| owner.checked_sub(start).is_some_and(|n| n < extent))
        .map(|(id, _)| *id)
}

fn encode_metadata(
    out: &mut [u8],
    len: i64,
    file_type: i64,
    readonly: bool,
    mode: u32,
    modified_ms: i64,
) -> io::Result<usize> {
    if out.len() < 40 {
        return Err(ErrorKind::InvalidInput.into());
    }
    out[0..8].copy_from_slice(&len.to_le_bytes());
    out[8..16].copy_from_slice(&file_type.to_le_bytes());
    out[16..24].copy_from_slice(&i64::from(readonly).to_le_bytes());
    out[24..32].copy_from_slice(&(mode as i64).to_le_bytes());
    out[32..40].copy_from_slice(&modified_ms.to_le_bytes());
    Ok(40)
}

fn host_metadata_bytes(meta: &fs::Metadata, out: &mut [u8]) -> io::Result<usize> {
    let ft = meta.file_type();
    let file_type = if ft.is_symlink() {
        FT_SYMLINK
    } else if ft.is_dir() {
        FT_DIRECTORY
    } else if ft.is_file() {
        FT_REGULAR
    } else {
        FT_OTHER
    };
    let len = i64::try_from(meta.len()).unwrap_or(i64::MAX);
    let readonly = meta.permissions().readonly();
    #[cfg(unix)]
    let mode = meta.permissions().mode();
    #[cfg(windows)]
    let mode = 0; // Windows attributes do not describe POSIX permissions.
    #[cfg(not(any(unix, windows)))]
    let mode = if file_type == FT_DIRECTORY {
        0o040755
    } else if file_type == FT_SYMLINK {
        0o120777
    } else if readonly {
        0o100444
    } else {
        0o100644
    };
    let modified_ms = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .and_then(|d| i64::try_from(d.as_millis()).ok())
        .unwrap_or(0);
    encode_metadata(out, len, file_type, readonly, mode, modified_ms)
}

fn host_read_at(f: &mut File, offset: u64, buf: &mut [u8]) -> io::Result<usize> {
    #[cfg(unix)]
    {
        loop {
            match f.read_at(buf, offset) {
                Err(e) if e.kind() == ErrorKind::Interrupted => continue,
                other => return other,
            }
        }
    }
    #[cfg(not(unix))]
    {
        let cur = f.stream_position()?;
        f.seek(SeekFrom::Start(offset))?;
        let res = f.read(buf);
        f.seek(SeekFrom::Start(cur))?;
        res
    }
}

fn host_write_at(f: &mut File, offset: u64, buf: &[u8]) -> io::Result<usize> {
    #[cfg(unix)]
    {
        let mut written = 0;
        while written < buf.len() {
            match f.write_at(&buf[written..], offset + written as u64) {
                Ok(0) => return Err(ErrorKind::WriteZero.into()),
                Ok(n) => written += n,
                Err(e) if e.kind() == ErrorKind::Interrupted => continue,
                Err(e) => return Err(e),
            }
        }
        Ok(written)
    }
    #[cfg(not(unix))]
    {
        let cur = f.stream_position()?;
        f.seek(SeekFrom::Start(offset))?;
        let res = f.write_all(buf).map(|()| buf.len());
        f.seek(SeekFrom::Start(cur))?;
        res
    }
}

fn host_symlink(target: &Path, link: &Path) -> io::Result<()> {
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(target, link)
    }
    #[cfg(windows)]
    {
        // Windows stores a relative symlink target verbatim. Use native separators
        // so the kernel can follow it without making it relative to the process cwd.
        let native;
        let target = if target.is_relative() {
            native = target
                .to_str()
                .ok_or(ErrorKind::InvalidInput)?
                .replace('/', "\\");
            Path::new(&native)
        } else {
            target
        };
        let resolved = link.parent().unwrap_or(Path::new(".")).join(target);
        if resolved.is_dir() {
            std::os::windows::fs::symlink_dir(target, link)
        } else {
            std::os::windows::fs::symlink_file(target, link)
        }
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = (target, link);
        Err(ErrorKind::Unsupported.into())
    }
}

impl VirtualFs {
    // The virtual namespace and its serialized paths use '/' on every host.
    // Both operands have already been resolved into normal components.
    fn append(path: &mut PathBuf, suffix: &Path) {
        #[cfg(windows)]
        {
            if path != Path::new("/") {
                path.as_mut_os_string().push("/");
            }
            path.as_mut_os_string().push(suffix);
        }
        #[cfg(not(windows))]
        path.push(suffix);
    }

    fn rebase(base: &Path, suffix: &Path) -> PathBuf {
        let mut path = base.to_owned();
        Self::append(&mut path, suffix);
        path
    }

    fn data(&mut self, location: &FileLocation) -> Option<&mut Vec<u8>> {
        match location {
            FileLocation::Linked(path) => self.files.get_mut(path),
            FileLocation::Unlinked(id) => self.unlinked.get_mut(id),
        }
    }

    fn sync_linked_inode(&mut self, path: &Path, now_ms: i64) {
        self.mtimes.insert(path.to_owned(), now_ms);
        let Some(&ino) = self.inodes.get(path) else {
            return;
        };
        let Some(data) = self.files.get(path).cloned() else {
            return;
        };
        let peers: Vec<PathBuf> = self
            .inodes
            .iter()
            .filter(|(p, id)| **id == ino && p.as_path() != path)
            .map(|(p, _)| p.clone())
            .collect();
        for peer in peers {
            self.files.insert(peer.clone(), data.clone());
            self.mtimes.insert(peer, now_ms);
        }
    }

    fn resolve_path(&self, raw: &Path, follow_final: bool) -> io::Result<PathBuf> {
        let mut cur = PathBuf::from("/");
        let mut pending: VecDeque<PathBuf> = raw
            .components()
            .map(|c| PathBuf::from(c.as_os_str()))
            .collect();
        let mut hops = 0usize;
        while let Some(part) = pending.pop_front() {
            match part.components().next() {
                Some(Component::RootDir) => {
                    cur = PathBuf::from("/");
                }
                Some(Component::CurDir) | None => {}
                Some(Component::ParentDir) => {
                    cur.pop();
                }
                Some(Component::Normal(seg)) => {
                    if self.files.contains_key(&cur) {
                        return Err(ErrorKind::NotADirectory.into());
                    }
                    Self::append(&mut cur, Path::new(seg));
                    if let Some(target) = self.symlinks.get(&cur)
                        && (!pending.is_empty() || follow_final)
                    {
                        hops += 1;
                        if hops > 40 {
                            return Err(ErrorKind::InvalidInput.into());
                        }
                        cur.pop();
                        if target.is_absolute() {
                            cur = PathBuf::from("/");
                        }
                        let comps: Vec<PathBuf> = target
                            .components()
                            .map(|c| PathBuf::from(c.as_os_str()))
                            .collect();
                        for c in comps.into_iter().rev() {
                            pending.push_front(c);
                        }
                    }
                }
                Some(Component::Prefix(_)) => {}
            }
        }
        Ok(cur)
    }

    fn exists_exact(&self, path: &Path) -> bool {
        self.files.contains_key(path)
            || self.directories.contains(path)
            || self.symlinks.contains_key(path)
    }

    fn children<'a>(&'a self, path: &'a Path) -> impl Iterator<Item = &'a PathBuf> {
        self.files
            .keys()
            .chain(&self.directories)
            .chain(self.symlinks.keys())
            .filter(move |p| p.parent() == Some(path))
    }

    fn entry_file_type(&self, path: &Path) -> Option<i64> {
        if self.symlinks.contains_key(path) {
            Some(FT_SYMLINK)
        } else if self.directories.contains(path) {
            Some(FT_DIRECTORY)
        } else if self.files.contains_key(path) {
            Some(FT_REGULAR)
        } else {
            None
        }
    }

    fn encode_path_metadata(&self, path: &Path, out: &mut [u8]) -> io::Result<usize> {
        let ft = self.entry_file_type(path).ok_or(ErrorKind::NotFound)?;
        let (len, mode) = match ft {
            FT_REGULAR => (self.files.get(path).map_or(0, Vec::len) as i64, 0o100644u32),
            FT_DIRECTORY => (0, 0o040755u32),
            FT_SYMLINK => (
                self.symlinks
                    .get(path)
                    .map_or(0, |t| t.as_os_str().as_encoded_bytes().len()) as i64,
                0o120777u32,
            ),
            _ => (0, 0o100644u32),
        };
        let mtime = self.mtimes.get(path).copied().unwrap_or(0);
        encode_metadata(out, len, ft, false, mode, mtime)
    }

    fn create_dir_all(&mut self, path: &Path, now_ms: i64) -> io::Result<()> {
        if self.files.contains_key(path) || self.symlinks.contains_key(path) {
            return Err(ErrorKind::AlreadyExists.into());
        }
        if path
            .ancestors()
            .skip(1)
            .any(|p| self.files.contains_key(p) || self.symlinks.contains_key(p))
        {
            return Err(ErrorKind::NotADirectory.into());
        }
        for anc in path.ancestors() {
            if self.directories.insert(anc.to_owned()) {
                self.mtimes.insert(anc.to_owned(), now_ms);
            }
        }
        Ok(())
    }

    fn unlink(&mut self, path: &Path, handles: &mut Handles) -> io::Result<()> {
        if self.symlinks.remove(path).is_some() {
            self.mtimes.remove(path);
            return Ok(());
        }
        if self.directories.contains(path) {
            return Err(ErrorKind::IsADirectory.into());
        }
        let data = self.files.remove(path).ok_or(ErrorKind::NotFound)?;
        self.mtimes.remove(path);
        let surviving_peer = self.inodes.remove(path).and_then(|ino| {
            self.inodes
                .iter()
                .find(|(_, id)| **id == ino)
                .map(|(p, _)| p.clone())
        });
        let mut inode = None;
        for (id, (_, file)) in handles {
            if let OpenFile::Virtual { location, .. } = file
                && matches!(location, FileLocation::Linked(p) if p == path)
            {
                if let Some(peer) = &surviving_peer {
                    *location = FileLocation::Linked(peer.clone());
                } else {
                    *location = FileLocation::Unlinked(*inode.get_or_insert(*id));
                }
            }
        }
        if let Some(id) = inode {
            self.unlinked.insert(id, data);
        }
        Ok(())
    }

    fn remove_dir_all(&mut self, path: &Path, handles: &mut Handles) -> io::Result<()> {
        if path.parent().is_none() {
            return Err(ErrorKind::InvalidInput.into());
        }
        if self.files.contains_key(path) || self.symlinks.contains_key(path) {
            return Err(ErrorKind::NotADirectory.into());
        }
        if !self.directories.contains(path) {
            return Err(ErrorKind::NotFound.into());
        }
        let files: Vec<PathBuf> = self
            .files
            .keys()
            .filter(|p| p.starts_with(path))
            .cloned()
            .collect();
        for f in files {
            self.unlink(&f, handles)?;
        }
        let links: Vec<PathBuf> = self
            .symlinks
            .keys()
            .filter(|p| p.starts_with(path))
            .cloned()
            .collect();
        for l in links {
            self.symlinks.remove(&l);
            self.mtimes.remove(&l);
        }
        let dirs: Vec<PathBuf> = self
            .directories
            .iter()
            .filter(|p| p.starts_with(path))
            .cloned()
            .collect();
        for d in dirs {
            self.directories.remove(&d);
            self.mtimes.remove(&d);
        }
        Ok(())
    }

    fn apply(
        &mut self,
        op: Op,
        path: &Path,
        handles: &mut Handles,
        now_ms: i64,
    ) -> io::Result<i64> {
        let file = self.files.contains_key(path);
        let dir = self.directories.contains(path);
        let link = self.symlinks.contains_key(path);
        let parent_exists = path.parent().is_some_and(|p| self.directories.contains(p));
        match op {
            Op::FileExists => Ok((file || dir).into()),
            Op::FileIsFile => Ok(file.into()),
            Op::FileIsDir => Ok(dir.into()),
            Op::FileIsSymlink => Ok(link.into()),
            Op::FileMkdir => {
                if file || dir || link {
                    return Err(ErrorKind::AlreadyExists.into());
                }
                if !parent_exists {
                    return Err(ErrorKind::NotFound.into());
                }
                self.directories.insert(path.to_owned());
                self.mtimes.insert(path.to_owned(), now_ms);
                Ok(0)
            }
            Op::FileMkdirAll => self.create_dir_all(path, now_ms).map(|()| 0),
            Op::FileRemoveFile => self.unlink(path, handles).map(|()| 0),
            Op::FileRemoveDir => {
                if file || link {
                    return Err(ErrorKind::NotADirectory.into());
                }
                if !dir {
                    return Err(ErrorKind::NotFound.into());
                }
                if !parent_exists {
                    return Err(ErrorKind::InvalidInput.into());
                }
                if self.children(path).next().is_some() {
                    return Err(ErrorKind::DirectoryNotEmpty.into());
                }
                self.directories.remove(path);
                self.mtimes.remove(path);
                Ok(0)
            }
            Op::FileRemoveDirAll => self.remove_dir_all(path, handles).map(|()| 0),
            _ => Err(ErrorKind::InvalidInput.into()),
        }
    }

    fn rename(&mut self, from: &Path, to: &Path, handles: &mut Handles) -> io::Result<()> {
        let file = self.files.contains_key(from);
        let dir = self.directories.contains(from);
        let link = self.symlinks.contains_key(from);
        if !file && !dir && !link {
            return Err(ErrorKind::NotFound.into());
        }
        if from.parent().is_none() {
            return Err(ErrorKind::InvalidInput.into());
        }
        if from == to {
            return Ok(());
        }
        let to_parent = to.parent().ok_or(ErrorKind::InvalidInput)?;
        if !self.directories.contains(to_parent) {
            return Err(if self.files.contains_key(to_parent) {
                ErrorKind::NotADirectory
            } else {
                ErrorKind::NotFound
            }
            .into());
        }
        if to.starts_with(from) {
            return Err(ErrorKind::InvalidInput.into());
        }
        if (self.files.contains_key(to) || self.symlinks.contains_key(to)) && dir {
            return Err(ErrorKind::NotADirectory.into());
        }
        if self.directories.contains(to) {
            if !dir {
                return Err(ErrorKind::IsADirectory.into());
            }
            if self.children(to).next().is_some() {
                return Err(ErrorKind::DirectoryNotEmpty.into());
            }
        }
        if self.files.contains_key(to) || self.symlinks.contains_key(to) {
            self.unlink(to, handles)?;
        }
        // Validate the entire move first, then rebase entries and their open handles together.
        let moved_files: Vec<_> = self
            .files
            .keys()
            .filter(|p| p.starts_with(from))
            .cloned()
            .collect();
        for old in moved_files {
            let data = self.files.remove(&old).ok_or(ErrorKind::NotFound)?;
            let suffix = old
                .strip_prefix(from)
                .map_err(|_| ErrorKind::InvalidInput)?;
            let new_path = Self::rebase(to, suffix);
            self.files.insert(new_path.clone(), data);
            if let Some(ino) = self.inodes.remove(&old) {
                self.inodes.insert(new_path.clone(), ino);
            }
            if let Some(mt) = self.mtimes.remove(&old) {
                self.mtimes.insert(new_path, mt);
            }
        }
        let moved_links: Vec<_> = self
            .symlinks
            .keys()
            .filter(|p| p.starts_with(from))
            .cloned()
            .collect();
        for old in moved_links {
            let target = self.symlinks.remove(&old).ok_or(ErrorKind::NotFound)?;
            let suffix = old
                .strip_prefix(from)
                .map_err(|_| ErrorKind::InvalidInput)?;
            let new_path = Self::rebase(to, suffix);
            self.symlinks.insert(new_path.clone(), target);
            if let Some(mt) = self.mtimes.remove(&old) {
                self.mtimes.insert(new_path, mt);
            }
        }
        let moved_dirs: Vec<_> = self
            .directories
            .iter()
            .filter(|p| p.starts_with(from))
            .cloned()
            .collect();
        for old in moved_dirs {
            self.directories.remove(&old);
            let suffix = old
                .strip_prefix(from)
                .map_err(|_| ErrorKind::InvalidInput)?;
            let new_path = Self::rebase(to, suffix);
            self.directories.insert(new_path.clone());
            if let Some(mt) = self.mtimes.remove(&old) {
                self.mtimes.insert(new_path, mt);
            }
        }
        for (_, handle) in handles.values_mut() {
            if let OpenFile::Virtual {
                location: FileLocation::Linked(path),
                ..
            } = handle
                && let Ok(suffix) = path.strip_prefix(from)
            {
                *path = Self::rebase(to, suffix);
            }
        }
        Ok(())
    }
}

#[derive(Debug, Default)]
pub struct FileTable {
    pub(crate) services: crate::services::Services,
    environment: crate::environment::Environment,
    decimal_precision: Option<i64>,
    files: Handles,
    dirs: DirHandles,
    temporary: BTreeMap<i64, PathBuf>,
    // Windows does not expose fcntl(F_GETFL) to reject empty write-only mappings.
    #[cfg(windows)]
    write_only: BTreeSet<i64>,
    virtual_locks: BTreeMap<i64, bool>,
    // Compression, crypto, mapping, subprocess and thread state, created by the first call
    // into that subsystem. The network's slot lives in `services`, beside the scheduler.
    slots: slots::Slots,
    events: Vec<(i64, i64)>,
    virtual_fs: Option<VirtualFs>,
    // The lowering stages a path or offset immediately before a two-argument op, without suspension.
    fs_target: Option<PathBuf>,
    fs_offset: Option<i64>,
    crypto: crate::crypto::Pending,
    // Every id `release_handle` is asked to close, in order, so tests can pin release order.
    #[cfg(test)]
    close_log: Vec<i64>,
}
impl FileTable {
    #[cfg(not(target_family = "wasm"))]
    pub(crate) fn from_env() -> Self {
        Self {
            services: crate::services::Services::from_env(),
            ..Self::default()
        }
    }
    pub fn enable_telemetry(&mut self, enabled: bool) {
        self.services.enable_telemetry(enabled);
    }
    pub fn telemetry_snapshot(&self) -> crate::telemetry::TelemetrySnapshot {
        self.services.telemetry_snapshot()
    }
    pub fn simulated() -> Self {
        Self::seeded(0)
    }
    pub(crate) fn seeded(seed: u64) -> Self {
        Self {
            services: crate::services::Services::seeded(seed),
            virtual_fs: Some(VirtualFs {
                directories: BTreeSet::from([PathBuf::from("/")]),
                ..VirtualFs::default()
            }),
            ..Self::default()
        }
    }
    pub fn simulated_files(&self) -> Option<&BTreeMap<PathBuf, Vec<u8>>> {
        self.virtual_fs.as_ref().map(|fs| &fs.files)
    }
    pub fn active(&self) -> usize {
        self.files.len()
            + self.dirs.len()
            + self.slots.active()
            + self.services.net.as_ref().map_or(0, |net| net.active())
            + usize::from(self.services.scope.is_some())
    }
    fn path(bytes: &[u8]) -> Option<&Path> {
        let text = std::str::from_utf8(bytes).ok()?;
        (!text.is_empty() && !text.contains('\0')).then_some(Path::new(text))
    }
    fn requires_directory(path: &Path) -> bool {
        let raw = path.as_os_str().as_encoded_bytes();
        raw.ends_with(b"/")
            || raw.ends_with(b"/.")
            || cfg!(windows) && (raw.ends_with(b"\\") || raw.ends_with(b"\\."))
    }
    pub fn open(&mut self, bytes: &[u8], write: bool, owner: usize) -> Option<i64> {
        self.open_file(
            bytes,
            if write { Op::FileCreate } else { Op::FileOpen },
            owner,
        )
        .ok()
    }

    fn open_file(&mut self, bytes: &[u8], mode: Op, owner: usize) -> io::Result<i64> {
        let (flags, implicit_dirs, event_tag) = match mode {
            Op::FileOpen => (OPEN_READ, false, 0),
            Op::FileCreate => (OPEN_WRITE | OPEN_CREATE | OPEN_TRUNCATE, true, 1),
            Op::FileAppend => (OPEN_APPEND | OPEN_CREATE, false, 3),
            _ => return Err(ErrorKind::InvalidInput.into()),
        };
        self.open_with_flags(bytes, flags, owner, implicit_dirs, event_tag)
    }

    fn open_with_flags(
        &mut self,
        bytes: &[u8],
        flags: i64,
        owner: usize,
        implicit_dirs: bool,
        event_tag: i64,
    ) -> io::Result<i64> {
        let path = Self::path(bytes).ok_or(ErrorKind::InvalidInput)?;
        let read = (flags & OPEN_READ) != 0;
        let write = (flags & OPEN_WRITE) != 0;
        let append = (flags & OPEN_APPEND) != 0;
        let create = (flags & OPEN_CREATE) != 0;
        let create_new = (flags & OPEN_CREATE_NEW) != 0;
        let truncate = (flags & OPEN_TRUNCATE) != 0;
        if !(read || write || append) {
            return Err(ErrorKind::InvalidInput.into());
        }
        if (create || create_new || truncate) && !(write || append) {
            return Err(ErrorKind::InvalidInput.into());
        }
        let id = self.services.new_id().ok_or(ErrorKind::OutOfMemory)?;
        let now_ms = self.services.clock_now();
        let file = if let Some(fs) = &mut self.virtual_fs {
            if Self::requires_directory(path) {
                return Err(ErrorKind::IsADirectory.into());
            }
            let vpath = if create_new {
                let exact = fs.resolve_path(path, false)?;
                if fs.exists_exact(&exact) {
                    return Err(ErrorKind::AlreadyExists.into());
                }
                exact
            } else {
                fs.resolve_path(path, true)?
            };
            if fs.directories.contains(&vpath) {
                return Err(ErrorKind::IsADirectory.into());
            }
            let parent = vpath.parent().ok_or(ErrorKind::InvalidInput)?;
            if !fs.directories.contains(parent) {
                if fs.files.contains_key(parent)
                    || parent.ancestors().any(|p| fs.files.contains_key(p))
                {
                    return Err(ErrorKind::NotADirectory.into());
                }
                if !implicit_dirs {
                    return Err(ErrorKind::NotFound.into());
                }
                fs.create_dir_all(parent, now_ms)?;
            }
            let exists = fs.files.contains_key(&vpath);
            if create_new && exists {
                return Err(ErrorKind::AlreadyExists.into());
            }
            if !exists {
                if !create && !create_new {
                    return Err(ErrorKind::NotFound.into());
                }
                fs.files.insert(vpath.clone(), Vec::new());
                fs.mtimes.insert(vpath.clone(), now_ms);
            } else if truncate && !append {
                if let Some(buf) = fs.files.get_mut(&vpath) {
                    buf.clear();
                }
                fs.sync_linked_inode(&vpath, now_ms);
            }
            self.events.push((event_tag, id));
            OpenFile::Virtual {
                location: FileLocation::Linked(vpath),
                offset: 0,
                mode: FileMode {
                    read,
                    write,
                    append,
                },
            }
        } else {
            let mut options = OpenOptions::new();
            #[cfg(unix)]
            if flags & temp_files::PRIVATE_TEMP != 0 {
                use std::os::unix::fs::OpenOptionsExt;
                options.mode(0o600);
            }
            let file = options
                .read(read)
                .write(write)
                .append(append)
                .create(create)
                .create_new(create_new)
                .truncate(truncate)
                .open(path)?;
            if file.metadata()?.is_dir() {
                return Err(ErrorKind::IsADirectory.into());
            }
            #[cfg(windows)]
            if !read {
                self.write_only.insert(id);
            }
            OpenFile::Host(file)
        };
        self.files.insert(id, (owner, file));
        self.services.telemetry.on_handle_acquired();
        if let Some(scope) = &mut self.services.scope {
            scope.acquired(id);
        }
        Ok(id)
    }
    pub fn release(&mut self, start: usize, extent: usize) {
        // Only the thread slot releases ahead of the loop.
        let slots_before = self.slots.active();
        self.slots.release_first(start, extent);
        let slots_after = self.slots.active();
        if slots_before > slots_after {
            self.services
                .telemetry
                .on_handles_released((slots_before - slots_after) as u64);
        }
        while let Some(id) = last_owned(&self.files, start, extent)
            .max(last_owned(&self.dirs, start, extent))
            .max(self.slots.last_owned(start, extent))
            .max(
                self.services
                    .net
                    .as_ref()
                    .and_then(|net| net.last_owned(start, extent)),
            )
        {
            self.release_handle(id);
        }
    }
    fn release_handle(&mut self, id: i64) {
        #[cfg(test)]
        self.close_log.push(id);
        // Close attempts keep their historical precedence: compression, mapping, subprocess,
        // crypto keys and secrets, digests, file, dir, then services and the network.
        if self.close_slot(Subsystem::Compress, id)
            || self.close_mapping(id)
            || self.close_slot(Subsystem::Process, id)
            || self.close_slot(Subsystem::CryptoSig, id)
            || self.close_slot(Subsystem::CryptoHash, id)
        {
            return;
        }
        if !self.close(id) && !self.close_dir(id) {
            self.services.close(id);
        }
    }
    pub(crate) fn group_operation(&mut self, op: i64, buf: &[u8], arg: i64, owner: usize) -> i64 {
        if op == Op::GroupReownHandle as i64 {
            let Ok(bytes) = <[u8; 8]>::try_from(buf) else {
                self.services.on_transfer_failed();
                return crate::task_pool::GROUP_ERR_TRANSFER_FAILED;
            };
            let handle_id = i64::from_le_bytes(bytes);
            if handle_id <= 0 || !self.services.group_can_attach_handle(arg) {
                self.services.on_transfer_failed();
                return crate::task_pool::GROUP_ERR_TRANSFER_FAILED;
            }
            let reowned = self
                .services
                .net
                .as_mut()
                .is_some_and(|net| net.reown(handle_id, owner));
            if !reowned {
                self.services.on_transfer_failed();
                return crate::task_pool::GROUP_ERR_TRANSFER_FAILED;
            }
            if !self.services.group_attach_handle(arg, handle_id) {
                self.services.on_transfer_failed();
                return crate::task_pool::GROUP_ERR_TRANSFER_FAILED;
            }
            return 0;
        }
        let explicit_budget = if op == Op::GroupBegin as i64 && buf.len() == 8 {
            let Ok(bytes) = <[u8; 8]>::try_from(buf) else {
                return crate::task_pool::GROUP_ERR_INVALID_CAPACITY;
            };
            let b = i64::from_le_bytes(bytes);
            if b <= 0 {
                self.services.on_budget_rejected();
                return crate::task_pool::GROUP_ERR_BUDGET_EXCEEDED;
            }
            Some(b as u64)
        } else {
            None
        };
        let (result, handles) =
            self.services
                .group_operation_with_budget(op, arg, owner, explicit_budget);
        for id in handles.into_iter().rev() {
            self.release_handle(id);
        }
        result
    }
    fn close_slot(&mut self, sub: Subsystem, id: i64) -> bool {
        self.slots.close(sub, &mut self.services, id)
    }
    /// The slot of type `T`, created on first use.
    pub(crate) fn slot_mut<T: SubsystemState + Default>(&mut self) -> &mut T {
        self.slots.get_or_insert()
    }
    pub fn close(&mut self, id: i64) -> bool {
        #[cfg(windows)]
        self.write_only.remove(&id);
        self.virtual_locks.remove(&id);
        if let Some(path) = self.temporary.remove(&id) {
            let _ = self.unlink_temp(id, &path);
        }
        let Some((_, file)) = self.files.remove(&id) else {
            return false;
        };
        self.services.telemetry.on_handles_released(1);
        if let OpenFile::Virtual { location: FileLocation::Unlinked(key), .. } = file
            && !self.files.values().any(|(_, f)| matches!(f, OpenFile::Virtual { location: FileLocation::Unlinked(k), .. } if *k == key))
            && let Some(fs) = &mut self.virtual_fs
        {
            fs.unlinked.remove(&key);
        }
        if let Some(scope) = &mut self.services.scope {
            scope.released(id);
        }
        if self.virtual_fs.is_some() {
            self.events.push((2, id));
            self.services.record(|| format!("fs.close {id}"));
        }
        true
    }
    pub fn close_dir(&mut self, id: i64) -> bool {
        if self.dirs.remove(&id).is_none() {
            return false;
        }
        self.services.telemetry.on_handles_released(1);
        if let Some(scope) = &mut self.services.scope {
            scope.released(id);
        }
        if self.virtual_fs.is_some() {
            self.events.push((5, id));
            self.services.record(|| format!("fs.close_dir {id}"));
        }
        true
    }
    fn read_io(&mut self, id: i64, buf: &mut [u8]) -> io::Result<usize> {
        match &mut self.files.get_mut(&id).ok_or(ErrorKind::NotFound)?.1 {
            OpenFile::Host(f) => f.read(buf),
            OpenFile::Virtual {
                location,
                offset,
                mode,
            } if mode.read => {
                let data = self
                    .virtual_fs
                    .as_mut()
                    .ok_or(ErrorKind::NotFound)?
                    .data(location)
                    .ok_or(ErrorKind::NotFound)?
                    .get(*offset..)
                    .unwrap_or_default();
                let n = data.len().min(buf.len());
                buf[..n].copy_from_slice(&data[..n]);
                *offset += n;
                Ok(n)
            }
            _ => Err(ErrorKind::PermissionDenied.into()),
        }
    }
    #[cfg(test)]
    fn read(&mut self, id: i64, buf: &mut [u8]) -> Option<usize> {
        self.read_io(id, buf).ok()
    }
    fn write_io(&mut self, id: i64, buf: &[u8]) -> io::Result<usize> {
        let now_ms = self.services.clock_now();
        match &mut self.files.get_mut(&id).ok_or(ErrorKind::NotFound)?.1 {
            OpenFile::Host(f) => {
                f.write_all(buf)?;
                Ok(buf.len())
            }
            OpenFile::Virtual {
                location,
                offset,
                mode,
            } if mode.write || mode.append => {
                let fs = self.virtual_fs.as_mut().ok_or(ErrorKind::NotFound)?;
                let data = fs.data(location).ok_or(ErrorKind::NotFound)?;
                if mode.append {
                    *offset = data.len();
                }
                let end = offset
                    .checked_add(buf.len())
                    .ok_or(ErrorKind::InvalidInput)?;
                if end > data.len() {
                    data.resize(end, 0);
                }
                data[*offset..end].copy_from_slice(buf);
                *offset = end;
                if let FileLocation::Linked(p) = location {
                    let p = p.clone();
                    fs.sync_linked_inode(&p, now_ms);
                }
                Ok(buf.len())
            }
            _ => Err(ErrorKind::PermissionDenied.into()),
        }
    }
    #[cfg(test)]
    fn write(&mut self, id: i64, buf: &[u8]) -> Option<usize> {
        self.write_io(id, buf).ok()
    }
    fn read_at_io(&mut self, id: i64, offset: i64, buf: &mut [u8]) -> io::Result<usize> {
        let off_u64 = u64::try_from(offset).map_err(|_| ErrorKind::InvalidInput)?;
        match &mut self.files.get_mut(&id).ok_or(ErrorKind::NotFound)?.1 {
            OpenFile::Host(f) => host_read_at(f, off_u64, buf),
            OpenFile::Virtual { location, mode, .. } if mode.read => {
                let off = usize::try_from(off_u64).map_err(|_| ErrorKind::InvalidInput)?;
                let data = self
                    .virtual_fs
                    .as_mut()
                    .ok_or(ErrorKind::NotFound)?
                    .data(location)
                    .ok_or(ErrorKind::NotFound)?
                    .get(off..)
                    .unwrap_or_default();
                let n = data.len().min(buf.len());
                buf[..n].copy_from_slice(&data[..n]);
                Ok(n)
            }
            _ => Err(ErrorKind::PermissionDenied.into()),
        }
    }
    fn write_at_io(&mut self, id: i64, offset: i64, buf: &[u8]) -> io::Result<usize> {
        let off_u64 = u64::try_from(offset).map_err(|_| ErrorKind::InvalidInput)?;
        let now_ms = self.services.clock_now();
        match &mut self.files.get_mut(&id).ok_or(ErrorKind::NotFound)?.1 {
            OpenFile::Host(f) => host_write_at(f, off_u64, buf),
            OpenFile::Virtual { location, mode, .. } if mode.write || mode.append => {
                let off = usize::try_from(off_u64).map_err(|_| ErrorKind::InvalidInput)?;
                let end = off.checked_add(buf.len()).ok_or(ErrorKind::InvalidInput)?;
                let fs = self.virtual_fs.as_mut().ok_or(ErrorKind::NotFound)?;
                let data = fs.data(location).ok_or(ErrorKind::NotFound)?;
                if end > data.len() {
                    data.resize(end, 0);
                }
                data[off..end].copy_from_slice(buf);
                if let FileLocation::Linked(p) = location {
                    let p = p.clone();
                    fs.sync_linked_inode(&p, now_ms);
                }
                Ok(buf.len())
            }
            _ => Err(ErrorKind::PermissionDenied.into()),
        }
    }
    fn sync_io(&mut self, id: i64, data_only: bool) -> io::Result<i64> {
        match &self.files.get(&id).ok_or(ErrorKind::NotFound)?.1 {
            OpenFile::Host(f) => {
                if data_only {
                    f.sync_data()?;
                } else {
                    f.sync_all()?;
                }
                Ok(0)
            }
            OpenFile::Virtual { .. } => Ok(0),
        }
    }
    fn set_len_io(&mut self, id: i64, size: i64) -> io::Result<i64> {
        let size_u64 = u64::try_from(size).map_err(|_| ErrorKind::InvalidInput)?;
        let now_ms = self.services.clock_now();
        match &mut self.files.get_mut(&id).ok_or(ErrorKind::NotFound)?.1 {
            OpenFile::Host(f) => {
                f.set_len(size_u64)?;
                Ok(0)
            }
            OpenFile::Virtual { location, mode, .. } if mode.write || mode.append => {
                let new_len = usize::try_from(size_u64).map_err(|_| ErrorKind::InvalidInput)?;
                let fs = self.virtual_fs.as_mut().ok_or(ErrorKind::NotFound)?;
                let data = fs.data(location).ok_or(ErrorKind::NotFound)?;
                data.resize(new_len, 0);
                if let FileLocation::Linked(p) = location {
                    let p = p.clone();
                    fs.sync_linked_inode(&p, now_ms);
                }
                Ok(0)
            }
            _ => Err(ErrorKind::PermissionDenied.into()),
        }
    }
    fn seek_io(&mut self, id: i64, offset: i64, whence: i64) -> io::Result<i64> {
        let seek_from = match whence {
            0 => {
                let pos = u64::try_from(offset).map_err(|_| ErrorKind::InvalidInput)?;
                SeekFrom::Start(pos)
            }
            1 => SeekFrom::Current(offset),
            2 => SeekFrom::End(offset),
            _ => return Err(ErrorKind::InvalidInput.into()),
        };
        match &mut self.files.get_mut(&id).ok_or(ErrorKind::NotFound)?.1 {
            OpenFile::Host(f) => {
                let pos = f.seek(seek_from)?;
                i64::try_from(pos).map_err(|_| ErrorKind::InvalidInput.into())
            }
            OpenFile::Virtual {
                location,
                offset: cur,
                ..
            } => {
                let len = self
                    .virtual_fs
                    .as_mut()
                    .ok_or(ErrorKind::NotFound)?
                    .data(location)
                    .ok_or(ErrorKind::NotFound)?
                    .len();
                let base: i128 = match whence {
                    0 => 0,
                    1 => *cur as i128,
                    2 => len as i128,
                    _ => return Err(ErrorKind::InvalidInput.into()),
                };
                let target = base
                    .checked_add(offset as i128)
                    .ok_or(ErrorKind::InvalidInput)?;
                if target < 0 {
                    return Err(ErrorKind::InvalidInput.into());
                }
                let new_off = usize::try_from(target).map_err(|_| ErrorKind::InvalidInput)?;
                let pos = i64::try_from(new_off).map_err(|_| ErrorKind::InvalidInput)?;
                *cur = new_off;
                Ok(pos)
            }
        }
    }
    fn size_io(&mut self, id: i64) -> io::Result<usize> {
        match &self.files.get(&id).ok_or(ErrorKind::NotFound)?.1 {
            OpenFile::Host(f) => {
                usize::try_from(f.metadata()?.len()).map_err(|_| ErrorKind::InvalidInput.into())
            }
            OpenFile::Virtual { location, .. } => Ok(self
                .virtual_fs
                .as_mut()
                .ok_or(ErrorKind::NotFound)?
                .data(location)
                .ok_or(ErrorKind::NotFound)?
                .len()),
        }
    }
    #[cfg(test)]
    fn size(&mut self, id: i64) -> Option<usize> {
        self.size_io(id).ok()
    }
    fn metadata_io(&mut self, follow_links: bool, out: &mut [u8]) -> io::Result<usize> {
        let path = self.fs_target.take().ok_or(ErrorKind::InvalidInput)?;
        if let Some(fs) = &self.virtual_fs {
            let vpath = fs.resolve_path(&path, follow_links)?;
            fs.encode_path_metadata(&vpath, out)
        } else {
            let meta = if follow_links {
                fs::metadata(&path)?
            } else {
                fs::symlink_metadata(&path)?
            };
            host_metadata_bytes(&meta, out)
        }
    }
    fn file_metadata_io(&mut self, id: i64, out: &mut [u8]) -> io::Result<usize> {
        match &self.files.get(&id).ok_or(ErrorKind::NotFound)?.1 {
            OpenFile::Host(f) => {
                let meta = f.metadata()?;
                host_metadata_bytes(&meta, out)
            }
            OpenFile::Virtual { location, .. } => {
                let fs = self.virtual_fs.as_ref().ok_or(ErrorKind::NotFound)?;
                match location {
                    FileLocation::Linked(path) => fs.encode_path_metadata(path, out),
                    FileLocation::Unlinked(key) => {
                        let len = fs.unlinked.get(key).ok_or(ErrorKind::NotFound)?.len() as i64;
                        encode_metadata(out, len, FT_REGULAR, false, 0o100644, 0)
                    }
                }
            }
        }
    }
    fn read_link_io(&mut self, out: &mut [u8]) -> io::Result<usize> {
        let path = self.fs_target.take().ok_or(ErrorKind::InvalidInput)?;
        let target = if let Some(fs) = &self.virtual_fs {
            let vpath = fs.resolve_path(&path, false)?;
            if let Some(t) = fs.symlinks.get(&vpath) {
                t.clone()
            } else if fs.files.contains_key(&vpath) || fs.directories.contains(&vpath) {
                return Err(ErrorKind::InvalidInput.into());
            } else {
                return Err(ErrorKind::NotFound.into());
            }
        } else {
            fs::read_link(&path)?
        };
        let s = target.to_str().ok_or(ErrorKind::InvalidData)?;
        copy_text(out, s).ok_or_else(|| ErrorKind::InvalidInput.into())
    }
    fn canonicalize_io(&mut self, out: &mut [u8]) -> io::Result<usize> {
        let path = self.fs_target.take().ok_or(ErrorKind::InvalidInput)?;
        let resolved = if let Some(fs) = &self.virtual_fs {
            let vpath = fs.resolve_path(&path, true)?;
            if !fs.files.contains_key(&vpath) && !fs.directories.contains(&vpath) {
                return Err(ErrorKind::NotFound.into());
            }
            vpath
        } else {
            fs::canonicalize(&path)?
        };
        let s = resolved.to_str().ok_or(ErrorKind::InvalidData)?;
        copy_text(out, s).ok_or_else(|| ErrorKind::InvalidInput.into())
    }
    fn open_dir_io(
        &mut self,
        path: &Path,
        owner: usize,
        max_entries: usize,
        entry_buffer_bytes: usize,
    ) -> io::Result<i64> {
        let id = self.services.new_id().ok_or(ErrorKind::OutOfMemory)?;
        let dir = if let Some(fs) = &self.virtual_fs {
            let vpath = fs.resolve_path(path, true)?;
            if fs.files.contains_key(&vpath) {
                return Err(ErrorKind::NotADirectory.into());
            }
            if !fs.directories.contains(&vpath) {
                return Err(ErrorKind::NotFound.into());
            }
            let mut entries = Vec::new();
            for child in fs.children(&vpath) {
                if entries.len() == max_entries {
                    return Err(ErrorKind::OutOfMemory.into());
                }
                let name = child
                    .file_name()
                    .and_then(|n| n.to_str())
                    .ok_or(ErrorKind::InvalidData)?;
                if name.len() >= entry_buffer_bytes {
                    return Err(ErrorKind::OutOfMemory.into());
                }
                let ft = fs.entry_file_type(child).unwrap_or(FT_OTHER) as u8;
                entries.push((name.to_owned(), ft));
            }
            entries.sort_unstable_by(|a, b| a.0.cmp(&b.0));
            self.events.push((4, id));
            OpenDir::Virtual(entries.into())
        } else {
            let entries = fs::read_dir(path)?;
            #[cfg(windows)]
            let entries = Box::new(entries);
            OpenDir::Host(entries)
        };
        self.dirs.insert(id, (owner, dir));
        self.services.telemetry.on_handle_acquired();
        if let Some(scope) = &mut self.services.scope {
            scope.acquired(id);
        }
        Ok(id)
    }
    fn dir_next_io(&mut self, id: i64, out: &mut [u8]) -> io::Result<usize> {
        if out.is_empty() {
            return Err(ErrorKind::InvalidInput.into());
        }
        let (_, dir) = self.dirs.get_mut(&id).ok_or(ErrorKind::NotFound)?;
        let next = match dir {
            OpenDir::Virtual(entries) => entries.pop_front(),
            OpenDir::Host(iter) => match iter.next() {
                None => None,
                Some(res) => {
                    let entry = res?;
                    let name = entry
                        .file_name()
                        .into_string()
                        .map_err(|_| ErrorKind::InvalidData)?;
                    let ft = entry.file_type()?;
                    let tag = if ft.is_symlink() {
                        FT_SYMLINK
                    } else if ft.is_dir() {
                        FT_DIRECTORY
                    } else if ft.is_file() {
                        FT_REGULAR
                    } else {
                        FT_OTHER
                    } as u8;
                    Some((name, tag))
                }
            },
        };
        let Some((name, tag)) = next else {
            return Ok(0);
        };
        let needed = 1usize
            .checked_add(name.len())
            .ok_or(ErrorKind::InvalidInput)?;
        if needed > out.len() {
            return Err(ErrorKind::InvalidInput.into());
        }
        out[0] = tag;
        out[1..needed].copy_from_slice(name.as_bytes());
        Ok(needed)
    }
}
/// A suspended native operation retains its deadline until the frame resumes.
pub const IO_PENDING: i64 = -2;
// The list generates `Op`, `Op::ALL` and `Op::from_i64`, so no variant can be left out of either.
macro_rules! ops {
    ($($name:ident $(= $code:literal)?,)*) => {
        #[repr(i64)]
        #[derive(Debug, Clone, Copy, PartialEq, Eq)]
        pub enum Op {
            $($name $(= $code)?,)*
        }
        impl Op {
            /// Every opcode, in declaration order.
            pub const ALL: &[Op] = &[$(Op::$name,)*];
            /// Decodes an ABI opcode. Unassigned numbers return `None`.
            pub fn from_i64(op: i64) -> Option<Op> {
                struct Code;
                #[allow(non_upper_case_globals)]
                impl Code {
                    $(const $name: i64 = Op::$name as i64;)*
                }
                match op {
                    $(Code::$name => Some(Op::$name),)*
                    _ => None,
                }
            }
        }
    };
}
ops! {
    ParseDecimal,
    WriteDecimal,
    Stdout,
    Stderr,
    Stdin,
    ArgCount,
    Arg,
    CurrentDir,
    Var,
    FileOpen,
    FileCreate,
    FileRead,
    FileWrite,
    FileSize,
    FileClose,
    ClockNow,
    ClockSleep,
    RandFill,
    NetListen,
    NetConnect,
    NetAccept,
    NetSend,
    NetRecv,
    NetClose,
    NetUdpBind,
    NetTarget,
    NetSendTo,
    NetRecvFrom,
    NetLocal,
    NetPeer,
    NetTimeout,
    NetFault,
    ScopeBegin,
    ScopeTask,
    ScopeWait,
    ScopeCancel,
    ScopeEnd,
    FileExists,
    FileIsFile,
    FileIsDir,
    FileMkdir,
    FileMkdirAll,
    FileRemoveFile,
    FileRemoveDir,
    FileRename,
    FileAppend,
    FileReadDir,
    FileTarget,
    RandSecureFill,
    TlsSystem,
    TlsRoot,
    TlsName,
    TlsConnect,
    TlsSend,
    TlsRecv,
    TlsGroup,
    TlsClose,
    TlsPrepareListener,
    TlsCert,
    TlsCertFile,
    TlsKey,
    TlsKeyFile,
    TlsAccept,
    TlsMutualRoot,
    TlsMutualRootFile,
    TlsClientCa,
    TlsClientCaFile,
    TlsPeerIdentitySize,
    TlsPeerIdentity,
    TlsRequireSpiffeUri,
    TlsAddSpiffeUri,
    HmacKey,
    HmacMessage,
    HmacTag,
    HmacVerify,
    HkdfIkm,
    HkdfPrk,
    HkdfInfo,
    HkdfOutput,
    AeadKey,
    AeadNonce,
    AeadPlaintext,
    AeadCiphertext,
    AeadAad,
    AeadOutput,
    Sha256Init,
    Sha256Update,
    Sha256Finalize,
    Sha256Discard,
    FileSeek,
    FileOpenWith,
    FileOffset,
    FileReadAt,
    FileWriteAt,
    FileSyncAll,
    FileSyncData,
    FileSetLen,
    FileMetadata,
    FileSymlinkMetadata,
    FileHandleMetadata,
    FileIsSymlink,
    FileSymlink,
    FileHardLink,
    FileReadLink,
    FileCanonicalize,
    FileCopy,
    FileRemoveDirAll,
    DirOpen,
    DirNext,
    DirClose,
    NetListenOpts,
    NetUdpBindOpts,
    NetShutdown,
    NetSetNodelay,
    NetPeek,
    NetResolveHost,
    NetResolve,
    NetSimDns,
    NetScopeId,
    EnvVars,
    EnvKey,
    EnvSet,
    EnvRemove,
    EnvSetDir,
    EnvExe,
    EnvTempDir,
    EnvHomeDir,
    IsTty,
    SignalListen,
    SignalWait,
    ClockNowNs = 140,
    ClockSleepNs,
    ClockRealtime,
    ClockInstant,
    ProcessBegin = 150,
    ProcessArg,
    ProcessEnvKey,
    ProcessEnvValue,
    ProcessEnvRemove,
    ProcessEnvClear,
    ProcessCwd,
    ProcessSpawn,
    ProcessId,
    ProcessExit,
    ProcessChildId,
    ProcessWait,
    ProcessTryWait,
    ProcessKill,
    ProcessTakeStdin,
    ProcessTakeStdout,
    ProcessTakeStderr,
    ProcessPipeRead,
    ProcessPipeWrite,
    ProcessPipeClose,
    ProcessCapture,
    ProcessCaptureStderrLen,
    Zeroize = 200,
    CtEqWord,
    DecimalPrecision,
    WriteDecimalFixed,
    ChannelNew = 800,
    ChannelWaitSend,
    ChannelWaitRecv,
    ChannelSent,
    ChannelReceived,
    ChannelClosed,
    ScopeBeginMany,
    ScopePark,
    ScopeResume,
    GroupBegin = 809,
    GroupReserve,
    GroupReleasePermit,
    GroupSpawnReserved,
    GroupSelectSlot,
    GroupSelectProducer,
    GroupPopReady,
    GroupCompleteOk,
    GroupCompleteErr,
    GroupPopNext,
    GroupTakeErrorSlot,
    GroupReclaimSlot,
    GroupPopCancel,
    GroupCancelAck,
    GroupClose,
    GroupCancelAll,
    GroupQuery,
    GroupReownHandle,
    TlsAcceptRaw = 827,
    TlsHandshake,
    CoopYield = 830,
    CoopTurnBudget,
    CoopBudgetSync,
    CoopSetConfig,
    CoopGetConfig,
    BlockingSetConfig = 835,
    BlockingGetConfig,
    BlockingShutdown,
    BlockingQuery,
    BlockingRun,
    ThreadSupported = 840,
    ThreadAtomicNew,
    ThreadAtomicLoad,
    ThreadAtomicStore,
    ThreadAtomicSwap,
    ThreadAtomicAdd,
    ThreadAtomicCas,
    ThreadMutexNew,
    ThreadRwNew,
    ThreadLockRead,
    ThreadLockWrite,
    ThreadUnlock,
    ThreadValueGet,
    ThreadValueSet,
    ThreadSemaphoreNew,
    ThreadAcquire,
    ThreadTryAcquire,
    ThreadRelease,
    ThreadBarrierNew,
    ThreadWait,
    ThreadYield,
    ExecutorNew,
    ExecutorWarmUp,
    ExecutorShutdown,
    ExecutorQuery,
    ExecutorGroupAttach,
    ExecutorGroupPoll,
    ExecutorGroupCancel,
    FileReadAsync = 880,
    TempCreate = 780,
    TempPersist,
    DirIdentity,
    DirOpenBounded,
    NetUnixListen = 900,
    NetUnixConnect,
    NetJoinV4,
    NetLeaveV4,
    NetJoinV6,
    NetLeaveV6,
    NetMulticastLoopV4,
    NetMulticastLoopV6,
    NetMulticastTtl,
    NetMulticastHops,
    NetMulticastIfV4,
    NetMulticastIfV6,
    NetInterfacesSize,
    NetInterfaces,
    FileLock = 950,
    FileTryLock,
    FileUnlock,
    FileReadv,
    FileWritev,
    NetReadv,
    NetWritev,
    MmapOpen,
    MmapLength,
    MmapClose,
    MmapAddress,
    Sha512Init = 1000,
    Sha512Update,
    Sha512Finalize,
    Sha512Discard,
    Hmac512Key = 1010,
    Hmac512Message,
    Hmac512Tag,
    Hmac512Verify,
    Hkdf512Ikm,
    Hkdf512Prk,
    Hkdf512Info,
    Hkdf512Output,
    AesGcmKey,
    AesGcmNonce,
    AesGcmPlaintext,
    AesGcmCiphertext,
    AesGcmAad,
    AesGcmOutput,
    Argon2Password,
    Argon2Salt,
    Argon2Params,
    Argon2Output,
    Ed25519Generate = 1030,
    Ed25519FromSeed,
    Ed25519PublicKey,
    Ed25519SignMsg,
    Ed25519SignOut,
    Ed25519Close,
    Ed25519VerifyKey,
    Ed25519VerifyMsg,
    Ed25519VerifySig,
    X25519Generate = 1040,
    X25519FromBytes,
    X25519PublicKey,
    X25519DhPeer,
    X25519DhOut,
    X25519Close,
    MlDsa65Generate = 1050,
    MlDsa65FromSeed,
    MlDsa65PublicKey,
    MlDsa65SignMsg,
    MlDsa65SignOut,
    MlDsa65Close,
    MlDsa65VerifyKey,
    MlDsa65VerifyMsg,
    MlDsa65VerifySig,
    MlDsa87Generate = 1060,
    MlDsa87FromSeed,
    MlDsa87PublicKey,
    MlDsa87SignMsg,
    MlDsa87SignOut,
    MlDsa87Close,
    MlDsa87VerifyKey,
    MlDsa87VerifyMsg,
    MlDsa87VerifySig,
    SecretFromBytes = 1070,
    SecretGenerate,
    SecretExpose,
    SecretEq,
    SecretClose,
    CryptoClearPending,
    ParseDecimalF32 = 1100,
    WriteDecimalF32,
    WriteDecimalFixedF32,
    ZstdEncode = 1200,
    ZstdDecode,
    BrotliEncode,
    BrotliDecode,
    CompressionBudget,
    CompressionUpdate,
    CompressionFinish,
    CompressionAvailable,
    CompressionClose,
    CompressionRead,
    CompressionFlush,
    Sha384Init = 1300,
    Sha384Update,
    Sha384Finalize,
    Sha384Discard,
    Hmac384Key = 1310,
    Hmac384Message,
    Hmac384Tag,
    Hmac384Verify,
    EcdsaP256Generate = 1320,
    EcdsaP256FromBytes,
    EcdsaP256PublicKey,
    EcdsaP256SignMsg,
    EcdsaP256SignOut,
    EcdsaP256Close,
    EcdsaP256VerifyKey,
    EcdsaP256VerifyMsg,
    EcdsaP256VerifySig,
    EcdsaP384Generate = 1330,
    EcdsaP384FromBytes,
    EcdsaP384PublicKey,
    EcdsaP384SignMsg,
    EcdsaP384SignOut,
    EcdsaP384Close,
    EcdsaP384VerifyKey,
    EcdsaP384VerifyMsg,
    EcdsaP384VerifySig,
}
impl Op {
    const TLS_OPS: &[(Self, &'static str)] = &[
        (Self::TlsSystem, "core::net_tls_system"),
        (Self::TlsRoot, "core::net_tls_root"),
        (Self::TlsName, "core::net_tls_name"),
        (Self::TlsConnect, "core::net_tls_connect"),
        (Self::TlsSend, "core::net_tls_send"),
        (Self::TlsRecv, "core::net_tls_recv"),
        (Self::TlsGroup, "core::net_tls_group"),
        (Self::TlsClose, "core::net_tls_close"),
        (Self::TlsPrepareListener, "core::net_tls_prepare_listener"),
        (Self::TlsCert, "core::net_tls_cert"),
        (Self::TlsCertFile, "core::net_tls_cert_file"),
        (Self::TlsKey, "core::net_tls_key"),
        (Self::TlsKeyFile, "core::net_tls_key_file"),
        (Self::TlsAccept, "core::net_tls_accept"),
        (Self::TlsMutualRoot, "core::net_tls_mutual_root"),
        (Self::TlsMutualRootFile, "core::net_tls_mutual_root_file"),
        (Self::TlsClientCa, "core::net_tls_client_ca"),
        (Self::TlsClientCaFile, "core::net_tls_client_ca_file"),
        (
            Self::TlsPeerIdentitySize,
            "core::net_tls_peer_identity_size",
        ),
        (Self::TlsPeerIdentity, "core::net_tls_peer_identity"),
        (
            Self::TlsRequireSpiffeUri,
            "core::net_tls_require_spiffe_uri",
        ),
        (Self::TlsAddSpiffeUri, "core::net_tls_add_spiffe_uri"),
    ];

    #[cfg(test)]
    pub(crate) fn is_tls(self) -> bool {
        (Self::TlsSystem as i64..=Self::TlsAddSpiffeUri as i64).contains(&(self as i64))
            || matches!(self, Self::TlsAcceptRaw | Self::TlsHandshake)
    }

    // Appended after the original ABI opcodes. The names are shared with the replay trace.
    const PATH_OPS: &[(Self, &'static str)] = &[
        (Self::FileExists, "exists"),
        (Self::FileIsFile, "is_file"),
        (Self::FileIsDir, "is_dir"),
        (Self::FileMkdir, "mkdir"),
        (Self::FileMkdirAll, "mkdir_all"),
        (Self::FileRemoveFile, "remove_file"),
        (Self::FileRemoveDir, "remove_dir"),
        (Self::FileRename, "rename"),
        (Self::FileAppend, "append"),
        (Self::FileReadDir, "read_dir"),
        (Self::FileTarget, "target"),
    ];

    fn path_op(code: i64) -> Option<(Self, &'static str)> {
        if let Some(index) = code
            .checked_sub(Self::FileExists as i64)
            .and_then(|d| usize::try_from(d).ok())
            && let Some(found) = Self::PATH_OPS.get(index).copied()
        {
            return Some(found);
        }
        match code {
            x if x == Self::FileIsSymlink as i64 => Some((Self::FileIsSymlink, "is_symlink")),
            x if x == Self::FileSymlink as i64 => Some((Self::FileSymlink, "symlink")),
            x if x == Self::FileHardLink as i64 => Some((Self::FileHardLink, "hard_link")),
            x if x == Self::FileCopy as i64 => Some((Self::FileCopy, "copy")),
            x if x == Self::FileRemoveDirAll as i64 => {
                Some((Self::FileRemoveDirAll, "remove_dir_all"))
            }
            _ => None,
        }
    }

    const NET_EXT_OPS: &[Self] = &[
        Self::NetListenOpts,
        Self::NetUdpBindOpts,
        Self::NetShutdown,
        Self::NetSetNodelay,
        Self::NetPeek,
        Self::NetResolveHost,
        Self::NetResolve,
        Self::NetSimDns,
        Self::NetScopeId,
    ];

    const LOCAL_NET_OPS: &[(Self, &'static str)] = &[
        (Self::NetUnixListen, "core::net_unix_listen"),
        (Self::NetUnixConnect, "core::net_unix_connect"),
        (Self::NetJoinV4, "core::net_join_v4"),
        (Self::NetLeaveV4, "core::net_leave_v4"),
        (Self::NetJoinV6, "core::net_join_v6"),
        (Self::NetLeaveV6, "core::net_leave_v6"),
        (Self::NetMulticastLoopV4, "core::net_multicast_loop_v4"),
        (Self::NetMulticastLoopV6, "core::net_multicast_loop_v6"),
        (Self::NetMulticastTtl, "core::net_multicast_ttl"),
        (Self::NetMulticastHops, "core::net_multicast_hops"),
        (Self::NetMulticastIfV4, "core::net_multicast_if_v4"),
        (Self::NetMulticastIfV6, "core::net_multicast_if_v6"),
        (Self::NetInterfacesSize, "core::net_interfaces_size"),
        (Self::NetInterfaces, "core::net_interfaces"),
    ];

    fn service(op: i64) -> Option<Self> {
        if op == Self::TlsAcceptRaw as i64 {
            return Some(Self::TlsAcceptRaw);
        }
        if op == Self::TlsHandshake as i64 {
            return Some(Self::TlsHandshake);
        }
        if (Self::NetUnixListen as i64..=Self::NetInterfaces as i64).contains(&op) {
            return Self::LOCAL_NET_OPS
                .get((op - Self::NetUnixListen as i64) as usize)
                .map(|x| x.0);
        }
        if op >= Self::NetListenOpts as i64 {
            let index = usize::try_from(op - Self::NetListenOpts as i64).ok()?;
            return Self::NET_EXT_OPS.get(index).copied();
        }
        if op >= Self::TlsSystem as i64 {
            let index = usize::try_from(op - Self::TlsSystem as i64).ok()?;
            return Self::TLS_OPS.get(index).map(|x| x.0);
        }
        [
            Self::NetListen,
            Self::NetConnect,
            Self::NetAccept,
            Self::NetSend,
            Self::NetRecv,
            Self::NetClose,
            Self::NetUdpBind,
            Self::NetTarget,
            Self::NetSendTo,
            Self::NetRecvFrom,
            Self::NetLocal,
            Self::NetPeer,
            Self::NetTimeout,
            Self::NetFault,
            Self::ScopeBegin,
            Self::ScopeTask,
            Self::ScopeWait,
            Self::ScopeCancel,
            Self::ScopeEnd,
        ]
        .get(usize::try_from(op.checked_sub(Self::NetListen as i64)?).ok()?)
        .copied()
    }
    pub fn named(s: &str) -> Option<Self> {
        if s == "core::net_tls_accept_raw" {
            return Some(Self::TlsAcceptRaw);
        }
        if s == "core::net_tls_handshake" {
            return Some(Self::TlsHandshake);
        }
        if let Some((op, _)) = Self::LOCAL_NET_OPS.iter().find(|(_, name)| *name == s) {
            return Some(*op);
        }

        if let Some(op) = crate::threads::named(s) {
            return Some(op);
        }
        if let Some(op) = match s {
            "core::channel_new" => Some(Self::ChannelNew),
            "core::channel_wait_send" => Some(Self::ChannelWaitSend),
            "core::channel_wait_recv" => Some(Self::ChannelWaitRecv),
            "core::channel_sent" => Some(Self::ChannelSent),
            "core::channel_received" => Some(Self::ChannelReceived),
            "core::channel_closed" => Some(Self::ChannelClosed),
            "core::coop_yield" => Some(Self::CoopYield),
            "core::coop_set_config" => Some(Self::CoopSetConfig),
            "core::coop_get_config" => Some(Self::CoopGetConfig),
            "core::blocking_set_config" => Some(Self::BlockingSetConfig),
            "core::blocking_get_config" => Some(Self::BlockingGetConfig),
            "core::blocking_shutdown" => Some(Self::BlockingShutdown),
            "core::blocking_query" => Some(Self::BlockingQuery),
            "core::blocking_run" => Some(Self::BlockingRun),
            "core::fs_read_async" => Some(Self::FileReadAsync),
            _ => None,
        } {
            return Some(op);
        }
        if let Some(found) = processes::named(s) {
            return Some(found);
        }
        if let Some((op, _)) = Self::TLS_OPS.iter().find(|(_, name)| *name == s) {
            return Some(*op);
        }
        if let Some(name) = s.strip_prefix("core::fs_")
            && let Some((op, _)) = Self::PATH_OPS
                .iter()
                .find(|(op, n)| *op != Self::FileTarget && *n == name)
        {
            return Some(*op);
        }
        Some(match s {
            "core::net_listen" => Self::NetListen,
            "core::net_listen_opts" => Self::NetListenOpts,
            "core::net_connect" => Self::NetConnect,
            "core::net_accept" => Self::NetAccept,
            "core::net_send" => Self::NetSend,
            "core::net_recv" => Self::NetRecv,
            "core::net_peek" => Self::NetPeek,
            "core::net_shutdown" => Self::NetShutdown,
            "core::net_set_nodelay" => Self::NetSetNodelay,
            "core::net_close" => Self::NetClose,
            "core::net_udp_bind" => Self::NetUdpBind,
            "core::net_udp_bind_opts" => Self::NetUdpBindOpts,
            "core::net_target" => Self::NetTarget,
            "core::net_send_to" => Self::NetSendTo,
            "core::net_recv_from" => Self::NetRecvFrom,
            "core::net_local" => Self::NetLocal,
            "core::net_peer" => Self::NetPeer,
            "core::net_timeout" => Self::NetTimeout,
            "core::net_fault" => Self::NetFault,
            "core::net_resolve_host" => Self::NetResolveHost,
            "core::net_resolve" => Self::NetResolve,
            "core::net_sim_dns" => Self::NetSimDns,
            "core::net_scope_id" => Self::NetScopeId,
            "core::clock_now_ns" => Self::ClockNowNs,
            "core::clock_sleep_ns" => Self::ClockSleepNs,
            "core::clock_realtime" => Self::ClockRealtime,
            "core::clock_instant" => Self::ClockInstant,
            "core::clock_now" => Self::ClockNow,
            "core::clock_sleep" => Self::ClockSleep,
            "core::rand_fill" => Self::RandFill,
            "core::rand_secure_fill" => Self::RandSecureFill,
            "core::parse_decimal" => Self::ParseDecimal,
            "core::write_decimal" => Self::WriteDecimal,
            "core::write_decimal_fixed" => Self::WriteDecimalFixed,
            "core::compression_zstd_encode" => Self::ZstdEncode,
            "core::compression_zstd_decode" => Self::ZstdDecode,
            "core::compression_brotli_encode" => Self::BrotliEncode,
            "core::compression_brotli_decode" => Self::BrotliDecode,
            "core::compression_budget" => Self::CompressionBudget,
            "core::compression_update" => Self::CompressionUpdate,
            "core::compression_finish" => Self::CompressionFinish,
            "core::compression_available" => Self::CompressionAvailable,
            "core::compression_close" => Self::CompressionClose,
            "core::compression_flush" => Self::CompressionFlush,
            "core::compression_read" => Self::CompressionRead,
            "core::parse_decimal_f32" => Self::ParseDecimalF32,
            "core::write_decimal_f32" => Self::WriteDecimalF32,
            "core::write_decimal_fixed_f32" => Self::WriteDecimalFixedF32,
            "core::bytes_zeroize" => Self::Zeroize,
            "core::ct_eq_word" => Self::CtEqWord,
            "core::io_stdout" => Self::Stdout,
            "core::io_stderr" => Self::Stderr,
            "core::io_stdin" => Self::Stdin,
            "core::env_arg_count" => Self::ArgCount,
            "core::env_arg" => Self::Arg,
            "core::env_cwd" => Self::CurrentDir,
            "core::env_var" => Self::Var,
            "core::env_vars" => Self::EnvVars,
            "core::env_set" => Self::EnvSet,
            "core::env_remove" => Self::EnvRemove,
            "core::env_set_dir" => Self::EnvSetDir,
            "core::env_exe" => Self::EnvExe,
            "core::env_temp_dir" => Self::EnvTempDir,
            "core::env_home_dir" => Self::EnvHomeDir,
            "core::io_is_tty" => Self::IsTty,
            "core::signal_listen" => Self::SignalListen,
            "core::signal_wait" => Self::SignalWait,
            "core::fs_temp_create" => Self::TempCreate,
            "core::fs_lock" => Self::FileLock,
            "core::fs_try_lock" => Self::FileTryLock,
            "core::fs_unlock" => Self::FileUnlock,
            "core::fs_readv" => Self::FileReadv,
            "core::fs_writev" => Self::FileWritev,
            "core::net_readv" => Self::NetReadv,
            "core::net_writev" => Self::NetWritev,
            "core::fs_mmap_open" => Self::MmapOpen,
            "core::fs_mmap_length" => Self::MmapLength,
            "core::fs_mmap_close" => Self::MmapClose,
            "core::fs_temp_persist" => Self::TempPersist,
            "core::fs_dir_identity" => Self::DirIdentity,
            "core::fs_open_dir_bounded" => Self::DirOpenBounded,
            "core::fs_open" => Self::FileOpen,
            "core::fs_create" => Self::FileCreate,
            "core::fs_open_with" => Self::FileOpenWith,
            "core::fs_read" => Self::FileRead,
            "core::fs_write" => Self::FileWrite,
            "core::fs_read_at" => Self::FileReadAt,
            "core::fs_write_at" => Self::FileWriteAt,
            "core::fs_sync_all" => Self::FileSyncAll,
            "core::fs_sync_data" => Self::FileSyncData,
            "core::fs_set_len" => Self::FileSetLen,
            "core::fs_size" => Self::FileSize,
            "core::fs_close" => Self::FileClose,
            "core::fs_seek" => Self::FileSeek,
            "core::fs_metadata" => Self::FileMetadata,
            "core::fs_symlink_metadata" => Self::FileSymlinkMetadata,
            "core::fs_file_metadata" => Self::FileHandleMetadata,
            "core::fs_is_symlink" => Self::FileIsSymlink,
            "core::fs_symlink" => Self::FileSymlink,
            "core::fs_hard_link" => Self::FileHardLink,
            "core::fs_read_link" => Self::FileReadLink,
            "core::fs_canonicalize" => Self::FileCanonicalize,
            "core::fs_copy" => Self::FileCopy,
            "core::fs_remove_dir_all" => Self::FileRemoveDirAll,
            "core::fs_open_dir" => Self::DirOpen,
            "core::fs_dir_next" => Self::DirNext,
            "core::fs_close_dir" => Self::DirClose,
            "core::sha256_init" => Self::Sha256Init,
            "core::sha256_update" => Self::Sha256Update,
            "core::sha256_finalize" => Self::Sha256Finalize,
            "core::sha256_discard" => Self::Sha256Discard,
            "core::sha384_init" => Self::Sha384Init,
            "core::sha384_update" => Self::Sha384Update,
            "core::sha384_finalize" => Self::Sha384Finalize,
            "core::sha384_discard" => Self::Sha384Discard,
            "core::sha512_init" => Self::Sha512Init,
            "core::sha512_update" => Self::Sha512Update,
            "core::sha512_finalize" => Self::Sha512Finalize,
            "core::sha512_discard" => Self::Sha512Discard,
            "core::ed25519_generate" => Self::Ed25519Generate,
            "core::ed25519_from_seed" => Self::Ed25519FromSeed,
            "core::ed25519_public_key" => Self::Ed25519PublicKey,
            "core::ed25519_close" => Self::Ed25519Close,
            "core::ecdsa_p256_generate" => Self::EcdsaP256Generate,
            "core::ecdsa_p256_from_bytes" => Self::EcdsaP256FromBytes,
            "core::ecdsa_p256_public_key" => Self::EcdsaP256PublicKey,
            "core::ecdsa_p256_close" => Self::EcdsaP256Close,
            "core::ecdsa_p384_generate" => Self::EcdsaP384Generate,
            "core::ecdsa_p384_from_bytes" => Self::EcdsaP384FromBytes,
            "core::ecdsa_p384_public_key" => Self::EcdsaP384PublicKey,
            "core::ecdsa_p384_close" => Self::EcdsaP384Close,
            "core::x25519_generate" => Self::X25519Generate,
            "core::x25519_from_bytes" => Self::X25519FromBytes,
            "core::x25519_public_key" => Self::X25519PublicKey,
            "core::x25519_close" => Self::X25519Close,
            "core::ml_dsa65_generate" => Self::MlDsa65Generate,
            "core::ml_dsa65_from_seed" => Self::MlDsa65FromSeed,
            "core::ml_dsa65_public_key" => Self::MlDsa65PublicKey,
            "core::ml_dsa65_close" => Self::MlDsa65Close,
            "core::ml_dsa87_generate" => Self::MlDsa87Generate,
            "core::ml_dsa87_from_seed" => Self::MlDsa87FromSeed,
            "core::ml_dsa87_public_key" => Self::MlDsa87PublicKey,
            "core::ml_dsa87_close" => Self::MlDsa87Close,
            "core::secret_from_bytes" => Self::SecretFromBytes,
            "core::secret_generate" => Self::SecretGenerate,
            "core::secret_expose" => Self::SecretExpose,
            "core::secret_eq" => Self::SecretEq,
            "core::secret_close" => Self::SecretClose,
            _ => return None,
        })
    }
    pub fn can_suspend(self) -> bool {
        matches!(
            self,
            Self::ChannelWaitSend
                | Self::ChannelWaitRecv
                | Self::ClockSleep
                | Self::ClockSleepNs
                | Self::SignalWait
                | Self::NetAccept
                | Self::NetUnixConnect
                | Self::NetConnect
                | Self::NetSend
                | Self::NetRecv
                | Self::NetPeek
                | Self::NetSendTo
                | Self::NetRecvFrom
                | Self::NetReadv
                | Self::NetWritev
                | Self::NetResolve
                | Self::TlsConnect
                | Self::TlsSend
                | Self::TlsRecv
                | Self::TlsClose
                | Self::TlsAccept
                | Self::TlsAcceptRaw
                | Self::TlsHandshake
                | Self::CoopYield
                | Self::BlockingRun
                | Self::FileReadAsync
        )
    }
    pub fn writes(self) -> bool {
        if crate::threads::output_op(self) {
            return true;
        }
        matches!(
            self,
            Self::CompressionRead
                | Self::ProcessPipeRead
                | Self::ProcessCapture
                | Self::WriteDecimal
                | Self::WriteDecimalFixed
                | Self::WriteDecimalF32
                | Self::WriteDecimalFixedF32
                | Self::Zeroize
                | Self::ClockRealtime
                | Self::ClockInstant
                | Self::HmacTag
                | Self::HkdfOutput
                | Self::AeadOutput
                | Self::Sha256Finalize
                | Self::Sha384Finalize
                | Self::Hmac384Tag
                | Self::Sha512Finalize
                | Self::Hmac512Tag
                | Self::Hkdf512Output
                | Self::AesGcmOutput
                | Self::Argon2Output
                | Self::Ed25519PublicKey
                | Self::Ed25519SignOut
                | Self::EcdsaP256PublicKey
                | Self::EcdsaP256SignOut
                | Self::EcdsaP384PublicKey
                | Self::EcdsaP384SignOut
                | Self::X25519PublicKey
                | Self::X25519DhOut
                | Self::MlDsa65PublicKey
                | Self::MlDsa65SignOut
                | Self::MlDsa87PublicKey
                | Self::MlDsa87SignOut
                | Self::SecretExpose
                | Self::RandFill
                | Self::RandSecureFill
                | Self::TlsRecv
                | Self::TlsPeerIdentity
                | Self::NetRecv
                | Self::NetPeek
                | Self::NetRecvFrom
                | Self::NetLocal
                | Self::NetPeer
                | Self::NetResolve
                | Self::NetInterfaces
                | Self::Stdin
                | Self::Arg
                | Self::CurrentDir
                | Self::EnvVars
                | Self::EnvExe
                | Self::EnvTempDir
                | Self::EnvHomeDir
                | Self::Var
                | Self::FileRead
                | Self::FileReadAsync
                | Self::FileReadDir
                | Self::DirIdentity
                | Self::FileReadAt
                | Self::FileMetadata
                | Self::FileSymlinkMetadata
                | Self::FileHandleMetadata
                | Self::FileReadLink
                | Self::FileCanonicalize
                | Self::DirNext
        )
    }
}
fn decimal(text: &[u8]) -> Option<i64> {
    let s = std::str::from_utf8(text).ok()?;
    let v = s.parse::<f64>().ok()?;
    if v.is_infinite() && !matches!(s, "inf" | "+inf" | "-inf") {
        return None;
    }
    Some(if v.is_nan() { f64::NAN } else { v }.to_bits() as i64)
}
fn decimal_text(buf: &mut [u8], bits: i64) -> Option<usize> {
    let v = f64::from_bits(bits as u64);
    let mut dest = std::io::Cursor::new(buf);
    if v != 0.0 && v.is_finite() && !(1e-6..1e21).contains(&v.abs()) {
        write!(dest, "{v:e}").ok()?;
    } else {
        write!(dest, "{v}").ok()?;
    }
    usize::try_from(dest.position()).ok()
}
// A finite binary64 has at most 309 integer and 1074 fractional digits.
// Format into bounded storage so a short destination never sees a partial write.
fn fixed_decimal_text(buf: &mut [u8], bits: i64, decimals: i64) -> Option<usize> {
    let value = f64::from_bits(bits as u64);
    let precision = usize::try_from(decimals.min(1074)).ok()?;
    let mut scratch = [0u8; 1385];
    let mut out = std::io::Cursor::new(&mut scratch[..]);
    write!(out, "{value:.precision$}").ok()?;
    let digits = out.position() as usize;
    let extra = if value.is_finite() {
        usize::try_from(decimals - precision as i64).ok()?
    } else {
        0
    };
    let total = digits.checked_add(extra)?;
    let dest = buf.get_mut(..total)?;
    dest[..digits].copy_from_slice(&scratch[..digits]);
    dest[digits..].fill(b'0');
    Some(total)
}
fn copy_text(buf: &mut [u8], text: &str) -> Option<usize> {
    let dest = buf.get_mut(..text.len())?;
    dest.copy_from_slice(text.as_bytes());
    Some(text.len())
}
impl FileTable {
    fn path_operation(&mut self, op: Op, buf: &[u8], owner: usize) -> io::Result<i64> {
        if op == Op::FileTarget {
            self.fs_target = Self::path(buf).map(Path::to_owned);
            return self
                .fs_target
                .as_ref()
                .map(|_| 0)
                .ok_or_else(|| ErrorKind::InvalidInput.into());
        }
        if op == Op::FileAppend {
            return self.open_file(buf, op, owner);
        }
        let now_ms = self.services.clock_now();
        if op == Op::FileRename {
            let from = self.fs_target.take().ok_or(ErrorKind::InvalidInput)?;
            let to = Self::path(buf).ok_or(ErrorKind::InvalidInput)?;
            if let Some(fs) = &mut self.virtual_fs {
                let directory = Self::requires_directory(&from) || Self::requires_directory(to);
                let from_v = fs.resolve_path(&from, false)?;
                let to_v = fs.resolve_path(to, false)?;
                if directory && fs.files.contains_key(&from_v) {
                    return Err(ErrorKind::NotADirectory.into());
                }
                fs.rename(&from_v, &to_v, &mut self.files)?;
            } else {
                fs::rename(from, to)?;
            }
            return Ok(0);
        }
        if op == Op::FileSymlink {
            let target = self.fs_target.take().ok_or(ErrorKind::InvalidInput)?;
            let link = Self::path(buf).ok_or(ErrorKind::InvalidInput)?;
            if let Some(fs) = &mut self.virtual_fs {
                if Self::requires_directory(link) {
                    return Err(ErrorKind::InvalidInput.into());
                }
                let link_v = fs.resolve_path(link, false)?;
                if fs.exists_exact(&link_v) {
                    return Err(ErrorKind::AlreadyExists.into());
                }
                let parent = link_v.parent().ok_or(ErrorKind::InvalidInput)?;
                if !fs.directories.contains(parent) {
                    return Err(if fs.files.contains_key(parent) {
                        ErrorKind::NotADirectory
                    } else {
                        ErrorKind::NotFound
                    }
                    .into());
                }
                fs.symlinks.insert(link_v.clone(), target);
                fs.mtimes.insert(link_v, now_ms);
            } else {
                host_symlink(&target, link)?;
            }
            return Ok(0);
        }
        if op == Op::FileHardLink {
            let src = self.fs_target.take().ok_or(ErrorKind::InvalidInput)?;
            let dst = Self::path(buf).ok_or(ErrorKind::InvalidInput)?;
            if let Some(fs) = &mut self.virtual_fs {
                if Self::requires_directory(&src) || Self::requires_directory(dst) {
                    return Err(ErrorKind::InvalidInput.into());
                }
                let src_v = fs.resolve_path(&src, true)?;
                if fs.directories.contains(&src_v) {
                    return Err(ErrorKind::PermissionDenied.into());
                }
                let data = fs.files.get(&src_v).ok_or(ErrorKind::NotFound)?.clone();
                let dst_v = fs.resolve_path(dst, false)?;
                if fs.exists_exact(&dst_v) {
                    return Err(ErrorKind::AlreadyExists.into());
                }
                let parent = dst_v.parent().ok_or(ErrorKind::InvalidInput)?;
                if !fs.directories.contains(parent) {
                    return Err(if fs.files.contains_key(parent) {
                        ErrorKind::NotADirectory
                    } else {
                        ErrorKind::NotFound
                    }
                    .into());
                }
                let ino = if let Some(&existing) = fs.inodes.get(&src_v) {
                    existing
                } else {
                    fs.next_inode += 1;
                    let id = fs.next_inode;
                    fs.inodes.insert(src_v.clone(), id);
                    id
                };
                fs.inodes.insert(dst_v.clone(), ino);
                fs.files.insert(dst_v.clone(), data);
                let mtime = fs.mtimes.get(&src_v).copied().unwrap_or(now_ms);
                fs.mtimes.insert(dst_v, mtime);
            } else {
                fs::hard_link(src, dst)?;
            }
            return Ok(0);
        }
        if op == Op::FileCopy {
            let from = self.fs_target.take().ok_or(ErrorKind::InvalidInput)?;
            let to = Self::path(buf).ok_or(ErrorKind::InvalidInput)?;
            if let Some(fs) = &mut self.virtual_fs {
                if Self::requires_directory(&from) || Self::requires_directory(to) {
                    return Err(ErrorKind::IsADirectory.into());
                }
                let from_v = fs.resolve_path(&from, true)?;
                if fs.directories.contains(&from_v) {
                    return Err(ErrorKind::IsADirectory.into());
                }
                let data = fs.files.get(&from_v).ok_or(ErrorKind::NotFound)?.clone();
                let to_v = fs.resolve_path(to, true)?;
                if fs.directories.contains(&to_v) {
                    return Err(ErrorKind::IsADirectory.into());
                }
                let parent = to_v.parent().ok_or(ErrorKind::InvalidInput)?;
                if !fs.directories.contains(parent) {
                    return Err(if fs.files.contains_key(parent) {
                        ErrorKind::NotADirectory
                    } else {
                        ErrorKind::NotFound
                    }
                    .into());
                }
                let len = i64::try_from(data.len()).map_err(|_| ErrorKind::InvalidInput)?;
                fs.files.insert(to_v.clone(), data);
                fs.sync_linked_inode(&to_v, now_ms);
                return Ok(len);
            }
            let copied = fs::copy(from, to)?;
            return i64::try_from(copied).map_err(|_| ErrorKind::InvalidInput.into());
        }
        let path = Self::path(buf).ok_or(ErrorKind::InvalidInput)?;
        if let Some(fs) = &mut self.virtual_fs {
            let directory = Self::requires_directory(path);
            let follow_final = matches!(op, Op::FileExists | Op::FileIsFile | Op::FileIsDir);
            let vpath = fs.resolve_path(path, follow_final)?;
            if (directory && fs.files.contains_key(&vpath))
                || vpath
                    .ancestors()
                    .skip(1)
                    .any(|part| fs.files.contains_key(part))
            {
                return Err(ErrorKind::NotADirectory.into());
            }
            return fs.apply(op, &vpath, &mut self.files, now_ms);
        }
        match op {
            Op::FileExists | Op::FileIsFile | Op::FileIsDir => match fs::metadata(path) {
                Ok(metadata) => Ok(match op {
                    Op::FileIsFile => metadata.is_file(),
                    Op::FileIsDir => metadata.is_dir(),
                    _ => true,
                }
                .into()),
                Err(error) if error.kind() == ErrorKind::NotFound => Ok(0),
                Err(error) => Err(error),
            },
            Op::FileIsSymlink => match fs::symlink_metadata(path) {
                Ok(metadata) => Ok(metadata.file_type().is_symlink().into()),
                Err(error) if error.kind() == ErrorKind::NotFound => Ok(0),
                Err(error) => Err(error),
            },
            Op::FileMkdir => fs::create_dir(path).map(|()| 0),
            Op::FileMkdirAll => fs::create_dir_all(path).map(|()| 0),
            Op::FileRemoveFile => fs::remove_file(path).map(|()| 0),
            Op::FileRemoveDir => fs::remove_dir(path).map(|()| 0),
            Op::FileRemoveDirAll => fs::remove_dir_all(path).map(|()| 0),
            _ => Err(ErrorKind::InvalidInput.into()),
        }
    }

    /// Return a complete NUL-delimited list, sorted by UTF-8 bytes. Keeping the
    /// result compact lets the interpreter write only occupied virtual memory.
    pub fn read_directory(&mut self, limit: usize) -> Result<Vec<u8>, i64> {
        let bytes = self.directory_bytes(limit);
        self.services.record(|| {
            format!(
                "fs.read_dir {:?} {}",
                bytes.as_ref().ok().map(Vec::len),
                trout_core::sha256_prefixed(bytes.as_deref().unwrap_or_default())
            )
        });
        bytes
    }

    fn directory_bytes(&mut self, limit: usize) -> Result<Vec<u8>, i64> {
        let path = self
            .fs_target
            .take()
            .ok_or_else(|| io_error_code(ErrorKind::InvalidInput))?;
        let mut names = Vec::new();
        let mut size: usize = 0;
        // Limit temporary storage before collecting an entry. Never expose a partial listing.
        let mut add = |name: &std::ffi::OsStr| -> Result<(), i64> {
            let s = name
                .to_str()
                .ok_or_else(|| io_error_code(ErrorKind::InvalidData))?;
            size = size
                .checked_add(s.len())
                .and_then(|n| n.checked_add(1))
                .ok_or(-1)?;
            if size > limit {
                return Err(-1);
            }
            names.push(s.to_owned());
            Ok(())
        };
        if let Some(fs) = &self.virtual_fs {
            let path = fs
                .resolve_path(&path, true)
                .map_err(|e| io_error_code(e.kind()))?;
            if fs.files.contains_key(&path) {
                return Err(io_error_code(ErrorKind::NotADirectory));
            }
            if !fs.directories.contains(&path) {
                return Err(io_error_code(ErrorKind::NotFound));
            }
            for child in fs.children(&path) {
                add(child
                    .file_name()
                    .ok_or_else(|| io_error_code(ErrorKind::InvalidData))?)?;
            }
        } else {
            let entries = fs::read_dir(path).map_err(|e| io_error_code(e.kind()))?;
            for entry in entries {
                let entry = entry.map_err(|e| io_error_code(e.kind()))?;
                add(&entry.file_name())?;
            }
        }
        names.sort_unstable();
        let mut bytes = Vec::with_capacity(size);
        for name in names {
            bytes.extend_from_slice(name.as_bytes());
            bytes.push(0);
        }
        Ok(bytes)
    }

    /// All-subsystem router, for the MIR interpreter and unit tests. Compiled code calls
    /// each subsystem's own entry point instead, so it links only the subsystems it uses.
    pub fn input(&mut self, op: i64, buf: &[u8], arg: i64, owner: usize) -> i64 {
        match Op::from_i64(op).map_or(Subsystem::Core, Op::subsystem) {
            Subsystem::Core => self.core_input(op, buf, arg, owner),
            Subsystem::Fs => self.fs_input(op, buf, arg, owner),
            Subsystem::Net => self.net_input(op, buf, arg, owner),
            Subsystem::Tls => self.tls_input(op, buf, arg, owner),
            Subsystem::Compress => self.compress_input(op, buf, arg, owner),
            Subsystem::CryptoHash => self.crypto_hash_input(op, buf, arg, owner),
            Subsystem::CryptoAead => self.crypto_aead_input(op, buf, arg, owner),
            Subsystem::CryptoSig => self.crypto_sig_input(op, buf, arg, owner),
            Subsystem::Process => self.subprocess_input(op, buf, arg, owner),
            Subsystem::Thread => self.thread_input(op, buf, arg, owner),
        }
    }
    /// All-subsystem router for output ops; see `input`.
    pub fn output(&mut self, op: i64, buf: &mut [u8], arg: i64) -> i64 {
        match Op::from_i64(op).map_or(Subsystem::Core, Op::subsystem) {
            Subsystem::Core => self.core_output(op, buf, arg),
            Subsystem::Fs => self.fs_output(op, buf, arg),
            Subsystem::Net => self.net_output(op, buf, arg),
            Subsystem::Tls => self.tls_output(op, buf, arg),
            Subsystem::Compress => self.compress_output(op, buf, arg),
            Subsystem::CryptoHash => self.crypto_hash_output(op, buf, arg),
            Subsystem::CryptoAead => self.crypto_aead_output(op, buf, arg),
            Subsystem::CryptoSig => self.crypto_sig_output(op, buf, arg),
            Subsystem::Process => self.subprocess_output(op, buf, arg),
            Subsystem::Thread => self.thread_output(op, buf, arg),
        }
    }
    /// One subsystem's entry point, for tests that probe it with every op.
    #[cfg(test)]
    fn subsystem_input(&mut self, sub: Subsystem, op: i64, buf: &[u8], arg: i64) -> i64 {
        match sub {
            Subsystem::Core => self.core_input(op, buf, arg, 0),
            Subsystem::Fs => self.fs_input(op, buf, arg, 0),
            Subsystem::Net => self.net_input(op, buf, arg, 0),
            Subsystem::Tls => self.tls_input(op, buf, arg, 0),
            Subsystem::Compress => self.compress_input(op, buf, arg, 0),
            Subsystem::CryptoHash => self.crypto_hash_input(op, buf, arg, 0),
            Subsystem::CryptoAead => self.crypto_aead_input(op, buf, arg, 0),
            Subsystem::CryptoSig => self.crypto_sig_input(op, buf, arg, 0),
            Subsystem::Process => self.subprocess_input(op, buf, arg, 0),
            Subsystem::Thread => self.thread_input(op, buf, arg, 0),
        }
    }
    #[cfg(test)]
    fn subsystem_output(&mut self, sub: Subsystem, op: i64, buf: &mut [u8], arg: i64) -> i64 {
        match sub {
            Subsystem::Core => self.core_output(op, buf, arg),
            Subsystem::Fs => self.fs_output(op, buf, arg),
            Subsystem::Net => self.net_output(op, buf, arg),
            Subsystem::Tls => self.tls_output(op, buf, arg),
            Subsystem::Compress => self.compress_output(op, buf, arg),
            Subsystem::CryptoHash => self.crypto_hash_output(op, buf, arg),
            Subsystem::CryptoAead => self.crypto_aead_output(op, buf, arg),
            Subsystem::CryptoSig => self.crypto_sig_output(op, buf, arg),
            Subsystem::Process => self.subprocess_output(op, buf, arg),
            Subsystem::Thread => self.thread_output(op, buf, arg),
        }
    }

    /// Core ops: decimal text, the standard streams, environment, clock, entropy, signals
    /// and scheduling. Core reaches other subsystems' state only through slot vtables.
    fn core_input(&mut self, op: i64, buf: &[u8], arg: i64, owner: usize) -> i64 {
        if !slots::admit(Subsystem::Core, op) {
            return UNKNOWN_OP;
        }
        if op == Op::DecimalPrecision as i64 {
            self.decimal_precision = Some(arg);
            return 0;
        }
        if op == Op::CtEqWord as i64 {
            let word = arg.to_le_bytes();
            return word.get(..buf.len()).is_some_and(|b| ct_eq(buf, b)) as i64;
        }
        if let Some(code) = self.catch_sigpipe(op, &[Op::Stdout, Op::Stderr]) {
            return code;
        }
        if op == Op::SignalListen as i64 || op == Op::SignalWait as i64 {
            return self.services.signal(arg, op == Op::SignalWait as i64);
        }
        if op == Op::IsTty as i64 {
            use std::io::IsTerminal;
            return i64::from(
                !self.services.is_sim()
                    && !cfg!(all(target_family = "wasm", not(target_os = "wasi")))
                    && match arg {
                        0 => std::io::stdin().is_terminal(),
                        1 => std::io::stdout().is_terminal(),
                        2 => std::io::stderr().is_terminal(),
                        _ => false,
                    },
            );
        }
        if (Op::EnvKey as i64..=Op::EnvSetDir as i64).contains(&op) {
            if self.services.is_sim() || cfg!(target_family = "wasm") {
                return io_error_code(ErrorKind::Unsupported);
            }
            let result = if op == Op::EnvKey as i64 {
                self.environment.stage_key(buf);
                Ok(())
            } else if op == Op::EnvSet as i64 {
                self.environment.set(buf)
            } else if op == Op::EnvRemove as i64 {
                self.environment.remove(buf)
            } else {
                Self::path(buf)
                    .ok_or_else(|| io::Error::from(ErrorKind::InvalidInput))
                    .and_then(std::env::set_current_dir)
            };
            return result.map_or_else(|e| io_error_code(e.kind()), |()| 0);
        }
        if (Op::ChannelNew as i64..=Op::ScopeResume as i64).contains(&op) {
            return self.services.channel_operation(op, arg);
        }
        if (Op::GroupBegin as i64..=Op::GroupReownHandle as i64).contains(&op) {
            return self.group_operation(op, buf, arg, owner);
        }
        if (Op::CoopYield as i64..=Op::CoopGetConfig as i64).contains(&op) {
            return self.services.coop_operation(op, buf, arg);
        }
        if (Op::BlockingSetConfig as i64..=Op::BlockingRun as i64).contains(&op) {
            return self.services.blocking_operation(op, buf, arg);
        }
        // The only Core ops in the service table are the scope ops.
        if let Some(op) = Op::service(op) {
            let result = self.services.schedule(op, arg);
            if result == 0
                && op == Op::ScopeCancel
                && let Some(scope) = &mut self.services.scope
            {
                // The wait has been acknowledged. Drop the cancelled child's linear handles
                // before running its lexical pool cleanups, including handles backed by a parent.
                for id in scope.cancelled_handles().into_iter().rev() {
                    self.release_handle(id);
                }
            }
            return result;
        }
        if op == Op::ClockNow as i64 {
            return self.services.clock_now();
        }
        if op == Op::ClockNowNs as i64 {
            return self.services.clock_now_ns();
        }
        if op == Op::ClockSleepNs as i64 {
            let Ok(fraction) = buf.try_into() else {
                return io_error_code(ErrorKind::InvalidInput);
            };
            return self
                .services
                .sleep_for(Op::ClockSleepNs, arg, i64::from_le_bytes(fraction));
        }
        if op == Op::ClockSleep as i64 {
            return self.services.sleep_for(Op::ClockSleep, arg, 0);
        }
        if op == Op::ParseDecimal as i64 {
            return decimal(buf).unwrap_or(0x7ff8000000000001);
        }
        if op == Op::ParseDecimalF32 as i64 {
            return crate::decimal_f32::parse_decimal_f32(buf);
        }
        let n = match op {
            _ if self.virtual_fs.is_some() => None,
            x if x == Op::Stdout as i64 => {
                let mut out = std::io::stdout().lock();
                return match out.write_all(buf).and_then(|()| out.flush()) {
                    Ok(()) => i64::try_from(buf.len()).unwrap_or(-1),
                    Err(e) => io_error_code(e.kind()),
                };
            }
            x if x == Op::Stderr as i64 => {
                return match std::io::stderr().lock().write_all(buf) {
                    Ok(()) => i64::try_from(buf.len()).unwrap_or(-1),
                    Err(e) => io_error_code(e.kind()),
                };
            }
            x if x == Op::ArgCount as i64 => Some(std::env::args_os().count()),
            _ => None,
        };
        n.and_then(|x| i64::try_from(x).ok()).unwrap_or(-1)
    }

    /// Native writes that may hit a closed pipe first ignore SIGPIPE, so they fail with an
    /// error code instead of killing the process. `None` lets the op proceed.
    fn catch_sigpipe(&self, op: i64, writes: &[Op]) -> Option<i64> {
        #[cfg(unix)]
        if !self.services.is_sim()
            && writes.iter().any(|write| *write as i64 == op)
            && let Err(e) = crate::sigpipe::catch_sigpipe()
        {
            return Some(io_error_code(e.kind()));
        }
        #[cfg(not(unix))]
        let _ = (op, writes);
        None
    }

    /// Fs ops: files, directories, locks, temporary files and mappings.
    fn fs_input(&mut self, op: i64, buf: &[u8], arg: i64, owner: usize) -> i64 {
        if !slots::admit(Subsystem::Fs, op) {
            return UNKNOWN_OP;
        }
        if (Op::MmapOpen as i64..=Op::MmapAddress as i64).contains(&op) {
            return self.mapping_op(op, buf, arg, owner);
        }
        if (Op::FileLock as i64..=Op::FileUnlock as i64).contains(&op) {
            let result = self
                .file_lock(op, arg, buf == b"x")
                .map_or_else(fs_error_code, i64::from);
            self.services
                .record(|| format!("fs.lock {op} {arg} {result}"));
            return result;
        }
        if let Some(code) = self.catch_sigpipe(op, &[Op::FileWrite, Op::FileWriteAt]) {
            return code;
        }
        if op == Op::TempCreate as i64 {
            let result = self.create_temp(buf, owner).unwrap_or_else(fs_error_code);
            self.services.record(|| {
                format!(
                    "fs.temp_create {result} {}",
                    trout_core::sha256_prefixed(buf)
                )
            });
            return result;
        }
        if op == Op::TempPersist as i64 {
            let result = self
                .persist_temp(arg, buf)
                .map_or_else(fs_error_code, |()| 0);
            self.services.record(|| {
                format!(
                    "fs.temp_persist {arg} {result} {}",
                    trout_core::sha256_prefixed(buf)
                )
            });
            return result;
        }
        if op == Op::DirOpenBounded as i64 {
            let Some(path) = self.fs_target.take() else {
                return io_error_code(ErrorKind::InvalidInput);
            };
            let Ok(limit) = usize::try_from(arg) else {
                return io_error_code(ErrorKind::InvalidInput);
            };
            let result = self
                .open_dir_io(&path, owner, limit, buf.len())
                .unwrap_or_else(fs_error_code);
            self.services
                .record(|| format!("fs.open_dir_bounded {arg} {} {result}", buf.len()));
            return result;
        }
        if let Some((op, name)) = Op::path_op(op) {
            let result = match self.path_operation(op, buf, owner) {
                Ok(v) => v,
                Err(e) => fs_error_code(e),
            };
            self.services
                .record(|| format!("fs.{name} {result} {}", trout_core::sha256_prefixed(buf)));
            return result;
        }
        if op == Op::FileOffset as i64 {
            self.fs_offset = Some(arg);
            return 0;
        }
        if op == Op::FileSeek as i64 {
            if buf.len() != 16 {
                return io_error_code(ErrorKind::InvalidInput);
            }
            let offset = i64::from_le_bytes(buf[..8].try_into().unwrap());
            let whence = i64::from_le_bytes(buf[8..16].try_into().unwrap());
            let result = match self.seek_io(arg, offset, whence) {
                Ok(pos) => pos,
                Err(e) => fs_error_code(e),
            };
            self.services
                .record(|| format!("fs.seek {arg} {offset} {whence} {result}"));
            return result;
        }
        if op == Op::FileSetLen as i64 {
            if buf.len() != 8 {
                return io_error_code(ErrorKind::InvalidInput);
            }
            let size = i64::from_le_bytes(buf[..8].try_into().unwrap());
            let result = match self.set_len_io(arg, size) {
                Ok(v) => v,
                Err(e) => fs_error_code(e),
            };
            self.services
                .record(|| format!("fs.set_len {arg} {size} {result}"));
            return result;
        }
        match op {
            x if x == Op::FileOpen as i64 || x == Op::FileCreate as i64 => {
                let create = x == Op::FileCreate as i64;
                let mode = if create { Op::FileCreate } else { Op::FileOpen };
                let result = match self.open_file(buf, mode, owner) {
                    Ok(id) => id,
                    Err(e) => fs_error_code(e),
                };
                self.services.record(|| {
                    format!(
                        "fs.open {create} {result} {}",
                        trout_core::sha256_prefixed(buf)
                    )
                });
                result
            }
            x if x == Op::FileOpenWith as i64 => {
                let result = match self.open_with_flags(buf, arg, owner, false, 6) {
                    Ok(id) => id,
                    Err(e) => fs_error_code(e),
                };
                self.services.record(|| {
                    format!(
                        "fs.open_with {arg} {result} {}",
                        trout_core::sha256_prefixed(buf)
                    )
                });
                result
            }
            x if x == Op::FileWrite as i64 => {
                let res = self.write_io(arg, buf);
                let ok_len = res.as_ref().ok().copied();
                self.services.record(|| {
                    format!(
                        "fs.write {arg} {ok_len:?} {}",
                        trout_core::sha256_prefixed(buf)
                    )
                });
                match res {
                    Ok(n) => i64::try_from(n).unwrap_or(-1),
                    Err(e) => fs_error_code(e),
                }
            }
            x if x == Op::FileWriteAt as i64 => {
                let Some(offset) = self.fs_offset.take() else {
                    return io_error_code(ErrorKind::InvalidInput);
                };
                let res = self.write_at_io(arg, offset, buf);
                let ok_len = res.as_ref().ok().copied();
                self.services.record(|| {
                    format!(
                        "fs.write_at {arg} {offset} {ok_len:?} {}",
                        trout_core::sha256_prefixed(buf)
                    )
                });
                match res {
                    Ok(n) => i64::try_from(n).unwrap_or(-1),
                    Err(e) => fs_error_code(e),
                }
            }
            x if x == Op::FileSyncAll as i64 || x == Op::FileSyncData as i64 => {
                let data_only = x == Op::FileSyncData as i64;
                let result = match self.sync_io(arg, data_only) {
                    Ok(v) => v,
                    Err(e) => fs_error_code(e),
                };
                self.services.record(|| {
                    format!(
                        "{} {arg} {result}",
                        if data_only {
                            "fs.sync_data"
                        } else {
                            "fs.sync_all"
                        }
                    )
                });
                result
            }
            x if x == Op::FileSize as i64 => {
                let res = self.size_io(arg);
                let ok_len = res.as_ref().ok().copied();
                self.services.record(|| format!("fs.size {arg} {ok_len:?}"));
                match res {
                    Ok(n) => i64::try_from(n).unwrap_or(-1),
                    Err(e) => fs_error_code(e),
                }
            }
            x if x == Op::FileClose as i64 => {
                if self.close(arg) {
                    0
                } else {
                    -1
                }
            }
            x if x == Op::DirOpen as i64 => {
                let result = match Self::path(buf)
                    .ok_or_else(|| io::Error::from(ErrorKind::InvalidInput))
                    .and_then(|path| self.open_dir_io(path, owner, usize::MAX, usize::MAX))
                {
                    Ok(id) => id,
                    Err(e) => fs_error_code(e),
                };
                self.services.record(|| {
                    format!("fs.open_dir {result} {}", trout_core::sha256_prefixed(buf))
                });
                result
            }
            x if x == Op::DirClose as i64 => i64::from(self.close_dir(arg)) - 1,
            _ => -1,
        }
    }

    /// Net ops. They never reach TLS code.
    fn net_input(&mut self, op: i64, buf: &[u8], arg: i64, owner: usize) -> i64 {
        if !slots::admit(Subsystem::Net, op) {
            return UNKNOWN_OP;
        }
        match Op::service(op) {
            Some(op) => self.services.net_input(op, buf, arg, owner),
            None => -1,
        }
    }

    /// Tls ops.
    fn tls_input(&mut self, op: i64, buf: &[u8], arg: i64, owner: usize) -> i64 {
        if !slots::admit(Subsystem::Tls, op) {
            return UNKNOWN_OP;
        }
        match Op::service(op) {
            Some(op) => self.services.tls_input(op, buf, arg, owner),
            None => -1,
        }
    }

    /// Process ops: the current process and staged subprocesses.
    fn subprocess_input(&mut self, op: i64, buf: &[u8], arg: i64, owner: usize) -> i64 {
        if !slots::admit(Subsystem::Process, op) {
            return UNKNOWN_OP;
        }
        if let Some(code) = self.catch_sigpipe(op, &[Op::ProcessPipeWrite]) {
            return code;
        }
        match processes::operation(op) {
            Some(op) => self
                .process_input(op, buf, arg, owner)
                .unwrap_or_else(|e| io_error_code(e.kind())),
            None => -1,
        }
    }

    /// Thread ops. Wasm has no threads, and the thread slot answers every op with -4 there.
    fn thread_input(&mut self, op: i64, buf: &[u8], arg: i64, owner: usize) -> i64 {
        if !slots::admit(Subsystem::Thread, op) {
            return UNKNOWN_OP;
        }
        match crate::threads::operation(op) {
            Some(op) if crate::threads::is_executor_op(op) => {
                crate::threads::executor_input(self, op, buf, arg, owner)
            }
            Some(op) => {
                let result = self
                    .slot_mut::<crate::threads::Resources>()
                    .input(op, buf, arg, owner);
                if result > 0 && crate::threads::creates(op) {
                    self.services.telemetry.on_handle_acquired();
                }
                result
            }
            None => -1,
        }
    }

    /// Core output ops; see `core_input`.
    fn core_output(&mut self, op: i64, buf: &mut [u8], arg: i64) -> i64 {
        if !slots::admit(Subsystem::Core, op) {
            return UNKNOWN_OP;
        }
        if op == Op::Zeroize as i64 {
            use zeroize::Zeroize;
            buf.zeroize();
            return buf.len() as i64;
        }
        if op == Op::EnvVars as i64 {
            if self.services.is_sim() || cfg!(all(target_family = "wasm", not(target_os = "wasi")))
            {
                return io_error_code(ErrorKind::Unsupported);
            }
            return self
                .environment
                .write_vars(buf)
                .map_or_else(|e| io_error_code(e.kind()), |n| n as i64);
        }
        if (Op::EnvExe as i64..=Op::EnvHomeDir as i64).contains(&op) {
            if self.services.is_sim() || cfg!(target_family = "wasm") {
                return io_error_code(ErrorKind::Unsupported);
            }
            let path = if op == Op::EnvExe as i64 {
                std::env::current_exe()
            } else if op == Op::EnvHomeDir as i64 {
                self.environment.home_dir()
            } else {
                Ok(self.environment.temp_dir())
            };
            return path
                .and_then(|p| {
                    let text = p.to_str().ok_or(ErrorKind::InvalidData)?;
                    copy_text(buf, text).ok_or(ErrorKind::OutOfMemory.into())
                })
                .map_or_else(|e| io_error_code(e.kind()), |n| n as i64);
        }
        if let Some(op) = Op::service(op) {
            return self.services.unserved_output(op, arg);
        }
        if op == Op::ClockRealtime as i64 || op == Op::ClockInstant as i64 {
            return self
                .services
                .clock_snapshot(op == Op::ClockRealtime as i64, buf);
        }
        if op == Op::RandFill as i64 {
            return self.services.random(buf);
        }
        if op == Op::RandSecureFill as i64 {
            return self.services.secure_random(buf);
        }
        if op == Op::WriteDecimalF32 as i64 {
            return crate::decimal_f32::write_decimal_f32(buf, arg);
        }
        if op == Op::WriteDecimalFixedF32 as i64 {
            return self.decimal_precision.take().map_or(-1, |precision| {
                usize::try_from(precision).map_or(-1, |p| {
                    crate::decimal_f32::write_decimal_fixed_f32(buf, arg, p)
                })
            });
        }
        let n = match op {
            x if x == Op::WriteDecimal as i64 => decimal_text(buf, arg),
            x if x == Op::WriteDecimalFixed as i64 => self
                .decimal_precision
                .take()
                .and_then(|precision| fixed_decimal_text(buf, arg, precision)),
            _ if self.virtual_fs.is_some() => None,
            x if x == Op::Stdin as i64 => {
                return match std::io::stdin().lock().read(buf) {
                    Ok(n) => i64::try_from(n).unwrap_or(-1),
                    Err(e) => io_error_code(e.kind()),
                };
            }
            x if x == Op::Arg as i64 => usize::try_from(arg)
                .ok()
                .and_then(|i| std::env::args_os().nth(i))
                .and_then(|s| copy_text(buf, s.to_str()?)),
            x if x == Op::CurrentDir as i64 => std::env::current_dir()
                .ok()
                .and_then(|p| copy_text(buf, p.to_str()?)),
            x if x == Op::Var as i64 => usize::try_from(arg)
                .ok()
                .and_then(|n| std::str::from_utf8(buf.get(..n)?).ok())
                .filter(|s| !s.is_empty() && !s.contains(['=', '\0']))
                .and_then(|s| self.environment.get(s))
                .and_then(|s| copy_text(buf, s.to_str()?)),
            _ => None,
        };
        n.and_then(|x| i64::try_from(x).ok()).unwrap_or(-1)
    }

    /// Fs output ops; see `fs_input`.
    fn fs_output(&mut self, op: i64, buf: &mut [u8], arg: i64) -> i64 {
        if !slots::admit(Subsystem::Fs, op) {
            return UNKNOWN_OP;
        }
        if op == Op::DirIdentity as i64 {
            let result = self.dir_identity(buf).unwrap_or_else(fs_error_code);
            self.services.record(|| format!("fs.dir_identity {result}"));
            return result;
        }
        if op == Op::FileReadDir as i64 {
            let entries = match self.read_directory(buf.len()) {
                Ok(entries) => entries,
                Err(code) => return code,
            };
            buf[..entries.len()].copy_from_slice(&entries);
            return entries.len() as i64;
        }
        match op {
            x if x == Op::FileReadAsync as i64 => {
                if let Some(fs) = &self.virtual_fs {
                    let res = (|| -> io::Result<usize> {
                        if arg < 0 {
                            return Err(ErrorKind::InvalidInput.into());
                        }
                        let path = self.fs_target.take().ok_or(ErrorKind::InvalidInput)?;
                        if Self::requires_directory(&path) {
                            return Err(ErrorKind::IsADirectory.into());
                        }
                        let vpath = fs.resolve_path(&path, true)?;
                        if fs.directories.contains(&vpath) {
                            return Err(ErrorKind::IsADirectory.into());
                        }
                        let data = fs.files.get(&vpath).ok_or(ErrorKind::NotFound)?;
                        let n = data.len().min(buf.len());
                        buf[..n].copy_from_slice(&data[..n]);
                        Ok(n)
                    })();
                    let ok_len = res.as_ref().ok().copied();
                    self.services.record(|| {
                        format!(
                            "fs.read_async {arg} {ok_len:?} {}",
                            trout_core::sha256_prefixed(&buf[..ok_len.unwrap_or(0)])
                        )
                    });
                    match res {
                        Ok(n) => i64::try_from(n).unwrap_or(-1),
                        Err(e) => fs_error_code(e),
                    }
                } else {
                    let is_resume = self
                        .services
                        .current_wait()
                        .and_then(|w| w.blocking_token())
                        .is_some();
                    let initial_path = if is_resume {
                        None
                    } else {
                        self.fs_target.take()
                    };
                    self.services.file_read_async(initial_path, buf, arg)
                }
            }
            x if x == Op::FileRead as i64 => {
                let res = self.read_io(arg, buf);
                let ok_len = res.as_ref().ok().copied();
                self.services.record(|| {
                    format!(
                        "fs.read {arg} {ok_len:?} {}",
                        trout_core::sha256_prefixed(&buf[..ok_len.unwrap_or(0)])
                    )
                });
                match res {
                    Ok(n) => i64::try_from(n).unwrap_or(-1),
                    Err(e) => fs_error_code(e),
                }
            }
            x if x == Op::FileReadAt as i64 => {
                let Some(offset) = self.fs_offset.take() else {
                    return io_error_code(ErrorKind::InvalidInput);
                };
                let res = self.read_at_io(arg, offset, buf);
                let ok_len = res.as_ref().ok().copied();
                self.services.record(|| {
                    format!(
                        "fs.read_at {arg} {offset} {ok_len:?} {}",
                        trout_core::sha256_prefixed(&buf[..ok_len.unwrap_or(0)])
                    )
                });
                match res {
                    Ok(n) => i64::try_from(n).unwrap_or(-1),
                    Err(e) => fs_error_code(e),
                }
            }
            x if x == Op::FileMetadata as i64 || x == Op::FileSymlinkMetadata as i64 => {
                let follow = x == Op::FileMetadata as i64;
                let res = self.metadata_io(follow, buf);
                let ok_len = res.as_ref().ok().copied();
                self.services.record(|| {
                    format!(
                        "{} {ok_len:?} {}",
                        if follow {
                            "fs.metadata"
                        } else {
                            "fs.symlink_metadata"
                        },
                        trout_core::sha256_prefixed(&buf[..ok_len.unwrap_or(0)])
                    )
                });
                match res {
                    Ok(n) => i64::try_from(n).unwrap_or(-1),
                    Err(e) => fs_error_code(e),
                }
            }
            x if x == Op::FileHandleMetadata as i64 => {
                let res = self.file_metadata_io(arg, buf);
                let ok_len = res.as_ref().ok().copied();
                self.services.record(|| {
                    format!(
                        "fs.file_metadata {arg} {ok_len:?} {}",
                        trout_core::sha256_prefixed(&buf[..ok_len.unwrap_or(0)])
                    )
                });
                match res {
                    Ok(n) => i64::try_from(n).unwrap_or(-1),
                    Err(e) => fs_error_code(e),
                }
            }
            x if x == Op::FileReadLink as i64 => {
                let res = self.read_link_io(buf);
                let ok_len = res.as_ref().ok().copied();
                self.services.record(|| {
                    format!(
                        "fs.read_link {ok_len:?} {}",
                        trout_core::sha256_prefixed(&buf[..ok_len.unwrap_or(0)])
                    )
                });
                match res {
                    Ok(n) => i64::try_from(n).unwrap_or(-1),
                    Err(e) => fs_error_code(e),
                }
            }
            x if x == Op::FileCanonicalize as i64 => {
                let res = self.canonicalize_io(buf);
                let ok_len = res.as_ref().ok().copied();
                self.services.record(|| {
                    format!(
                        "fs.canonicalize {ok_len:?} {}",
                        trout_core::sha256_prefixed(&buf[..ok_len.unwrap_or(0)])
                    )
                });
                match res {
                    Ok(n) => i64::try_from(n).unwrap_or(-1),
                    Err(e) => fs_error_code(e),
                }
            }
            x if x == Op::DirNext as i64 => {
                let res = self.dir_next_io(arg, buf);
                let ok_len = res.as_ref().ok().copied();
                self.services.record(|| {
                    format!(
                        "fs.dir_next {arg} {ok_len:?} {}",
                        trout_core::sha256_prefixed(&buf[..ok_len.unwrap_or(0)])
                    )
                });
                match res {
                    Ok(n) => i64::try_from(n).unwrap_or(-1),
                    Err(e) => fs_error_code(e),
                }
            }
            _ => -1,
        }
    }

    /// Net output ops; see `net_input`.
    fn net_output(&mut self, op: i64, buf: &mut [u8], arg: i64) -> i64 {
        if !slots::admit(Subsystem::Net, op) {
            return UNKNOWN_OP;
        }
        match Op::service(op) {
            Some(op) => self.services.net_output(op, buf, arg),
            None => -1,
        }
    }

    /// Tls output ops.
    fn tls_output(&mut self, op: i64, buf: &mut [u8], arg: i64) -> i64 {
        if !slots::admit(Subsystem::Tls, op) {
            return UNKNOWN_OP;
        }
        match Op::service(op) {
            Some(op) => self.services.tls_output(op, buf, arg),
            None => -1,
        }
    }

    /// Process output ops.
    fn subprocess_output(&mut self, op: i64, buf: &mut [u8], arg: i64) -> i64 {
        if !slots::admit(Subsystem::Process, op) {
            return UNKNOWN_OP;
        }
        match processes::operation(op) {
            Some(op) => self
                .process_output(op, buf, arg)
                .unwrap_or_else(|e| io_error_code(e.kind())),
            None => -1,
        }
    }

    /// Thread output ops.
    fn thread_output(&mut self, op: i64, buf: &mut [u8], arg: i64) -> i64 {
        if !slots::admit(Subsystem::Thread, op) {
            return UNKNOWN_OP;
        }
        match crate::threads::operation(op) {
            Some(op) => self
                .slot_mut::<crate::threads::Resources>()
                .output(op, buf, arg),
            None => -1,
        }
    }
}
enum Process {
    Host(FileTable),
    Sim(crate::SimRuntime),
}
impl Process {
    fn files(&mut self) -> &mut FileTable {
        match self {
            Self::Host(f) => f,
            Self::Sim(s) => s.files_mut(),
        }
    }
    fn host() -> Self {
        #[cfg(not(target_family = "wasm"))]
        {
            Self::Host(FileTable::from_env())
        }
        #[cfg(target_family = "wasm")]
        {
            Self::Host(FileTable::default())
        }
    }
}
#[cfg(not(target_family = "wasm"))]
impl Drop for Process {
    fn drop(&mut self) {
        if let Self::Host(files) = self {
            files
                .services
                .telemetry
                .flush_to_file(files.services.is_sim(), files.services.monotonic());
        }
    }
}
thread_local! {static PROCESS:std::cell::RefCell<Process>=std::cell::RefCell::new(Process::host());}
fn release_owned(base: usize, extent: usize) {
    PROCESS.with_borrow_mut(|p| p.files().release(base, extent));
}
pub fn process<T>(f: impl FnOnce(&mut FileTable) -> T) -> T {
    crate::release_hook::register(release_owned);
    PROCESS.with_borrow_mut(|p| f(p.files()))
}
// Direct per-subsystem entry points. Each reaches only its own subsystem's code and slot, so
// a program links a subsystem only when it calls that subsystem's ABI symbol.
macro_rules! dispatch {
    ($input:ident => $input_method:ident, $output:ident => $output_method:ident) => {
        pub fn $input(op: i64, buf: &[u8], arg: i64, owner: usize) -> i64 {
            process(|p| p.$input_method(op, buf, arg, owner))
        }
        pub fn $output(op: i64, buf: &mut [u8], arg: i64) -> i64 {
            process(|p| p.$output_method(op, buf, arg))
        }
    };
}
/// The Fs entry point. A vectored op borrows each payload its Bytes headers describe
/// through `lend`; every other op ignores it.
pub fn dispatch_input_fs<'a>(
    op: i64,
    buf: &[u8],
    arg: i64,
    owner: usize,
    lend: impl vectored::Lend<'a>,
) -> i64 {
    process(|p| match vectored::operation(op) {
        Some(v @ (Op::FileReadv | Op::FileWritev)) => p.fs_vectored_headers(v, arg, buf, lend),
        _ => p.fs_input(op, buf, arg, owner),
    })
}
pub fn dispatch_output_fs(op: i64, buf: &mut [u8], arg: i64) -> i64 {
    process(|p| p.fs_output(op, buf, arg))
}
/// The Net entry point; see `dispatch_input_fs`.
pub fn dispatch_input_net<'a>(
    op: i64,
    buf: &[u8],
    arg: i64,
    owner: usize,
    lend: impl vectored::Lend<'a>,
) -> i64 {
    process(|p| match vectored::operation(op) {
        Some(v @ (Op::NetReadv | Op::NetWritev)) => p.net_vectored_headers(v, arg, buf, lend),
        _ => p.net_input(op, buf, arg, owner),
    })
}
pub fn dispatch_output_net(op: i64, buf: &mut [u8], arg: i64) -> i64 {
    process(|p| p.net_output(op, buf, arg))
}
dispatch!(dispatch_input_core => core_input, dispatch_output_core => core_output);
dispatch!(dispatch_input_tls => tls_input, dispatch_output_tls => tls_output);
dispatch!(dispatch_input_process => subprocess_input, dispatch_output_process => subprocess_output);
dispatch!(dispatch_input_thread => thread_input, dispatch_output_thread => thread_output);
dispatch!(dispatch_input_compress => compress_input, dispatch_output_compress => compress_output);
dispatch!(dispatch_input_crypto_hash => crypto_hash_input, dispatch_output_crypto_hash => crypto_hash_output);
dispatch!(dispatch_input_crypto_aead => crypto_aead_input, dispatch_output_crypto_aead => crypto_aead_output);
dispatch!(dispatch_input_crypto_sig => crypto_sig_input, dispatch_output_crypto_sig => crypto_sig_output);
#[repr(C)]
pub struct ReplayResult {
    pub passed: i64,
    pub deterministic: i64,
    pub elapsed_ms: u64,
}

thread_local! { static LAST_TRACE:std::cell::RefCell<Vec<String>>=const{std::cell::RefCell::new(Vec::new())}; }
pub fn print_trace() {
    LAST_TRACE.with_borrow(|t| {
        for event in t {
            println!("{event}");
        }
    });
}
pub fn replay(seed: u64, test: extern "C" fn() -> i64) -> ReplayResult {
    #[cfg(not(target_family = "wasm"))]
    let telemetry_out = std::env::var_os("TROUT_TELEMETRY_OUT")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from);
    let run = || {
        let mut sim = crate::SimRuntime::seeded(seed);
        #[cfg(not(target_family = "wasm"))]
        if telemetry_out.is_some() {
            sim.enable_telemetry(true);
        }
        let previous = PROCESS.replace(Process::Sim(sim));
        let result = test();
        let Process::Sim(ref mut sim) = PROCESS.replace(previous) else {
            unreachable!()
        };
        (result, sim.now_ms(), std::mem::take(sim.files_mut()))
    };
    let (a, elapsed_ms, first) = run();
    let (b, second_ms, second) = run();
    let deterministic = a == b
        && elapsed_ms == second_ms
        && first.services.virtual_time == second.services.virtual_time
        && first.virtual_fs == second.virtual_fs
        && first.events == second.events
        && first.services.trace == second.services.trace;
    let passed = deterministic && a == 0 && first.active() == 0 && second.active() == 0;
    #[cfg(not(target_family = "wasm"))]
    if let Some(path) = telemetry_out {
        let _ = fs::write(path, first.telemetry_snapshot().to_json_string());
        PROCESS.with_borrow_mut(|p| {
            p.files().services.telemetry.out_path = None;
        });
    }
    LAST_TRACE.set(first.services.trace);
    ReplayResult {
        passed: passed.into(),
        deterministic: deterministic.into(),
        elapsed_ms,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sha256_streams_are_released_by_finalization_pool_exit_and_cancellation() {
        let mut table = FileTable::simulated();
        let parent = table.input(Op::Sha256Init as i64, &[], 0, 100);
        let nested = table.input(Op::Sha256Init as i64, &[], 0, 120);
        table.release(120, 8);
        assert_eq!(table.input(Op::Sha256Update as i64, b"data", nested, 0), -1);

        assert_eq!(table.input(Op::ScopeBegin as i64, &[], 2, 0), 0);
        let child = table.input(Op::Sha256Init as i64, &[], 0, 100);
        assert_eq!(table.input(Op::ScopeCancel as i64, &[], 0, 0), 0);
        assert_eq!(table.input(Op::ScopeEnd as i64, &[], 0, 0), 0);
        assert_eq!(table.input(Op::Sha256Update as i64, b"data", child, 0), -1);
        assert_eq!(table.active(), 1);

        let mut digest = [0; 32];
        assert_eq!(table.input(Op::Sha256Update as i64, b"abc", parent, 0), 0);
        assert_eq!(
            table.output(Op::Sha256Finalize as i64, &mut digest, parent),
            32
        );
        let mut destination = [0xa5; 32];
        assert_eq!(
            table.output(Op::Sha256Finalize as i64, &mut destination, parent),
            -1
        );
        assert_eq!(destination, [0xa5; 32]);
        assert_eq!(table.active(), 0);
    }

    #[test]
    fn crypto_handles_are_released_by_close_pool_exit_cancellation_and_stay_out_of_traces() {
        let mut table = FileTable::simulated();
        // Live entropy generators must fail in simulation and emit nothing to traces.
        assert_eq!(table.input(Op::Ed25519Generate as i64, &[], 0, 100), -2);
        assert_eq!(table.input(Op::EcdsaP256Generate as i64, &[], 0, 100), -2);
        assert_eq!(table.input(Op::EcdsaP384Generate as i64, &[], 0, 100), -2);
        assert_eq!(table.input(Op::X25519Generate as i64, &[], 0, 100), -2);
        assert_eq!(table.input(Op::MlDsa65Generate as i64, &[], 0, 100), -2);
        assert_eq!(table.input(Op::MlDsa87Generate as i64, &[], 0, 100), -2);
        assert_eq!(table.input(Op::SecretGenerate as i64, &[], 32, 100), -2);
        assert_eq!(table.active(), 0);

        let seed = [0x42u8; 32];
        let seed48 = [0x42u8; 48];
        let ed = table.input(Op::Ed25519FromSeed as i64, &seed, 0, 100);
        let p256 = table.input(Op::EcdsaP256FromBytes as i64, &seed, 0, 100);
        let p384 = table.input(Op::EcdsaP384FromBytes as i64, &seed48, 0, 120);
        let x25519 = table.input(Op::X25519FromBytes as i64, &seed, 0, 100);
        let dsa65 = table.input(Op::MlDsa65FromSeed as i64, &seed, 0, 120);
        let dsa87 = table.input(Op::MlDsa87FromSeed as i64, &seed, 0, 120);
        let sha384 = table.input(Op::Sha384Init as i64, &[], 0, 120);
        let sha512 = table.input(Op::Sha512Init as i64, &[], 0, 120);
        let sec = table.input(Op::SecretFromBytes as i64, b"top-secret", 0, 120);
        assert!(
            ed > 0
                && p256 > 0
                && p384 > 0
                && x25519 > 0
                && dsa65 > 0
                && dsa87 > 0
                && sha384 > 0
                && sha512 > 0
                && sec > 0
        );
        assert_eq!(table.active(), 9);

        // Pool exit releases nested owner 120 handles.
        table.release(120, 8);
        assert_eq!(table.active(), 3);
        assert_eq!(table.input(Op::EcdsaP384Close as i64, &[], p384, 0), -6);
        assert_eq!(table.input(Op::MlDsa65Close as i64, &[], dsa65, 0), -6);
        assert_eq!(table.input(Op::MlDsa87Close as i64, &[], dsa87, 0), -6);
        assert_eq!(table.input(Op::Sha384Update as i64, b"x", sha384, 0), -1);
        assert_eq!(table.input(Op::Sha512Update as i64, b"x", sha512, 0), -1);
        assert_eq!(table.input(Op::SecretClose as i64, &[], sec, 0), -6);

        // Scope cancellation releases child handles even when backed by parent pool 100.
        assert_eq!(table.input(Op::ScopeBegin as i64, &[], 2, 0), 0);
        let child_sec = table.input(Op::SecretFromBytes as i64, b"ephemeral", 0, 100);
        let child_p256 = table.input(Op::EcdsaP256FromBytes as i64, &seed, 0, 100);
        assert!(child_sec > 0 && child_p256 > 0);
        assert_eq!(table.input(Op::ScopeCancel as i64, &[], 0, 0), 0);
        assert_eq!(table.input(Op::ScopeEnd as i64, &[], 0, 0), 0);
        assert_eq!(table.input(Op::SecretClose as i64, &[], child_sec, 0), -6);
        assert_eq!(
            table.input(Op::EcdsaP256Close as i64, &[], child_p256, 0),
            -6
        );
        assert_eq!(table.active(), 3);

        // Explicit close releases remaining handles.
        assert_eq!(table.input(Op::Ed25519Close as i64, &[], ed, 0), 0);
        assert_eq!(table.input(Op::EcdsaP256Close as i64, &[], p256, 0), 0);
        assert_eq!(table.input(Op::X25519Close as i64, &[], x25519, 0), 0);
        assert_eq!(table.active(), 0);
        // Zero key/secret material or crypto events in simulator traces.
        assert!(
            !table
                .services
                .trace
                .iter()
                .any(|e| e.contains("secret") || e.contains("4242") || e.contains("crypto"))
        );
    }

    #[test]
    fn ct_eq_matches_byte_equality() {
        assert!(super::ct_eq(b"", b""));
        assert!(super::ct_eq(b"secret", b"secret"));
        assert!(!super::ct_eq(b"secret", b"secreT"));
        assert!(!super::ct_eq(b"Secret", b"secret"));
        assert!(!super::ct_eq(b"secret", b"secre"));
        let mut table = FileTable::simulated();
        let word = i64::from_le_bytes(*b"abcdefgh");
        assert_eq!(table.input(Op::CtEqWord as i64, b"abcd", word, 0), 1);
        assert_eq!(table.input(Op::CtEqWord as i64, b"abce", word, 0), 0);
        assert_eq!(table.input(Op::CtEqWord as i64, b"abcdefghi", word, 0), 0);
    }

    #[test]
    fn foreign_ops_are_rejected() {
        for sub in Subsystem::ALL {
            let mut t = FileTable::simulated();
            for &op in Op::ALL.iter().filter(|op| op.subsystem() != sub) {
                let mut buf = [0u8; 8];
                assert_eq!(
                    t.subsystem_input(sub, op as i64, &buf, 1),
                    UNKNOWN_OP,
                    "{sub:?} input served {op:?}"
                );
                assert_eq!(
                    t.subsystem_output(sub, op as i64, &mut buf, 1),
                    UNKNOWN_OP,
                    "{sub:?} output served {op:?}"
                );
            }
            // A rejected op touches nothing: no handle, trace line or event.
            assert_eq!(t.active(), 0, "{sub:?}");
            assert!(
                t.services.trace.is_empty() && t.events.is_empty(),
                "{sub:?}"
            );
        }
    }

    // Golden vector captured on 059f35d, and extended to dirs, threads, SHA-384 and secrets on
    // 53c4bba before their state moved. The subsystem split must keep release order. Handles
    // outside the released range sit between those inside it, so a kind that release misses
    // shows up as a gap in the close log, not just a shorter countdown.
    #[test]
    fn release_order_across_subsystems_is_stable() {
        let mut t = FileTable::simulated();
        let file = t.input(Op::FileCreate as i64, b"/golden/a", 0, 100);
        assert_eq!(t.input(Op::FileWrite as i64, b"mapped", file, 0), 6);
        let outside_sha = t.input(Op::Sha256Init as i64, &[], 0, 200);
        let zstd = t.input(Op::ZstdEncode as i64, &[], 1024, 101);
        let dir = t.input(Op::DirOpen as i64, b"/golden", 0, 102);
        let outside_secret = t.input(Op::SecretFromBytes as i64, b"kept", 0, 200);
        let sha = t.input(Op::Sha256Init as i64, &[], 0, 103);
        let sha384 = t.input(Op::Sha384Init as i64, &[], 0, 104);
        let secret = t.input(Op::SecretFromBytes as i64, b"golden", 0, 105);
        let ed = t.input(Op::Ed25519FromSeed as i64, &[0x42; 32], 0, 106);
        let outside_file = t.input(Op::FileOpen as i64, b"/golden/a", 0, 200);
        let reader = t.input(Op::FileOpen as i64, b"/golden/a", 0, 107);
        let limit = 4096i64.to_le_bytes();
        let map = t.input(Op::MmapOpen as i64, &limit, reader, 108);
        let udp = t.input(Op::NetUdpBind as i64, b"127.0.0.1:9000", 0, 109);
        let outside_udp = t.input(Op::NetUdpBind as i64, b"127.0.0.1:9002", 0, 200);
        let listen = t.input(Op::NetListen as i64, b"127.0.0.1:9001", 0, 110);
        // Thread objects draw ids from their own registry, and release drops them first.
        let word = 7i64.to_ne_bytes();
        let atomic = t.input(Op::ThreadAtomicNew as i64, &word, 0, 111);
        let outside_atomic = t.input(Op::ThreadAtomicNew as i64, &word, 0, 200);
        assert_eq!(
            [
                file,
                outside_sha,
                zstd,
                dir,
                outside_secret,
                sha,
                sha384,
                secret,
                ed,
                outside_file,
                reader,
                map,
                udp,
                outside_udp,
                listen,
            ],
            [1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15]
        );
        assert_eq!([atomic, outside_atomic], [1, 2]);
        assert_eq!(t.active(), 17);
        let (trace, events) = (t.services.trace.len(), t.events.len());

        t.release(100, 16);

        // Every kind, traced or not, closes in one highest-id-first pass.
        assert_eq!(t.close_log, [15, 13, 12, 11, 9, 8, 7, 6, 4, 3, 1]);

        assert_eq!(
            &t.services.trace[trace..],
            [
                "0 net.close 15 true",
                "0 net.close 13 true",
                "0 fs.mmap.close 12",
                "0 fs.close 11",
                "0 fs.close_dir 4",
                "0 fs.close 1",
            ]
        );
        assert_eq!(&t.events[events..], [(2, 11), (5, 4), (2, 1)]);
        // Untraced kinds: every one is gone, and the handles outside the range survive.
        assert_eq!(t.input(Op::CompressionAvailable as i64, &[], zstd, 0), -6);
        assert_eq!(t.input(Op::Sha256Update as i64, b"x", sha, 0), -1);
        assert_eq!(t.input(Op::Sha384Update as i64, b"x", sha384, 0), -1);
        assert_eq!(t.input(Op::SecretClose as i64, &[], secret, 0), -6);
        assert_eq!(t.input(Op::Ed25519Close as i64, &[], ed, 0), -6);
        assert_eq!(t.input(Op::MmapLength as i64, &[], map, 0), -5);
        assert_eq!(t.input(Op::DirClose as i64, &[], dir, 0), -1);
        let mut out = [0; 8];
        assert_eq!(t.output(Op::ThreadAtomicLoad as i64, &mut out, atomic), -1);
        assert_eq!(t.active(), 5);
        assert_eq!(
            t.output(Op::ThreadAtomicLoad as i64, &mut out, outside_atomic),
            0
        );
        assert_eq!(i64::from_ne_bytes(out), 7);
        assert_eq!(t.input(Op::Sha256Update as i64, b"x", outside_sha, 0), 0);
        assert_eq!(t.input(Op::SecretClose as i64, &[], outside_secret, 0), 0);
        assert_eq!(t.input(Op::FileClose as i64, &[], outside_file, 0), 0);
        assert_eq!(t.input(Op::NetClose as i64, &[], outside_udp, 0), 0);
    }

    #[test]
    fn virtual_cursors_survive_truncation_and_pool_cleanup_is_lifo() {
        let mut files = FileTable::simulated();
        let a = files.open(b"notes", true, 100).unwrap();
        assert_eq!(files.write(a, b"abc"), Some(3));
        let reader = files.open(b"/d/../notes", false, 102).unwrap();
        let mut buf = [0; 2];
        assert_eq!(files.read(reader, &mut buf), Some(2));
        assert_eq!(&buf, b"ab");
        let other = files.open(b"notes", true, 200).unwrap();
        assert_eq!(files.read(reader, &mut buf), Some(0));
        files.release(100, 3);
        assert_eq!(&files.events[3..], &[(2, reader), (2, a)]);
        assert_eq!(files.active(), 1);
        assert_eq!(files.read(reader, &mut buf), None);
        assert!(files.close(other));
    }

    #[test]
    fn simulated_create_materializes_nested_parents() {
        let mut files = FileTable::simulated();
        let file = files.open(b"/work/session/state", true, 1).unwrap();
        assert_eq!(files.write(file, b"ready"), Some(5));
        assert!(files.close(file));
        for path in [b"/work".as_slice(), b"/work/session".as_slice()] {
            assert_eq!(files.input(Op::FileIsDir as i64, path, 0, 0), 1);
        }
        let reader = files.open(b"/work/session/state", false, 1).unwrap();
        let mut buf = [0; 5];
        assert_eq!(files.read(reader, &mut buf), Some(5));
        assert_eq!(&buf, b"ready");
        assert!(files.close(reader));
        assert!(files.open(b"/work/session/state/child", true, 1).is_none());
        assert_eq!(files.active(), 0);
    }

    #[test]
    fn renamed_and_unlinked_files_keep_their_open_handles() {
        let mut table = FileTable::simulated();
        assert_eq!(table.input(Op::FileMkdir as i64, b"old", 0, 0), 0);
        let first = table.input(Op::FileAppend as i64, b"old/a", 0, 1);
        let second = table.input(Op::FileAppend as i64, b"old/a", 0, 1);
        let reader = table.open(b"old/a", false, 1).unwrap();
        assert_eq!(table.write(first, b"a"), Some(1));
        assert_eq!(table.write(second, b"b"), Some(1));
        assert_eq!(table.write(first, b"c"), Some(1));
        let replaced = table.open(b"destination", true, 1).unwrap();
        assert_eq!(table.write(replaced, b"previous"), Some(8));

        for (from, to) in [
            (b"old".as_slice(), b"new".as_slice()),
            (b"new/a", b"destination"),
        ] {
            assert_eq!(table.input(Op::FileTarget as i64, from, 0, 0), 0);
            assert_eq!(table.input(Op::FileRename as i64, to, 0, 0), 0);
        }
        assert_eq!(table.size(replaced), Some(8));
        assert_eq!(
            table.input(Op::FileRemoveFile as i64, b"destination", 0, 0),
            0
        );
        assert!(table.open(b"destination", false, 1).is_none());
        assert_eq!(table.write(second, b"d"), Some(1));
        let mut bytes = [0; 4];
        assert_eq!(table.read(reader, &mut bytes), Some(4));
        assert_eq!(&bytes, b"abcd");
        let fresh = table.open(b"destination", true, 1).unwrap();
        assert_eq!(table.size(fresh), Some(0));
        table.release(1, 1);
        assert_eq!(table.active(), 0);
        assert!(table.virtual_fs.unwrap().unlinked.is_empty());
    }

    #[test]
    fn directory_listing_is_bounded_sorted_and_consumes_its_staged_path() {
        let mut table = FileTable::simulated();
        assert_eq!(table.input(Op::FileMkdirAll as i64, b"dir/sub", 0, 0), 0);
        assert!(table.open(b"dir/z", true, 1).is_some());
        assert!(table.open(b"dir/z/", false, 1).is_none());
        assert_eq!(
            table.input(Op::FileRemoveFile as i64, b"dir/z/", 0, 0),
            io_error_code(ErrorKind::NotADirectory)
        );
        assert_eq!(
            table.input(Op::FileExists as i64, b"dir/z/child", 0, 0),
            io_error_code(ErrorKind::NotADirectory)
        );
        assert_eq!(table.input(Op::FileTarget as i64, b"dir/z", 0, 0), 0);
        assert_eq!(
            table.input(Op::FileRename as i64, b"dir/file/", 0, 0),
            io_error_code(ErrorKind::NotADirectory)
        );
        assert!(table.open(b"dir/a\nb", true, 1).is_some());
        let mut small = [0x55; 9];
        assert_eq!(table.input(Op::FileTarget as i64, b"dir", 0, 0), 0);
        assert_eq!(table.output(Op::FileReadDir as i64, &mut small, 0), -1);
        assert_eq!(small, [0x55; 9]);
        assert_eq!(
            table.read_directory(10),
            Err(io_error_code(ErrorKind::InvalidInput))
        );

        assert_eq!(table.input(Op::FileTarget as i64, b"dir", 0, 0), 0);
        assert_eq!(
            table.read_directory(10).as_deref(),
            Ok(b"a\nb\0sub\0z\0".as_slice())
        );
        assert_eq!(table.input(Op::FileTarget as i64, b"dir", 0, 0), 0);
        assert_eq!(
            table.input(Op::FileTarget as i64, b"bad\0path", 0, 0),
            io_error_code(ErrorKind::InvalidInput)
        );
        assert_eq!(
            table.read_directory(100),
            Err(io_error_code(ErrorKind::InvalidInput))
        );
        assert_eq!(table.input(Op::FileTarget as i64, b"dir", 0, 0), 0);
        assert_eq!(
            table.input(Op::FileRename as i64, b"dir/sub/below", 0, 0),
            io_error_code(ErrorKind::InvalidInput)
        );
        assert_eq!(table.input(Op::FileIsDir as i64, b"dir/sub", 0, 0), 1);
        assert_eq!(
            table.input(Op::FileMkdirAll as i64, b"dir/z/child", 0, 0),
            io_error_code(ErrorKind::NotADirectory)
        );
        assert!(
            !table
                .virtual_fs
                .as_ref()
                .unwrap()
                .directories
                .contains(Path::new("/dir/z/child"))
        );
    }

    #[test]
    fn virtual_file_seek_and_error_kinds() {
        let mut table = FileTable::simulated();
        assert_eq!(
            table.input(Op::FileOpen as i64, b"missing", 0, 1),
            io_error_code(ErrorKind::NotFound)
        );
        assert_eq!(table.input(Op::FileMkdir as i64, b"d", 0, 0), 0);
        assert_eq!(
            table.input(Op::FileMkdir as i64, b"d", 0, 0),
            io_error_code(ErrorKind::AlreadyExists)
        );
        let w = table.open(b"d/file", true, 1).unwrap();
        assert_eq!(table.write(w, b"abcdef"), Some(6));
        assert!(table.close(w));
        assert_eq!(
            table.input(Op::FileRemoveDir as i64, b"d", 0, 0),
            io_error_code(ErrorKind::DirectoryNotEmpty)
        );
        let r = table.open(b"d/file", false, 1).unwrap();
        let seek = |t: &mut FileTable, off: i64, whence: i64| {
            let mut arg = [0u8; 16];
            arg[..8].copy_from_slice(&off.to_le_bytes());
            arg[8..16].copy_from_slice(&whence.to_le_bytes());
            t.input(Op::FileSeek as i64, &arg, r, 0)
        };
        assert_eq!(seek(&mut table, 2, 0), 2);
        let mut out = [0u8; 2];
        assert_eq!(table.read(r, &mut out), Some(2));
        assert_eq!(&out, b"cd");
        assert_eq!(seek(&mut table, -1, 2), 5);
        assert_eq!(table.read(r, &mut out), Some(1));
        assert_eq!(out[0], b'f');
        assert_eq!(
            seek(&mut table, -1, 0),
            io_error_code(ErrorKind::InvalidInput)
        );
        assert!(table.close(r));
    }

    #[test]
    fn virtual_open_options_random_access_links_metadata_and_streaming_dir() {
        let mut t = FileTable::simulated();
        assert_eq!(t.input(Op::FileMkdirAll as i64, b"root/sub", 0, 0), 0);

        // O_RDWR | O_CREAT | O_EXCL
        let flags_excl = OPEN_READ | OPEN_WRITE | OPEN_CREATE_NEW;
        let f = t.input(
            Op::FileOpenWith as i64,
            b"root/sub/data.bin",
            flags_excl,
            10,
        );
        assert!(f > 0);
        assert_eq!(
            t.input(
                Op::FileOpenWith as i64,
                b"root/sub/data.bin",
                flags_excl,
                10
            ),
            io_error_code(ErrorKind::AlreadyExists)
        );

        // Sequential write advances cursor to 10; write_at / read_at preserve cursor!
        assert_eq!(t.input(Op::FileWrite as i64, b"0123456789", f, 0), 10);
        assert_eq!(t.input(Op::FileOffset as i64, &[], 2, 0), 0);
        assert_eq!(t.input(Op::FileWriteAt as i64, b"XY", f, 0), 2);
        let mut peek = [0u8; 4];
        assert_eq!(t.input(Op::FileOffset as i64, &[], 1, 0), 0);
        assert_eq!(t.output(Op::FileReadAt as i64, &mut peek, f), 4);
        assert_eq!(&peek, b"1XY4");
        // Cursor is still at 10 (tell = seek(Current(0))).
        let mut tell_arg = [0u8; 16];
        tell_arg[8..16].copy_from_slice(&1i64.to_le_bytes());
        assert_eq!(t.input(Op::FileSeek as i64, &tell_arg, f, 0), 10);

        // sync_all, sync_data, set_len
        assert_eq!(t.input(Op::FileSyncAll as i64, &[], f, 0), 0);
        assert_eq!(t.input(Op::FileSyncData as i64, &[], f, 0), 0);
        assert_eq!(t.input(Op::FileSetLen as i64, &6i64.to_le_bytes(), f, 0), 0);
        let mut meta = [0u8; 40];
        assert_eq!(t.output(Op::FileHandleMetadata as i64, &mut meta, f), 40);
        assert_eq!(i64::from_le_bytes(meta[0..8].try_into().unwrap()), 6);
        assert_eq!(
            i64::from_le_bytes(meta[8..16].try_into().unwrap()),
            FT_REGULAR
        );
        assert!(t.close(f));

        // Symlink, hard link, copy, metadata vs symlink_metadata, read_link, canonicalize
        assert_eq!(t.input(Op::FileTarget as i64, b"sub/data.bin", 0, 0), 0);
        assert_eq!(t.input(Op::FileSymlink as i64, b"root/link.bin", 0, 0), 0);
        assert_eq!(t.input(Op::FileIsSymlink as i64, b"root/link.bin", 0, 0), 1);
        assert_eq!(
            t.input(Op::FileIsSymlink as i64, b"root/sub/data.bin", 0, 0),
            0
        );

        assert_eq!(t.input(Op::FileTarget as i64, b"root/link.bin", 0, 0), 0);
        assert_eq!(t.output(Op::FileSymlinkMetadata as i64, &mut meta, 0), 40);
        assert_eq!(
            i64::from_le_bytes(meta[8..16].try_into().unwrap()),
            FT_SYMLINK
        );

        assert_eq!(t.input(Op::FileTarget as i64, b"root/link.bin", 0, 0), 0);
        assert_eq!(t.output(Op::FileMetadata as i64, &mut meta, 0), 40);
        assert_eq!(
            i64::from_le_bytes(meta[8..16].try_into().unwrap()),
            FT_REGULAR
        );
        assert_eq!(i64::from_le_bytes(meta[0..8].try_into().unwrap()), 6);

        let mut path_buf = [0u8; 64];
        assert_eq!(t.input(Op::FileTarget as i64, b"root/link.bin", 0, 0), 0);
        let rl = t.output(Op::FileReadLink as i64, &mut path_buf, 0) as usize;
        assert_eq!(&path_buf[..rl], b"sub/data.bin");

        assert_eq!(t.input(Op::FileTarget as i64, b"root/./link.bin", 0, 0), 0);
        let cn = t.output(Op::FileCanonicalize as i64, &mut path_buf, 0) as usize;
        assert_eq!(&path_buf[..cn], b"/root/sub/data.bin");

        assert_eq!(
            t.input(Op::FileTarget as i64, b"root/sub/data.bin", 0, 0),
            0
        );
        assert_eq!(t.input(Op::FileHardLink as i64, b"root/hard.bin", 0, 0), 0);
        assert_eq!(
            t.input(Op::FileTarget as i64, b"root/sub/data.bin", 0, 0),
            0
        );
        assert_eq!(t.input(Op::FileCopy as i64, b"root/copy.bin", 0, 0), 6);

        // Streaming Dir + automatic release on pool exit
        let d = t.fs_input(Op::DirOpen as i64, b"root", 0, 20);
        assert!(d > 0);
        let mut entries = Vec::new();
        let mut ebuf = [0u8; 64];
        loop {
            let n = t.output(Op::DirNext as i64, &mut ebuf, d);
            assert!(n >= 0);
            if n == 0 {
                break;
            }
            entries.push((
                ebuf[0],
                std::str::from_utf8(&ebuf[1..n as usize])
                    .unwrap()
                    .to_owned(),
            ));
        }
        assert_eq!(
            entries,
            vec![
                (FT_REGULAR as u8, "copy.bin".into()),
                (FT_REGULAR as u8, "hard.bin".into()),
                (FT_SYMLINK as u8, "link.bin".into()),
                (FT_DIRECTORY as u8, "sub".into()),
            ]
        );
        // Leave dir handle open and verify pool release cleans it up!
        assert_eq!(t.active(), 1);
        t.release(20, 8);
        assert_eq!(t.active(), 0);

        // remove_dir_all
        assert_eq!(t.input(Op::FileRemoveDirAll as i64, b"root", 0, 0), 0);
        assert_eq!(t.input(Op::FileExists as i64, b"root", 0, 0), 0);
    }
}
