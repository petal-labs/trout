//! In-memory TCP byte streams and message-oriented UDP queues.
use super::*;
use std::sync::{Arc, Mutex};

const WINDOW: usize = 64 * 1024;
const QUEUE: usize = 128;

#[derive(Debug, Default)]
struct Pipe {
    bytes: VecDeque<u8>,
    closed: bool,
}

#[derive(Debug)]
pub(super) struct Stream {
    incoming: Arc<Mutex<Pipe>>,
    outgoing: Arc<Mutex<Pipe>>,
}
impl Drop for Stream {
    fn drop(&mut self) {
        self.incoming.lock().expect("virtual pipe lock").closed = true;
        self.outgoing.lock().expect("virtual pipe lock").closed = true;
    }
}
impl Stream {
    fn pair() -> (Self, Self) {
        let a = Arc::new(Mutex::new(Pipe::default()));
        let b = Arc::new(Mutex::new(Pipe::default()));
        (
            Self {
                incoming: a.clone(),
                outgoing: b.clone(),
            },
            Self {
                incoming: b,
                outgoing: a,
            },
        )
    }
    pub fn ready(&self, write: bool) -> bool {
        if write {
            let p = self.outgoing.lock().expect("virtual pipe lock");
            p.closed || p.bytes.len() < WINDOW
        } else {
            let p = self.incoming.lock().expect("virtual pipe lock");
            p.closed || !p.bytes.is_empty()
        }
    }
    pub fn send(&self, buf: &[u8]) -> io::Result<usize> {
        let mut p = self.outgoing.lock().expect("virtual pipe lock");
        if p.closed {
            return Err(ErrorKind::BrokenPipe.into());
        }
        let count = buf.len().min(WINDOW - p.bytes.len());
        if count == 0 && !buf.is_empty() {
            return Err(ErrorKind::WouldBlock.into());
        }
        p.bytes.extend(&buf[..count]);
        Ok(count)
    }
    pub fn recv(&self, buf: &mut [u8]) -> io::Result<usize> {
        let mut p = self.incoming.lock().expect("virtual pipe lock");
        if !buf.is_empty() && p.bytes.is_empty() && !p.closed {
            return Err(ErrorKind::WouldBlock.into());
        }
        let n = buf.len().min(p.bytes.len());
        for (out, value) in buf.iter_mut().zip(p.bytes.drain(..n)) {
            *out = value;
        }
        Ok(n)
    }
}

impl Network {
    fn available(&self, addr: SocketAddr, udp: bool) -> bool {
        !self.entries.values().any(|e| match &e.socket {
            Socket::VListen(a, _) if !udp => overlaps(*a, addr),
            Socket::VUdp(a, _) if udp => overlaps(*a, addr),
            _ => false,
        })
    }
    pub(super) fn local(&mut self, mut addr: SocketAddr, udp: bool) -> io::Result<SocketAddr> {
        if addr.port() == 0 {
            for _ in 49152..=65535 {
                addr.set_port(self.ephemeral);
                self.ephemeral = self.ephemeral.checked_add(1).unwrap_or(49152);
                if self.available(addr, udp) {
                    return Ok(addr);
                }
            }
        } else if self.available(addr, udp) {
            return Ok(addr);
        }
        Err(ErrorKind::AddrInUse.into())
    }
    pub(super) fn dial(&mut self, addr: SocketAddr) -> io::Result<Socket> {
        let queue = self
            .entries
            .values_mut()
            .find_map(|e| match &mut e.socket {
                Socket::VListen(a, q) if overlaps(*a, addr) => Some(q),
                _ => None,
            })
            .ok_or(ErrorKind::ConnectionRefused)?;
        if queue.len() >= QUEUE {
            return Err(ErrorKind::ConnectionRefused.into());
        }
        let (client, server) = Stream::pair();
        queue.push_back(server);
        Ok(Socket::VStream(client))
    }
    pub(super) fn datagram(
        &mut self,
        src: SocketAddr,
        dst: SocketAddr,
        bytes: &[u8],
    ) -> io::Result<usize> {
        if bytes.len() > 65507 {
            return Err(ErrorKind::InvalidInput.into());
        }
        if let Some(queue) = self.entries.values_mut().find_map(|e| match &mut e.socket {
            Socket::VUdp(a, q) if overlaps(*a, dst) => Some(q),
            _ => None,
        }) && queue.len() < QUEUE
        {
            queue.push_back((src, bytes.to_vec()));
        }
        Ok(bytes.len())
    }
}
fn overlaps(a: SocketAddr, b: SocketAddr) -> bool {
    a.port() == b.port()
        && a.is_ipv4() == b.is_ipv4()
        && (a.ip() == b.ip() || a.ip().is_unspecified() || b.ip().is_unspecified())
}
