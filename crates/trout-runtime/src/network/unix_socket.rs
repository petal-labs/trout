//! Pathname Unix listeners, nonblocking connects, and their virtual namespace.
use super::*;
use std::path::{Component, Path, PathBuf};
#[cfg(unix)]
use std::{
    fs,
    os::unix::fs::{FileTypeExt, MetadataExt},
};

#[cfg(unix)]
#[derive(Debug)]
pub(super) struct Listener {
    pub(super) socket: mio::net::UnixListener,
    name: PathBuf,
    identity: (u64, u64),
}

#[cfg(unix)]
impl Listener {
    fn bind(path: &Path) -> io::Result<Self> {
        let parent = path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or(Path::new("."));
        let name = fs::canonicalize(parent)?.join(path.file_name().ok_or(ErrorKind::InvalidInput)?);
        let socket = mio::net::UnixListener::bind(path)?;
        let md = fs::symlink_metadata(&name)?;
        Ok(Self {
            socket,
            name,
            identity: (md.dev(), md.ino()),
        })
    }
}

#[cfg(unix)]
impl Drop for Listener {
    fn drop(&mut self) {
        if fs::symlink_metadata(&self.name)
            .is_ok_and(|md| md.file_type().is_socket() && (md.dev(), md.ino()) == self.identity)
        {
            let _ = fs::remove_file(&self.name);
        }
    }
}

fn path(buf: &[u8]) -> io::Result<&Path> {
    let text = std::str::from_utf8(buf).map_err(|_| ErrorKind::InvalidInput)?;
    if text.is_empty() || text.contains('\0') || text.ends_with('/') {
        return Err(ErrorKind::InvalidInput.into());
    }
    let path = Path::new(text);
    if path.file_name().is_none() {
        return Err(ErrorKind::InvalidInput.into());
    }
    Ok(path)
}

fn virtual_path(path: &Path) -> PathBuf {
    let mut normalized = PathBuf::from("/");
    for part in path.components() {
        match part {
            Component::Normal(name) => normalized.push(name),
            Component::ParentDir => {
                normalized.pop();
            }
            _ => {}
        }
    }
    normalized
}

impl Network {
    pub fn unix_listen(
        &mut self,
        bytes: &[u8],
        sim: bool,
        owner: usize,
        id: i64,
    ) -> io::Result<i64> {
        if !sim && !cfg!(unix) {
            return Err(ErrorKind::Unsupported.into());
        }
        let path = path(bytes)?;
        let socket = if sim {
            let name = virtual_path(path);
            if self
                .entries
                .values()
                .any(|e| matches!(&e.socket, Socket::VUnixListen {path, ..} if path == &name))
            {
                return Err(ErrorKind::AddrInUse.into());
            }
            Socket::VUnixListen {
                path: name,
                queue: VecDeque::new(),
            }
        } else {
            #[cfg(unix)]
            {
                Socket::UnixListener(Listener::bind(path)?)
            }
            #[cfg(not(unix))]
            {
                return Err(ErrorKind::Unsupported.into());
            }
        };
        Ok(self.insert(id, owner, socket))
    }

    pub fn unix_connect(
        &mut self,
        bytes: &[u8],
        sim: bool,
        owner: usize,
        id: i64,
        pending: &mut Option<i64>,
    ) -> io::Result<i64> {
        if !sim && !cfg!(unix) {
            return Err(ErrorKind::Unsupported.into());
        }
        let path = path(bytes)?;
        if sim {
            let name = virtual_path(path);
            let queue = self
                .entries
                .values_mut()
                .find_map(|e| match &mut e.socket {
                    Socket::VUnixListen { path, queue } if path == &name => Some(queue),
                    _ => None,
                })
                .ok_or(ErrorKind::ConnectionRefused)?;
            if queue.len() >= virtual_socket::QUEUE {
                return Err(ErrorKind::ConnectionRefused.into());
            }
            let (client, server) = Stream::pair(None, None);
            queue.push_back(server);
            return Ok(self.insert(id, owner, Socket::VStream(client)));
        }
        #[cfg(unix)]
        {
            if let Some(id) = *pending {
                let Socket::UnixStream(s) = &self.entry(id)?.socket else {
                    return Err(ErrorKind::InvalidInput.into());
                };
                if let Some(e) = s.take_error()? {
                    return Err(e);
                }
                return match s.peer_addr() {
                    Err(e) if e.kind() == ErrorKind::NotConnected => {
                        Err(ErrorKind::WouldBlock.into())
                    }
                    result => result.map(|_| id),
                };
            }
            let s = mio::net::UnixStream::connect(path).map_err(|e| {
                if e.kind() == ErrorKind::NotFound {
                    io::Error::from(ErrorKind::ConnectionRefused)
                } else {
                    e
                }
            })?;
            // A local connection often completes immediately.
            if s.peer_addr().is_ok() {
                return Ok(self.insert(id, owner, Socket::UnixStream(s)));
            }
            *pending = Some(self.insert(id, owner, Socket::UnixStream(s)));
            Err(ErrorKind::WouldBlock.into())
        }
        #[cfg(not(unix))]
        {
            let _ = pending;
            Err(ErrorKind::Unsupported.into())
        }
    }
}
