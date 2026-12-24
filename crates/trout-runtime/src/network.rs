//! Nonblocking host sockets and process-local virtual endpoints. No user buffer is retained.
#[cfg(not(target_family = "wasm"))]
use crate::reactor::Reactor;
use crate::standard_io::Op;
#[cfg(not(target_family = "wasm"))]
use mio::{
    Interest,
    net::{TcpListener, TcpStream, UdpSocket},
    unix::SourceFd,
};
use std::{
    collections::{BTreeMap, BTreeSet, VecDeque},
    io::{self, ErrorKind},
    net::SocketAddr,
};
#[cfg(not(target_family = "wasm"))]
use std::{
    io::{Read, Write},
    os::fd::AsRawFd,
};
mod virtual_socket;
use virtual_socket::Stream;
#[cfg(not(target_family = "wasm"))]
pub(crate) mod tls;

#[derive(Debug)]
#[cfg_attr(
    target_family = "wasm",
    expect(
        clippy::enum_variant_names,
        reason = "only virtual sockets exist on Wasm"
    )
)]
enum Socket {
    #[cfg(not(target_family = "wasm"))]
    Listener(TcpListener),
    #[cfg(not(target_family = "wasm"))]
    Stream(TcpStream),
    #[cfg(not(target_family = "wasm"))]
    Udp(UdpSocket),
    #[cfg(not(target_family = "wasm"))]
    TlsConfig(
        std::sync::Arc<rustls::ClientConfig>,
        std::sync::Arc<rustls::RootCertStore>,
    ),
    #[cfg(not(target_family = "wasm"))]
    TlsPendingClient(tls::PendingClient),
    #[cfg(not(target_family = "wasm"))]
    Tls(Box<tls::Session>),
    #[cfg(not(target_family = "wasm"))]
    TlsPendingListener(tls::PendingListener),
    #[cfg(not(target_family = "wasm"))]
    TlsListener(
        TcpListener,
        std::sync::Arc<rustls::ServerConfig>,
        Option<std::sync::Arc<rustls::RootCertStore>>,
    ),
    VListen(SocketAddr, VecDeque<Stream>),
    VStream(Stream),
    VUdp(SocketAddr, VecDeque<(SocketAddr, Vec<u8>)>),
}
#[derive(Debug)]
struct Entry {
    owner: usize,
    socket: Socket,
    target: Option<SocketAddr>,
    peer: Option<SocketAddr>,
}
#[derive(Debug)]
pub(crate) struct Network {
    entries: BTreeMap<i64, Entry>,
    faults: BTreeSet<SocketAddr>,
    ephemeral: u16,
}
impl Default for Network {
    fn default() -> Self {
        Self {
            entries: BTreeMap::new(),
            faults: BTreeSet::new(),
            ephemeral: 49152,
        }
    }
}
pub(super) fn address(buf: &[u8]) -> io::Result<SocketAddr> {
    std::str::from_utf8(buf)
        .ok()
        .and_then(|s| s.parse().ok())
        .ok_or(ErrorKind::InvalidInput.into())
}

#[cfg(not(target_family = "wasm"))]
fn check_connected(stream: &TcpStream) -> io::Result<()> {
    if let Some(error) = stream.take_error()? {
        return Err(error);
    }
    match stream.peer_addr() {
        Err(e) if e.kind() == ErrorKind::NotConnected => Err(ErrorKind::WouldBlock.into()),
        result => result.map(|_| ()),
    }
}

impl Network {
    pub fn active(&self) -> usize {
        self.entries.len()
    }
    pub fn last_owned(&self, start: usize, extent: usize) -> Option<i64> {
        self.entries
            .iter()
            .rev()
            .find(|(_, e)| e.owner.checked_sub(start).is_some_and(|n| n < extent))
            .map(|(id, _)| *id)
    }
    pub fn close(&mut self, id: i64) -> bool {
        self.entries.remove(&id).is_some()
    }
    fn entry(&mut self, id: i64) -> io::Result<&mut Entry> {
        self.entries.get_mut(&id).ok_or(ErrorKind::NotFound.into())
    }
    fn insert(&mut self, id: i64, owner: usize, socket: Socket) -> i64 {
        self.entries.insert(
            id,
            Entry {
                owner,
                socket,
                target: None,
                peer: None,
            },
        );
        id
    }
    fn fault(&mut self, addr: SocketAddr) -> io::Result<()> {
        if self.faults.remove(&addr) {
            Err(ErrorKind::ConnectionReset.into())
        } else {
            Ok(())
        }
    }
    pub fn inject(&mut self, buf: &[u8], sim: bool) -> io::Result<i64> {
        if !sim {
            return Err(ErrorKind::Unsupported.into());
        }
        self.faults.insert(address(buf)?);
        Ok(0)
    }
    pub fn bind(
        &mut self,
        op: Op,
        buf: &[u8],
        sim: bool,
        owner: usize,
        id: i64,
    ) -> io::Result<i64> {
        let addr = address(buf)?;
        self.fault(addr)?;
        let socket = match (op, sim) {
            (Op::NetListen, true) => Socket::VListen(self.local(addr, false)?, VecDeque::new()),
            #[cfg(not(target_family = "wasm"))]
            (Op::NetListen, false) => Socket::Listener(TcpListener::bind(addr)?),
            (Op::NetUdpBind, true) => Socket::VUdp(self.local(addr, true)?, VecDeque::new()),
            #[cfg(not(target_family = "wasm"))]
            (Op::NetUdpBind, false) => Socket::Udp(UdpSocket::bind(addr)?),
            #[cfg(target_family = "wasm")]
            (_, false) => return Err(ErrorKind::Unsupported.into()),
            _ => return Err(ErrorKind::InvalidInput.into()),
        };
        Ok(self.insert(id, owner, socket))
    }
    pub fn connect(
        &mut self,
        buf: &[u8],
        sim: bool,
        owner: usize,
        id: i64,
        pending: &mut Option<i64>,
    ) -> io::Result<i64> {
        #[cfg(not(target_family = "wasm"))]
        if let Some(id) = *pending {
            let Socket::Stream(stream) = &self.entry(id)?.socket else {
                return Err(ErrorKind::InvalidInput.into());
            };
            return check_connected(stream).map(|()| id);
        }
        let addr = address(buf)?;
        self.fault(addr)?;
        if sim {
            let socket = self.dial(addr)?;
            return Ok(self.insert(id, owner, socket));
        }
        #[cfg(not(target_family = "wasm"))]
        {
            let socket = Socket::Stream(TcpStream::connect(addr)?);
            *pending = Some(self.insert(id, owner, socket));
            Err(ErrorKind::WouldBlock.into())
        }
        #[cfg(target_family = "wasm")]
        {
            let _ = pending;
            Err(ErrorKind::Unsupported.into())
        }
    }
    pub fn accept(&mut self, listener: i64, owner: usize, id: i64) -> io::Result<i64> {
        let socket = match &mut self.entry(listener)?.socket {
            #[cfg(not(target_family = "wasm"))]
            Socket::Listener(l) => Socket::Stream(l.accept()?.0),
            Socket::VListen(_, q) => Socket::VStream(q.pop_front().ok_or(ErrorKind::WouldBlock)?),
            _ => return Err(ErrorKind::InvalidInput.into()),
        };
        Ok(self.insert(id, owner, socket))
    }
    pub fn target(&mut self, id: i64, buf: &[u8]) -> io::Result<i64> {
        let addr = address(buf)?;
        let e = self.entry(id)?;
        match e.socket {
            Socket::VUdp(..) => {}
            #[cfg(not(target_family = "wasm"))]
            Socket::Udp(_) => {}
            _ => return Err(ErrorKind::InvalidInput.into()),
        }
        e.target = Some(addr);
        Ok(0)
    }
    pub fn send(&mut self, op: Op, id: i64, buf: &[u8]) -> io::Result<usize> {
        let e = self.entry(id)?;
        match (&mut e.socket, op) {
            #[cfg(not(target_family = "wasm"))]
            (Socket::Stream(s), Op::NetSend) => s.write(buf),
            (Socket::VStream(s), Op::NetSend) => s.send(buf),
            #[cfg(not(target_family = "wasm"))]
            (Socket::Udp(s), Op::NetSendTo) => {
                s.send_to(buf, e.target.ok_or(ErrorKind::AddrNotAvailable)?)
            }
            (Socket::VUdp(a, _), Op::NetSendTo) => {
                let (src, dst) = (*a, e.target.ok_or(ErrorKind::AddrNotAvailable)?);
                self.fault(dst)?;
                self.datagram(src, dst, buf)
            }
            _ => Err(ErrorKind::InvalidInput.into()),
        }
    }
    pub fn recv(&mut self, op: Op, id: i64, buf: &mut [u8]) -> io::Result<usize> {
        let e = self.entry(id)?;
        match (&mut e.socket, op) {
            #[cfg(not(target_family = "wasm"))]
            (Socket::Stream(s), Op::NetRecv) => s.read(buf),
            (Socket::VStream(s), Op::NetRecv) => s.recv(buf),
            #[cfg(not(target_family = "wasm"))]
            (Socket::Udp(s), Op::NetRecvFrom) => {
                let (n, addr) = s.recv_from(buf)?;
                e.peer = Some(addr);
                Ok(n)
            }
            (Socket::VUdp(_, q), Op::NetRecvFrom) => {
                let (addr, data) = q.pop_front().ok_or(ErrorKind::WouldBlock)?;
                let n = data.len().min(buf.len());
                buf[..n].copy_from_slice(&data[..n]);
                e.peer = Some(addr);
                Ok(n)
            }
            _ => Err(ErrorKind::InvalidInput.into()),
        }
    }
    pub fn endpoint(&mut self, id: i64, peer: bool, buf: &mut [u8]) -> io::Result<usize> {
        let e = self.entry(id)?;
        let addr = if peer {
            e.peer.ok_or(ErrorKind::NotConnected)?
        } else {
            match &e.socket {
                #[cfg(not(target_family = "wasm"))]
                Socket::Listener(l) | Socket::TlsListener(l, ..) => l.local_addr()?,
                #[cfg(not(target_family = "wasm"))]
                Socket::Udp(s) => s.local_addr()?,
                Socket::VListen(a, _) | Socket::VUdp(a, _) => *a,
                _ => return Err(ErrorKind::InvalidInput.into()),
            }
        };
        let text = addr.to_string();
        buf.get_mut(..text.len())
            .ok_or(ErrorKind::InvalidInput)?
            .copy_from_slice(text.as_bytes());
        Ok(text.len())
    }
    pub fn ready(&self, id: i64, write: bool) -> bool {
        self.entries.get(&id).is_none_or(|e| match &e.socket {
            Socket::VListen(_, q) => !q.is_empty(),
            Socket::VStream(s) => s.ready(write),
            Socket::VUdp(_, q) => write || !q.is_empty(),
            #[cfg(not(target_family = "wasm"))]
            _ => false,
        })
    }
    #[cfg(not(target_family = "wasm"))]
    pub fn register(&self, poll: &Reactor, id: i64, interest: Interest) -> io::Result<()> {
        let fd = match &self.entries.get(&id).ok_or(ErrorKind::NotFound)?.socket {
            Socket::Listener(s) | Socket::TlsListener(s, ..) => s.as_raw_fd(),
            Socket::Stream(s) => s.as_raw_fd(),
            Socket::Udp(s) => s.as_raw_fd(),
            Socket::Tls(s) => s.socket()?.as_raw_fd(),
            _ => return Err(ErrorKind::InvalidInput.into()),
        };
        poll.register(&mut SourceFd(&fd), id as usize, interest)
    }
}
