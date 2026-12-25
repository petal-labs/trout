//! Scalar and byte-buffer operations shared by both native backends and MIR.
use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File, OpenOptions};
use std::io::{self, ErrorKind, Read, Seek, SeekFrom, Write};
use std::path::{Component, Path, PathBuf};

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
        mode: Op,
    },
}

#[derive(Debug, Default, PartialEq, Eq)]
struct VirtualFs {
    files: BTreeMap<PathBuf, Vec<u8>>,
    directories: BTreeSet<PathBuf>,
    // An unlinked or replaced file remains accessible through its existing handles.
    unlinked: BTreeMap<i64, Vec<u8>>,
}

type Handles = BTreeMap<i64, (usize, OpenFile)>;

fn last_owned<T>(handles: &BTreeMap<i64, (usize, T)>, start: usize, extent: usize) -> Option<i64> {
    handles
        .iter()
        .rev()
        .find(|(_, (owner, _))| owner.checked_sub(start).is_some_and(|n| n < extent))
        .map(|(id, _)| *id)
}

impl VirtualFs {
    fn data(&mut self, location: &FileLocation) -> Option<&mut Vec<u8>> {
        match location {
            FileLocation::Linked(path) => self.files.get_mut(path),
            FileLocation::Unlinked(id) => self.unlinked.get_mut(id),
        }
    }

    fn children<'a>(&'a self, path: &'a Path) -> impl Iterator<Item = &'a PathBuf> {
        self.files
            .keys()
            .chain(&self.directories)
            .filter(move |p| p.parent() == Some(path))
    }

    fn create_dir_all(&mut self, path: &Path) -> io::Result<()> {
        if self.files.contains_key(path) {
            return Err(ErrorKind::AlreadyExists.into());
        }
        if path.ancestors().skip(1).any(|p| self.files.contains_key(p)) {
            return Err(ErrorKind::NotADirectory.into());
        }
        self.directories
            .extend(path.ancestors().map(Path::to_owned));
        Ok(())
    }

    fn unlink(&mut self, path: &Path, handles: &mut Handles) -> io::Result<()> {
        if self.directories.contains(path) {
            return Err(ErrorKind::IsADirectory.into());
        }
        let data = self.files.remove(path).ok_or(ErrorKind::NotFound)?;
        let mut inode = None;
        for (id, (_, file)) in handles {
            if let OpenFile::Virtual { location, .. } = file
                && matches!(location, FileLocation::Linked(p) if p == path)
            {
                *location = FileLocation::Unlinked(*inode.get_or_insert(*id));
            }
        }
        if let Some(id) = inode {
            self.unlinked.insert(id, data);
        }
        Ok(())
    }

    fn apply(&mut self, op: Op, path: &Path, handles: &mut Handles) -> io::Result<i64> {
        let file = self.files.contains_key(path);
        let dir = self.directories.contains(path);
        let parent_exists = path.parent().is_some_and(|p| self.directories.contains(p));
        match op {
            Op::FileExists => Ok((file || dir).into()),
            Op::FileIsFile => Ok(file.into()),
            Op::FileIsDir => Ok(dir.into()),
            Op::FileMkdir => {
                if file || dir {
                    return Err(ErrorKind::AlreadyExists.into());
                }
                if !parent_exists {
                    return Err(ErrorKind::NotFound.into());
                }
                self.directories.insert(path.to_owned());
                Ok(0)
            }
            Op::FileMkdirAll => self.create_dir_all(path).map(|()| 0),
            Op::FileRemoveFile => self.unlink(path, handles).map(|()| 0),
            Op::FileRemoveDir => {
                if file {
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
                Ok(0)
            }
            _ => Err(ErrorKind::InvalidInput.into()),
        }
    }

    fn rename(&mut self, from: &Path, to: &Path, handles: &mut Handles) -> io::Result<()> {
        let file = self.files.contains_key(from);
        let dir = self.directories.contains(from);
        if !file && !dir {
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
        if self.files.contains_key(to) && !file {
            return Err(ErrorKind::NotADirectory.into());
        }
        if self.directories.contains(to) {
            if file {
                return Err(ErrorKind::IsADirectory.into());
            }
            if self.children(to).next().is_some() {
                return Err(ErrorKind::DirectoryNotEmpty.into());
            }
        }
        if self.files.contains_key(to) {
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
            self.files.insert(to.join(suffix), data);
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
            self.directories.insert(to.join(suffix));
        }
        for (_, handle) in handles.values_mut() {
            if let OpenFile::Virtual {
                location: FileLocation::Linked(path),
                ..
            } = handle
                && let Ok(suffix) = path.strip_prefix(from)
            {
                *path = to.join(suffix);
            }
        }
        Ok(())
    }
}

#[derive(Debug, Default)]
pub struct FileTable {
    pub(crate) services: crate::services::Services,
    files: Handles,
    digests: BTreeMap<i64, (usize, crate::crypto::Sha256Stream)>,
    events: Vec<(i64, i64)>,
    virtual_fs: Option<VirtualFs>,
    // The lowering stages a path immediately before a two-buffer operation, without a suspension.
    fs_target: Option<PathBuf>,
    crypto: crate::crypto::Pending,
}
impl FileTable {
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
            + self.digests.len()
            + self.services.net.active()
            + usize::from(self.services.scope.is_some())
    }
    fn path(bytes: &[u8]) -> Option<&Path> {
        let text = std::str::from_utf8(bytes).ok()?;
        (!text.is_empty() && !text.contains('\0')).then_some(Path::new(text))
    }
    fn requires_directory(path: &Path) -> bool {
        let raw = path.as_os_str().as_encoded_bytes();
        raw.ends_with(b"/") || raw.ends_with(b"/.")
    }
    fn virtual_path(path: &Path) -> PathBuf {
        let mut out = PathBuf::from("/");
        for part in path.components() {
            match part {
                Component::Normal(s) => out.push(s),
                Component::ParentDir => {
                    out.pop();
                }
                _ => {}
            }
        }
        out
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
        let path = Self::path(bytes).ok_or(ErrorKind::InvalidInput)?;
        let id = self.services.new_id().ok_or(ErrorKind::OutOfMemory)?;
        let file = if let Some(fs) = &mut self.virtual_fs {
            if Self::requires_directory(path) {
                return Err(ErrorKind::IsADirectory.into());
            }
            let path = Self::virtual_path(path);
            if fs.directories.contains(&path) {
                return Err(ErrorKind::IsADirectory.into());
            }
            let parent = path.parent().ok_or(ErrorKind::InvalidInput)?;
            if !fs.directories.contains(parent) {
                if fs.files.contains_key(parent)
                    || parent.ancestors().any(|p| fs.files.contains_key(p))
                {
                    return Err(ErrorKind::NotADirectory.into());
                }
                // The original simulated fs::create accepted nested paths. Make
                // those implicit directories visible to metadata and listings.
                if mode != Op::FileCreate {
                    return Err(ErrorKind::NotFound.into());
                }
                fs.create_dir_all(parent)?;
            }
            match mode {
                Op::FileOpen if !fs.files.contains_key(&path) => {
                    return Err(ErrorKind::NotFound.into());
                }
                Op::FileCreate => fs.files.entry(path.clone()).or_default().clear(),
                Op::FileAppend => {
                    fs.files.entry(path.clone()).or_default();
                }
                _ => {}
            }
            self.events.push((
                match mode {
                    Op::FileOpen => 0,
                    Op::FileCreate => 1,
                    _ => 3,
                },
                id,
            ));
            OpenFile::Virtual {
                location: FileLocation::Linked(path),
                offset: 0,
                mode,
            }
        } else {
            let file = OpenOptions::new()
                .read(mode == Op::FileOpen)
                .write(mode == Op::FileCreate)
                .truncate(mode == Op::FileCreate)
                .append(mode == Op::FileAppend)
                .create(mode != Op::FileOpen)
                .open(path)?;
            if file.metadata()?.is_dir() {
                return Err(ErrorKind::IsADirectory.into());
            }
            OpenFile::Host(file)
        };
        self.files.insert(id, (owner, file));
        if let Some(scope) = &mut self.services.scope {
            scope.acquired(id);
        }
        Ok(id)
    }
    pub fn release(&mut self, start: usize, extent: usize) {
        while let Some(id) = last_owned(&self.files, start, extent)
            .max(last_owned(&self.digests, start, extent))
            .max(self.services.net.last_owned(start, extent))
        {
            self.release_handle(id);
        }
    }
    fn release_handle(&mut self, id: i64) {
        if self.take_digest(id).is_none() && !self.close(id) {
            self.services.close(id);
        }
    }
    fn new_digest(&mut self, owner: usize) -> Option<i64> {
        let id = self.services.new_id()?;
        self.digests.insert(id, (owner, Default::default()));
        if let Some(scope) = &mut self.services.scope {
            scope.acquired(id);
        }
        Some(id)
    }
    fn take_digest(&mut self, id: i64) -> Option<crate::crypto::Sha256Stream> {
        let (_, digest) = self.digests.remove(&id)?;
        if let Some(scope) = &mut self.services.scope {
            scope.released(id);
        }
        Some(digest)
    }
    pub fn close(&mut self, id: i64) -> bool {
        let Some((_, file)) = self.files.remove(&id) else {
            return false;
        };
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
    fn read_io(&mut self, id: i64, buf: &mut [u8]) -> io::Result<usize> {
        match &mut self.files.get_mut(&id).ok_or(ErrorKind::NotFound)?.1 {
            OpenFile::Host(f) => f.read(buf),
            OpenFile::Virtual {
                location,
                offset,
                mode: Op::FileOpen,
            } => {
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
        match &mut self.files.get_mut(&id).ok_or(ErrorKind::NotFound)?.1 {
            OpenFile::Host(f) => {
                f.write_all(buf)?;
                Ok(buf.len())
            }
            OpenFile::Virtual {
                location,
                offset,
                mode,
            } if *mode != Op::FileOpen => {
                let data = self
                    .virtual_fs
                    .as_mut()
                    .ok_or(ErrorKind::NotFound)?
                    .data(location)
                    .ok_or(ErrorKind::NotFound)?;
                if *mode == Op::FileAppend {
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
                Ok(buf.len())
            }
            _ => Err(ErrorKind::PermissionDenied.into()),
        }
    }
    #[cfg(test)]
    fn write(&mut self, id: i64, buf: &[u8]) -> Option<usize> {
        self.write_io(id, buf).ok()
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
}
/// A suspended native operation retains its deadline until the frame resumes.
pub const IO_PENDING: i64 = -2;
#[repr(i64)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Op {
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

    pub(crate) fn is_tls(self) -> bool {
        (Self::TlsSystem as i64..=Self::TlsAddSpiffeUri as i64).contains(&(self as i64))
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
        let index = usize::try_from(code.checked_sub(Self::FileExists as i64)?).ok()?;
        Self::PATH_OPS.get(index).copied()
    }

    fn service(op: i64) -> Option<Self> {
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
            "core::net_connect" => Self::NetConnect,
            "core::net_accept" => Self::NetAccept,
            "core::net_send" => Self::NetSend,
            "core::net_recv" => Self::NetRecv,
            "core::net_close" => Self::NetClose,
            "core::net_udp_bind" => Self::NetUdpBind,
            "core::net_target" => Self::NetTarget,
            "core::net_send_to" => Self::NetSendTo,
            "core::net_recv_from" => Self::NetRecvFrom,
            "core::net_local" => Self::NetLocal,
            "core::net_peer" => Self::NetPeer,
            "core::net_timeout" => Self::NetTimeout,
            "core::net_fault" => Self::NetFault,
            "core::clock_now" => Self::ClockNow,
            "core::clock_sleep" => Self::ClockSleep,
            "core::rand_fill" => Self::RandFill,
            "core::rand_secure_fill" => Self::RandSecureFill,
            "core::parse_decimal" => Self::ParseDecimal,
            "core::write_decimal" => Self::WriteDecimal,
            "core::io_stdout" => Self::Stdout,
            "core::io_stderr" => Self::Stderr,
            "core::io_stdin" => Self::Stdin,
            "core::env_arg_count" => Self::ArgCount,
            "core::env_arg" => Self::Arg,
            "core::env_cwd" => Self::CurrentDir,
            "core::env_var" => Self::Var,
            "core::fs_open" => Self::FileOpen,
            "core::fs_create" => Self::FileCreate,
            "core::fs_read" => Self::FileRead,
            "core::fs_write" => Self::FileWrite,
            "core::fs_size" => Self::FileSize,
            "core::fs_close" => Self::FileClose,
            "core::fs_seek" => Self::FileSeek,
            "core::sha256_init" => Self::Sha256Init,
            "core::sha256_update" => Self::Sha256Update,
            "core::sha256_finalize" => Self::Sha256Finalize,
            "core::sha256_discard" => Self::Sha256Discard,
            _ => return None,
        })
    }
    pub fn can_suspend(self) -> bool {
        matches!(
            self,
            Self::ClockSleep
                | Self::NetAccept
                | Self::NetConnect
                | Self::NetSend
                | Self::NetRecv
                | Self::NetSendTo
                | Self::NetRecvFrom
                | Self::TlsConnect
                | Self::TlsSend
                | Self::TlsRecv
                | Self::TlsClose
                | Self::TlsAccept
        )
    }
    pub fn writes(self) -> bool {
        matches!(
            self,
            Self::WriteDecimal
                | Self::HmacTag
                | Self::HkdfOutput
                | Self::AeadOutput
                | Self::Sha256Finalize
                | Self::RandFill
                | Self::RandSecureFill
                | Self::TlsRecv
                | Self::TlsPeerIdentity
                | Self::NetRecv
                | Self::NetRecvFrom
                | Self::NetLocal
                | Self::NetPeer
                | Self::Stdin
                | Self::Arg
                | Self::CurrentDir
                | Self::Var
                | Self::FileRead
                | Self::FileReadDir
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
        if op == Op::FileRename {
            let from = self.fs_target.take().ok_or(ErrorKind::InvalidInput)?;
            let to = Self::path(buf).ok_or(ErrorKind::InvalidInput)?;
            if let Some(fs) = &mut self.virtual_fs {
                let directory = Self::requires_directory(&from) || Self::requires_directory(to);
                let from = Self::virtual_path(&from);
                if directory && fs.files.contains_key(&from) {
                    return Err(ErrorKind::NotADirectory.into());
                }
                fs.rename(&from, &Self::virtual_path(to), &mut self.files)?;
            } else {
                fs::rename(from, to)?;
            }
            return Ok(0);
        }
        let path = Self::path(buf).ok_or(ErrorKind::InvalidInput)?;
        if let Some(fs) = &mut self.virtual_fs {
            let directory = Self::requires_directory(path);
            let path = Self::virtual_path(path);
            if (directory && fs.files.contains_key(&path))
                || path
                    .ancestors()
                    .skip(1)
                    .any(|part| fs.files.contains_key(part))
            {
                return Err(ErrorKind::NotADirectory.into());
            }
            return fs.apply(op, &path, &mut self.files);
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
            Op::FileMkdir => fs::create_dir(path).map(|()| 0),
            Op::FileMkdirAll => fs::create_dir_all(path).map(|()| 0),
            Op::FileRemoveFile => fs::remove_file(path).map(|()| 0),
            Op::FileRemoveDir => fs::remove_dir(path).map(|()| 0),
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
                trout_kernel::sha256_prefixed(bytes.as_deref().unwrap_or_default())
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
            let path = Self::virtual_path(&path);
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

    pub fn input(&mut self, op: i64, buf: &[u8], arg: i64, owner: usize) -> i64 {
        if let Some(op) = crate::crypto::operation(op) {
            return self.crypto.input(op, buf, arg);
        }
        if let Some((op, name)) = Op::path_op(op) {
            let result = match self.path_operation(op, buf, owner) {
                Ok(v) => v,
                Err(e) => io_error_code(e.kind()),
            };
            self.services
                .record(|| format!("fs.{name} {result} {}", trout_kernel::sha256_prefixed(buf)));
            return result;
        }
        if let Some(op) = Op::service(op) {
            if (Op::ScopeBegin as i64..=Op::ScopeEnd as i64).contains(&(op as i64)) {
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
            return self.services.input(op, buf, arg, owner);
        }
        if op == Op::ClockNow as i64 {
            return self.services.clock_now();
        }
        if op == Op::ClockSleep as i64 {
            return self.services.sleep(arg);
        }
        if op == Op::ParseDecimal as i64 {
            return decimal(buf).unwrap_or(0x7ff8000000000001);
        }
        if op == Op::FileSeek as i64 {
            if buf.len() != 16 {
                return io_error_code(ErrorKind::InvalidInput);
            }
            let offset = i64::from_le_bytes(buf[..8].try_into().unwrap());
            let whence = i64::from_le_bytes(buf[8..16].try_into().unwrap());
            let result = match self.seek_io(arg, offset, whence) {
                Ok(pos) => pos,
                Err(e) => io_error_code(e.kind()),
            };
            self.services
                .record(|| format!("fs.seek {arg} {offset} {whence} {result}"));
            return result;
        }
        let n = match op {
            x if x == Op::Sha256Init as i64 => return self.new_digest(owner).unwrap_or(-1),
            x if x == Op::Sha256Update as i64 => {
                let Some((_, state)) = self.digests.get_mut(&arg) else {
                    return -1;
                };
                return if state.update(buf) { 0 } else { -2 };
            }
            x if x == Op::Sha256Discard as i64 => {
                return if self.take_digest(arg).is_some() {
                    0
                } else {
                    -1
                };
            }
            x if x == Op::FileOpen as i64 || x == Op::FileCreate as i64 => {
                let create = x == Op::FileCreate as i64;
                let mode = if create { Op::FileCreate } else { Op::FileOpen };
                let result = match self.open_file(buf, mode, owner) {
                    Ok(id) => id,
                    Err(e) => io_error_code(e.kind()),
                };
                self.services.record(|| {
                    format!(
                        "fs.open {create} {result} {}",
                        trout_kernel::sha256_prefixed(buf)
                    )
                });
                return result;
            }
            x if x == Op::FileWrite as i64 => {
                let res = self.write_io(arg, buf);
                let ok_len = res.as_ref().ok().copied();
                self.services.record(|| {
                    format!(
                        "fs.write {arg} {ok_len:?} {}",
                        trout_kernel::sha256_prefixed(buf)
                    )
                });
                return match res {
                    Ok(n) => i64::try_from(n).unwrap_or(-1),
                    Err(e) => io_error_code(e.kind()),
                };
            }
            x if x == Op::FileSize as i64 => {
                let res = self.size_io(arg);
                let ok_len = res.as_ref().ok().copied();
                self.services.record(|| format!("fs.size {arg} {ok_len:?}"));
                return match res {
                    Ok(n) => i64::try_from(n).unwrap_or(-1),
                    Err(e) => io_error_code(e.kind()),
                };
            }
            x if x == Op::FileClose as i64 => return if self.close(arg) { 0 } else { -1 },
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
    pub fn output(&mut self, op: i64, buf: &mut [u8], arg: i64) -> i64 {
        if op == Op::Sha256Finalize as i64 {
            let Some(digest) = self.take_digest(arg) else {
                return -1;
            };
            if buf.len() != 32 {
                return -1;
            }
            buf.copy_from_slice(&digest.finalize());
            return 32;
        }
        if let Some(op) = crate::crypto::operation(op) {
            return self.crypto.output(op, buf);
        }
        if op == Op::FileReadDir as i64 {
            let entries = match self.read_directory(buf.len()) {
                Ok(entries) => entries,
                Err(code) => return code,
            };
            buf[..entries.len()].copy_from_slice(&entries);
            return entries.len() as i64;
        }
        if let Some(op) = Op::service(op) {
            return self.services.output(op, buf, arg);
        }
        if op == Op::RandFill as i64 {
            return self.services.random(buf);
        }
        if op == Op::RandSecureFill as i64 {
            return self.services.secure_random(buf);
        }
        let n = match op {
            x if x == Op::WriteDecimal as i64 => decimal_text(buf, arg),
            x if x == Op::FileRead as i64 => {
                let res = self.read_io(arg, buf);
                let ok_len = res.as_ref().ok().copied();
                self.services.record(|| {
                    format!(
                        "fs.read {arg} {ok_len:?} {}",
                        trout_kernel::sha256_prefixed(&buf[..ok_len.unwrap_or(0)])
                    )
                });
                return match res {
                    Ok(n) => i64::try_from(n).unwrap_or(-1),
                    Err(e) => io_error_code(e.kind()),
                };
            }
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
                .and_then(|s| std::env::var(s).ok())
                .and_then(|s| copy_text(buf, &s)),
            _ => None,
        };
        n.and_then(|x| i64::try_from(x).ok()).unwrap_or(-1)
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
}
thread_local! {static PROCESS:std::cell::RefCell<Process>=std::cell::RefCell::new(Process::Host(FileTable::default()));}
pub fn process<T>(f: impl FnOnce(&mut FileTable) -> T) -> T {
    PROCESS.with_borrow_mut(|p| f(p.files()))
}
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
    let run = || {
        let previous = PROCESS.replace(Process::Sim(crate::SimRuntime::seeded(seed)));
        let result = test();
        let Process::Sim(mut sim) = PROCESS.replace(previous) else {
            unreachable!()
        };
        (result, sim.now_ms(), std::mem::take(sim.files_mut()))
    };
    let (a, elapsed_ms, first) = run();
    let (b, second_ms, second) = run();
    let deterministic = a == b
        && elapsed_ms == second_ms
        && first.virtual_fs == second.virtual_fs
        && first.events == second.events
        && first.services.trace == second.services.trace;
    let passed = deterministic && a == 0 && first.active() == 0 && second.active() == 0;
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
}
