//! In-memory TCP/Unix byte streams and message-oriented UDP queues.
use super::*;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, Shutdown, SocketAddrV4, SocketAddrV6};
use std::sync::{Arc, Mutex};

const WINDOW: usize = 64 * 1024;
pub(super) const QUEUE: usize = 128;

#[derive(Debug, Default)]
struct Pipe {
    bytes: VecDeque<u8>,
    closed: bool,
}

#[derive(Debug)]
pub(super) struct Stream {
    incoming: Arc<Mutex<Pipe>>,
    outgoing: Arc<Mutex<Pipe>>,
    endpoints: Option<(SocketAddr, SocketAddr)>,
    nodelay: bool,
}
impl Drop for Stream {
    fn drop(&mut self) {
        self.incoming.lock().expect("virtual pipe lock").closed = true;
        self.outgoing.lock().expect("virtual pipe lock").closed = true;
    }
}
impl Stream {
    pub(super) fn pair(
        client: Option<(SocketAddr, SocketAddr)>,
        server: Option<(SocketAddr, SocketAddr)>,
    ) -> (Self, Self) {
        let a = Arc::new(Mutex::new(Pipe::default()));
        let b = Arc::new(Mutex::new(Pipe::default()));
        (
            Self {
                incoming: a.clone(),
                outgoing: b.clone(),
                endpoints: client,
                nodelay: false,
            },
            Self {
                incoming: b,
                outgoing: a,
                endpoints: server,
                nodelay: false,
            },
        )
    }
    pub fn local_addr(&self) -> io::Result<SocketAddr> {
        self.endpoints
            .map(|e| e.0)
            .ok_or(ErrorKind::InvalidInput.into())
    }
    pub fn peer_addr(&self) -> io::Result<SocketAddr> {
        self.endpoints
            .map(|e| e.1)
            .ok_or(ErrorKind::InvalidInput.into())
    }
    pub fn set_nodelay(&mut self, nodelay: bool) {
        self.nodelay = nodelay;
    }
    pub fn shutdown(&self, how: Shutdown) {
        match how {
            Shutdown::Read => {
                self.incoming.lock().expect("virtual pipe lock").closed = true;
            }
            Shutdown::Write => {
                self.outgoing.lock().expect("virtual pipe lock").closed = true;
            }
            Shutdown::Both => {
                self.incoming.lock().expect("virtual pipe lock").closed = true;
                self.outgoing.lock().expect("virtual pipe lock").closed = true;
            }
        }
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
    pub fn peek(&self, buf: &mut [u8]) -> io::Result<usize> {
        let p = self.incoming.lock().expect("virtual pipe lock");
        if !buf.is_empty() && p.bytes.is_empty() && !p.closed {
            return Err(ErrorKind::WouldBlock.into());
        }
        let n = buf.len().min(p.bytes.len());
        for (out, &value) in buf.iter_mut().zip(p.bytes.iter().take(n)) {
            *out = value;
        }
        Ok(n)
    }
}

impl Network {
    fn next_ephemeral(&mut self) -> u16 {
        let port = self.ephemeral;
        self.ephemeral = self.ephemeral.checked_add(1).unwrap_or(49152);
        port
    }
    fn available(&self, addr: SocketAddr, only_v6: bool, udp: bool, reuse: bool) -> bool {
        !self.entries.values().any(|e| match &e.socket {
            Socket::VListen {
                addr: a,
                only_v6: a_only,
                ..
            } if !udp => bind_overlaps(*a, *a_only, addr, only_v6),
            Socket::VUdp {
                addr: a,
                reuse: can_reuse,
                only_v6: a_only,
                ..
            } if udp => !(*can_reuse && reuse) && bind_overlaps(*a, *a_only, addr, only_v6),
            _ => false,
        })
    }
    pub(super) fn local(
        &mut self,
        mut addr: SocketAddr,
        only_v6: bool,
        udp: bool,
        reuse: bool,
    ) -> io::Result<SocketAddr> {
        if addr.port() == 0 {
            for _ in 49152..=65535 {
                let port = self.next_ephemeral();
                addr.set_port(port);
                if self.available(addr, only_v6, udp, reuse) {
                    return Ok(addr);
                }
            }
        } else if self.available(addr, only_v6, udp, reuse) {
            return Ok(addr);
        }
        Err(ErrorKind::AddrInUse.into())
    }
    pub(super) fn dial(&mut self, addr: SocketAddr) -> io::Result<Socket> {
        let listener_info = self.entries.values().find_map(|e| match &e.socket {
            Socket::VListen {
                addr: a, only_v6, ..
            } if target_matches(*a, *only_v6, addr) => Some((*a, *only_v6)),
            _ => None,
        });
        let Some((listener_addr, _only_v6)) = listener_info else {
            return Err(ErrorKind::ConnectionRefused.into());
        };
        let client_port = self.next_ephemeral();
        let (client_local, client_peer, server_local, server_peer) =
            stream_endpoints(listener_addr, addr, client_port);
        let queue = self
            .entries
            .values_mut()
            .find_map(|e| match &mut e.socket {
                Socket::VListen {
                    addr: a,
                    only_v6,
                    queue: q,
                    ..
                } if target_matches(*a, *only_v6, addr) => Some(q),
                _ => None,
            })
            .ok_or(ErrorKind::ConnectionRefused)?;
        if queue.len() >= QUEUE {
            return Err(ErrorKind::ConnectionRefused.into());
        }
        let (client, server) = Stream::pair(
            Some((client_local, client_peer)),
            Some((server_local, server_peer)),
        );
        queue.push_back(server);
        Ok(Socket::VStream(client))
    }
    pub(super) fn datagram(
        &mut self,
        src: SocketAddr,
        dst: SocketAddr,
        loopback: bool,
        bytes: &[u8],
    ) -> io::Result<usize> {
        if bytes.len() > 65507 {
            return Err(ErrorKind::InvalidInput.into());
        }
        if dst.ip().is_multicast() {
            if loopback {
                for e in self.entries.values_mut() {
                    if let Socket::VUdp {
                        addr,
                        multicast,
                        queue,
                        ..
                    } = &mut e.socket
                        && addr.port() == dst.port()
                        && (addr.ip().is_unspecified() || addr.ip() == dst.ip())
                        && multicast.joined(dst.ip())
                        && queue.len() < QUEUE
                    {
                        queue.push_back((src, bytes.to_vec()));
                    }
                }
            }
            return Ok(bytes.len());
        }
        if let Some((listener_addr, queue)) =
            self.entries.values_mut().find_map(|e| match &mut e.socket {
                Socket::VUdp {
                    addr: a,
                    only_v6,
                    queue: q,
                    ..
                } if target_matches(*a, *only_v6, dst) => Some((*a, q)),
                _ => None,
            })
            && queue.len() < QUEUE
        {
            let reported_src = match (listener_addr, src) {
                (SocketAddr::V6(_), SocketAddr::V4(v4)) => {
                    SocketAddr::V6(SocketAddrV6::new(v4.ip().to_ipv6_mapped(), v4.port(), 0, 0))
                }
                _ => src,
            };
            queue.push_back((reported_src, bytes.to_vec()));
        }
        Ok(bytes.len())
    }
}

fn stream_endpoints(
    listener: SocketAddr,
    dst: SocketAddr,
    client_port: u16,
) -> (SocketAddr, SocketAddr, SocketAddr, SocketAddr) {
    match (listener, dst) {
        (SocketAddr::V6(l6), SocketAddr::V4(d4)) => {
            let v4_ip = if d4.ip().is_unspecified() {
                Ipv4Addr::LOCALHOST
            } else {
                *d4.ip()
            };
            let c_local = SocketAddr::V4(SocketAddrV4::new(v4_ip, client_port));
            let c_peer = SocketAddr::V4(SocketAddrV4::new(v4_ip, d4.port()));
            let mapped = v4_ip.to_ipv6_mapped();
            let s_local = SocketAddr::V6(SocketAddrV6::new(mapped, l6.port(), 0, 0));
            let s_peer = SocketAddr::V6(SocketAddrV6::new(mapped, client_port, 0, 0));
            (c_local, c_peer, s_local, s_peer)
        }
        (SocketAddr::V4(l4), SocketAddr::V4(d4)) => {
            let ip = if d4.ip().is_unspecified() {
                Ipv4Addr::LOCALHOST
            } else {
                *d4.ip()
            };
            let s_ip = if l4.ip().is_unspecified() {
                ip
            } else {
                *l4.ip()
            };
            let c_local = SocketAddr::V4(SocketAddrV4::new(ip, client_port));
            let c_peer = SocketAddr::V4(SocketAddrV4::new(s_ip, d4.port()));
            let s_local = SocketAddr::V4(SocketAddrV4::new(s_ip, l4.port()));
            (c_local, c_peer, s_local, c_local)
        }
        (SocketAddr::V6(l6), SocketAddr::V6(d6)) => {
            let ip = if d6.ip().is_unspecified() {
                Ipv6Addr::LOCALHOST
            } else {
                *d6.ip()
            };
            let s_ip = if l6.ip().is_unspecified() {
                ip
            } else {
                *l6.ip()
            };
            let scope = if d6.scope_id() != 0 {
                d6.scope_id()
            } else {
                l6.scope_id()
            };
            let c_local = SocketAddr::V6(SocketAddrV6::new(ip, client_port, 0, scope));
            let c_peer = SocketAddr::V6(SocketAddrV6::new(s_ip, d6.port(), 0, scope));
            let s_local = SocketAddr::V6(SocketAddrV6::new(s_ip, l6.port(), 0, scope));
            (c_local, c_peer, s_local, c_local)
        }
        (SocketAddr::V4(_), SocketAddr::V6(d6)) => {
            let v4_ip = d6.ip().to_ipv4_mapped().unwrap_or(Ipv4Addr::LOCALHOST);
            let c_local =
                SocketAddr::V6(SocketAddrV6::new(*d6.ip(), client_port, 0, d6.scope_id()));
            let s_local = SocketAddr::V4(SocketAddrV4::new(v4_ip, d6.port()));
            let s_peer = SocketAddr::V4(SocketAddrV4::new(v4_ip, client_port));
            (c_local, dst, s_local, s_peer)
        }
    }
}

fn is_dual_stack_v6_any(addr: SocketAddr, only_v6: bool) -> bool {
    !only_v6 && matches!(addr.ip(), IpAddr::V6(v6) if v6.is_unspecified())
}

fn bind_overlaps(a: SocketAddr, a_only_v6: bool, b: SocketAddr, b_only_v6: bool) -> bool {
    if a.port() != b.port() {
        return false;
    }
    if a.is_ipv4() == b.is_ipv4() {
        return a.ip() == b.ip() || a.ip().is_unspecified() || b.ip().is_unspecified();
    }
    // Cross-family overlap only occurs when the IPv6 side is dual-stack `[::]`.
    (is_dual_stack_v6_any(a, a_only_v6) && b.is_ipv4())
        || (is_dual_stack_v6_any(b, b_only_v6) && a.is_ipv4())
}

fn target_matches(listener: SocketAddr, only_v6: bool, target: SocketAddr) -> bool {
    if listener.port() != target.port() {
        return false;
    }
    if listener.is_ipv4() == target.is_ipv4() {
        if listener.ip() == target.ip() || listener.ip().is_unspecified() {
            return true;
        }
        if let (SocketAddr::V6(l6), SocketAddr::V6(t6)) = (listener, target)
            && l6.ip().is_unspecified()
            && (!only_v6 || t6.ip().to_ipv4_mapped().is_none())
        {
            return true;
        }
        return false;
    }
    // Dual-stack `[::]:port` (only_v6 == false) accepts IPv4 targets.
    if is_dual_stack_v6_any(listener, only_v6) && target.is_ipv4() {
        return true;
    }
    // IPv4-mapped IPv6 target `[::ffff:a.b.c.d]:port` can reach IPv4 listener if unspecified or matching.
    if let (SocketAddr::V4(l4), SocketAddr::V6(t6)) = (listener, target)
        && let Some(mapped) = t6.ip().to_ipv4_mapped()
    {
        return *l4.ip() == mapped || l4.ip().is_unspecified();
    }
    false
}
