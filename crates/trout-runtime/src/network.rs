//! Nonblocking host sockets and process-local virtual endpoints. No user buffer is retained.
#[cfg(unix)]
use crate::reactor::Reactor;
use crate::services::{NetSlot, Services};
use crate::standard_io::Op;
#[cfg(unix)]
use mio::unix::SourceFd;
#[cfg(not(target_family = "wasm"))]
use mio::{
    Interest,
    net::{TcpListener, TcpStream, UdpSocket},
};
#[cfg(unix)]
use std::os::fd::AsRawFd;
use std::{
    collections::{BTreeMap, BTreeSet, VecDeque},
    io::{self, ErrorKind},
    net::{IpAddr, Ipv6Addr, Shutdown, SocketAddr, SocketAddrV6},
};
#[cfg(not(target_family = "wasm"))]
use std::{
    io::{Read, Write},
    net::ToSocketAddrs,
    time::{Duration, Instant},
};
mod multicast;
mod unix_socket;
mod virtual_socket;
#[cfg(windows)]
mod windows;
use virtual_socket::Stream;
#[cfg(not(target_family = "wasm"))]
pub(crate) mod tls;

pub(crate) const NET_OPT_V6ONLY_FALSE: i64 = 1;
pub(crate) const NET_OPT_V6ONLY_TRUE: i64 = 2;
pub(crate) const NET_OPT_REUSE_ADDR_FALSE: i64 = 4;
pub(crate) const NET_OPT_REUSE_ADDR_TRUE: i64 = 8;
const NET_OPT_KNOWN: i64 =
    NET_OPT_V6ONLY_FALSE | NET_OPT_V6ONLY_TRUE | NET_OPT_REUSE_ADDR_FALSE | NET_OPT_REUSE_ADDR_TRUE;

const RESOLVE_RECORD_BYTES: usize = 24;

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
    // A TLS configuration, listener or session, created only by TLS code.
    #[cfg(not(target_family = "wasm"))]
    Tls(Box<dyn TlsSocket>),
    #[cfg(unix)]
    UnixListener(unix_socket::Listener),
    #[cfg(unix)]
    UnixStream(mio::net::UnixStream),
    VUnixListen {
        path: std::path::PathBuf,
        queue: VecDeque<Stream>,
    },
    VListen {
        addr: SocketAddr,
        only_v6: bool,
        queue: VecDeque<Stream>,
    },
    VStream(Stream),
    VUdp {
        reuse: bool,
        multicast: multicast::Options,
        addr: SocketAddr,
        only_v6: bool,
        queue: VecDeque<(SocketAddr, Vec<u8>)>,
    },
}
/// The parts of a TLS handle that plain socket code needs. Only TLS code creates one, so
/// socket code reaches TLS through this vtable and a program without TLS links none of it.
#[cfg(not(target_family = "wasm"))]
pub(super) trait TlsSocket: std::fmt::Debug + std::any::Any {
    /// The TCP connection of a session.
    fn stream(&self) -> Option<io::Result<&TcpStream>>;
    /// The TCP listener of a TLS listener.
    fn listener(&self) -> Option<&TcpListener>;
    /// Whether a session has TLS records queued to send.
    fn wants_write(&self) -> bool;
    #[cfg(windows)]
    fn source(&mut self) -> io::Result<&mut dyn mio::event::Source>;
    fn as_any_mut(&mut self) -> &mut dyn std::any::Any;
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
    #[cfg(windows)]
    selector: Option<windows::Selector>,
    faults: BTreeSet<SocketAddr>,
    dns_sim: BTreeMap<String, Vec<IpAddr>>,
    dns_timeouts: BTreeSet<String>,
    ephemeral: u16,
    // The target staged by `NetResolveHost` outside a scope.
    pub(crate) resolve_target: Option<(String, u16)>,
    pub(crate) interface_snapshot: Option<Vec<u8>>,
}
impl Default for Network {
    fn default() -> Self {
        Self {
            entries: BTreeMap::new(),
            #[cfg(windows)]
            selector: None,
            faults: BTreeSet::new(),
            dns_sim: BTreeMap::new(),
            dns_timeouts: BTreeSet::new(),
            ephemeral: 49152,
            resolve_target: None,
            interface_snapshot: None,
        }
    }
}

impl NetSlot for Network {
    fn active(&self) -> usize {
        self.entries.len()
    }
    fn last_owned(&self, start: usize, extent: usize) -> Option<i64> {
        self.entries
            .iter()
            .rev()
            .find(|(_, e)| e.owner.checked_sub(start).is_some_and(|n| n < extent))
            .map(|(id, _)| *id)
    }
    fn close(&mut self, id: i64) -> bool {
        let closed = self.entries.remove(&id).is_some();
        #[cfg(windows)]
        if self.entries.is_empty() {
            self.selector = None;
        }
        closed
    }
    fn reown(&mut self, id: i64, owner: usize) -> bool {
        let Some(entry) = self.entries.get_mut(&id) else {
            return false;
        };
        let transferable = match &entry.socket {
            #[cfg(not(target_family = "wasm"))]
            Socket::Stream(_) => true,
            #[cfg(unix)]
            Socket::UnixStream(_) => true,
            #[cfg(not(target_family = "wasm"))]
            Socket::Tls(tls) => tls.listener().is_none(),
            Socket::VStream(_) => true,
            _ => false,
        };
        if !transferable {
            return false;
        }
        entry.owner = owner;
        true
    }
    fn ready(&self, id: i64, write: bool) -> bool {
        self.entries.get(&id).is_none_or(|e| match &e.socket {
            Socket::VListen { queue: q, .. } | Socket::VUnixListen { queue: q, .. } => {
                !q.is_empty()
            }
            Socket::VStream(s) => s.ready(write),
            Socket::VUdp { queue: q, .. } => write || !q.is_empty(),
            #[cfg(not(target_family = "wasm"))]
            _ => false,
        })
    }
    #[cfg(not(target_family = "wasm"))]
    fn wait(
        &mut self,
        sources: &[(i64, bool)],
        #[cfg(unix)] signals: &[(usize, std::os::fd::RawFd)],
        end: Option<Instant>,
        ready_out: Option<&mut Vec<usize>>,
        wake_sinks: &[std::sync::Arc<dyn crate::services::WakeSink>],
    ) -> io::Result<crate::telemetry::ReactorWaitStats> {
        let mut interests = BTreeMap::<i64, Interest>::new();
        for &(id, write) in sources {
            // Handshake and record reads may also need to flush a TLS flight.
            let interest = if write || self.tls_wants_write(id) {
                Interest::WRITABLE
            } else {
                Interest::READABLE
            };
            interests
                .entry(id)
                .and_modify(|v| *v = v.add(interest))
                .or_insert(interest);
        }
        #[cfg(windows)]
        {
            if self.selector.is_none() {
                self.selector = Some(windows::Selector::new(interests.len())?);
            }
            self.selector.as_mut().expect("initialized selector").wait(
                &mut self.entries,
                &interests,
                end,
                ready_out,
                wake_sinks,
            )
        }
        #[cfg(unix)]
        {
            let mut reactor = Reactor::with_capacity(sources.len().saturating_add(signals.len()))?;
            for (token, fd) in signals {
                reactor.register(&mut SourceFd(fd), *token, Interest::READABLE)?;
            }
            for (id, interest) in interests {
                self.register(&reactor, id, interest)?;
            }
            let mut armed = 0usize;
            if !wake_sinks.is_empty() {
                let waker = std::sync::Arc::new(reactor.waker()?);
                let trigger: std::sync::Arc<dyn Fn() + Send + Sync> =
                    std::sync::Arc::new(move || {
                        let _ = waker.wake();
                    });
                for sink in wake_sinks {
                    if sink.arm(std::sync::Arc::clone(&trigger)) {
                        for prev in &wake_sinks[..armed] {
                            prev.disarm();
                        }
                        return Ok(reactor.stats());
                    }
                    armed += 1;
                }
            }
            let poll_res = reactor.poll_until(end);
            for sink in &wake_sinks[..armed] {
                sink.disarm();
            }
            poll_res?;
            if let Some(out) = ready_out {
                reactor.ready_tokens(out);
            }
            Ok(reactor.stats())
        }
    }
    fn as_any_mut(&mut self) -> &mut dyn std::any::Any {
        self
    }
}

impl Services {
    /// The network slot, created by the first Net or Tls op.
    pub(crate) fn network(&mut self) -> &mut Network {
        let slot = self.net.get_or_insert_with(|| Box::new(Network::default()));
        match slot.as_any_mut().downcast_mut::<Network>() {
            Some(net) => net,
            None => unreachable!("the network slot holds a Network"),
        }
    }
}

pub(crate) fn resolve_zone_id(zone: &str, sim: bool) -> io::Result<u32> {
    if zone.is_empty() || zone.contains('%') || zone.contains('\0') {
        return Err(ErrorKind::InvalidInput.into());
    }
    if zone.bytes().all(|b| b.is_ascii_digit()) {
        return zone
            .parse::<u32>()
            .map_err(|_| ErrorKind::InvalidInput.into());
    }
    if sim {
        return Err(ErrorKind::Unsupported.into());
    }
    #[cfg(windows)]
    {
        if_addrs::get_if_addrs()?
            .into_iter()
            .find(|iface| iface.ip().is_ipv6() && iface.name.eq_ignore_ascii_case(zone))
            .and_then(|iface| iface.index)
            .ok_or(ErrorKind::InvalidInput.into())
    }
    #[cfg(unix)]
    {
        let probe = format!("fe80::1%{zone}");
        let iter = (probe.as_str(), 0u16)
            .to_socket_addrs()
            .map_err(|_| io::Error::from(ErrorKind::InvalidInput))?;
        for addr in iter {
            if let SocketAddr::V6(v6) = addr
                && v6.scope_id() != 0
            {
                return Ok(v6.scope_id());
            }
        }
        Err(ErrorKind::InvalidInput.into())
    }
    #[cfg(target_family = "wasm")]
    {
        Err(ErrorKind::Unsupported.into())
    }
}

fn parse_ip_with_zone(s: &str, sim: bool) -> io::Result<(IpAddr, u32)> {
    if let Ok(ip) = s.parse::<IpAddr>() {
        return Ok((ip, 0));
    }
    if let Some((ip_part, zone_part)) = s.split_once('%') {
        let ip: Ipv6Addr = ip_part.parse().map_err(|_| ErrorKind::InvalidInput)?;
        let scope = resolve_zone_id(zone_part, sim)?;
        return Ok((IpAddr::V6(ip), scope));
    }
    Err(ErrorKind::InvalidInput.into())
}

pub(super) fn address_with_sim(buf: &[u8], sim: bool) -> io::Result<SocketAddr> {
    let s = std::str::from_utf8(buf).map_err(|_| ErrorKind::InvalidInput)?;
    if let Ok(addr) = s.parse::<SocketAddr>() {
        return Ok(addr);
    }
    // Support RFC 6874 IPv6 zone / scope IDs: `[addr%scope]:port`.
    let rest = s.strip_prefix('[').ok_or(ErrorKind::InvalidInput)?;
    let (inside, port_str) = rest.split_once("]:").ok_or(ErrorKind::InvalidInput)?;
    let port: u16 = port_str.parse().map_err(|_| ErrorKind::InvalidInput)?;
    let (ip_part, zone_part) = inside.split_once('%').ok_or(ErrorKind::InvalidInput)?;
    let ip: Ipv6Addr = ip_part.parse().map_err(|_| ErrorKind::InvalidInput)?;
    let scope_id = resolve_zone_id(zone_part, sim)?;
    Ok(SocketAddr::V6(SocketAddrV6::new(ip, port, 0, scope_id)))
}

#[cfg(not(target_family = "wasm"))]
pub(super) fn address(buf: &[u8]) -> io::Result<SocketAddr> {
    address_with_sim(buf, false)
}

fn decode_bind_opts(addr: SocketAddr, flags: i64) -> io::Result<(Option<bool>, Option<bool>)> {
    if (flags & !NET_OPT_KNOWN) != 0 {
        return Err(ErrorKind::InvalidInput.into());
    }
    let only_v6 = match (
        (flags & NET_OPT_V6ONLY_FALSE) != 0,
        (flags & NET_OPT_V6ONLY_TRUE) != 0,
    ) {
        (true, true) => return Err(ErrorKind::InvalidInput.into()),
        (true, false) => Some(false),
        (false, true) => Some(true),
        (false, false) => None,
    };
    let reuse_addr = match (
        (flags & NET_OPT_REUSE_ADDR_FALSE) != 0,
        (flags & NET_OPT_REUSE_ADDR_TRUE) != 0,
    ) {
        (true, true) => return Err(ErrorKind::InvalidInput.into()),
        (true, false) => Some(false),
        (false, true) => Some(true),
        (false, false) => None,
    };
    if only_v6.is_some() && addr.is_ipv4() {
        return Err(ErrorKind::InvalidInput.into());
    }
    Ok((only_v6, reuse_addr))
}

#[cfg(not(target_family = "wasm"))]
fn bind_host_tcp(
    addr: SocketAddr,
    only_v6: Option<bool>,
    reuse_addr: Option<bool>,
) -> io::Result<TcpListener> {
    use socket2::{Domain, Protocol, Socket as Sock2, Type};
    let sock = Sock2::new(Domain::for_address(addr), Type::STREAM, Some(Protocol::TCP))?;
    // Match mio::net::TcpListener::bind default (SO_REUSEADDR = true on Unix) unless overridden.
    sock.set_reuse_address(reuse_addr.unwrap_or(cfg!(unix)))?;
    if let Some(v6_only) = only_v6 {
        sock.set_only_v6(v6_only)?;
    }
    sock.set_nonblocking(true)?;
    sock.bind(&addr.into())?;
    sock.listen(128)?;
    let std_listener: std::net::TcpListener = sock.into();
    Ok(TcpListener::from_std(std_listener))
}

#[cfg(not(target_family = "wasm"))]
fn bind_host_udp(
    addr: SocketAddr,
    only_v6: Option<bool>,
    reuse_addr: Option<bool>,
) -> io::Result<UdpSocket> {
    use socket2::{Domain, Protocol, Socket as Sock2, Type};
    let sock = Sock2::new(Domain::for_address(addr), Type::DGRAM, Some(Protocol::UDP))?;
    if let Some(reuse) = reuse_addr {
        sock.set_reuse_address(reuse)?;
    }
    if let Some(v6_only) = only_v6 {
        sock.set_only_v6(v6_only)?;
    }
    sock.set_nonblocking(true)?;
    sock.bind(&addr.into())?;
    let std_udp: std::net::UdpSocket = sock.into();
    Ok(UdpSocket::from_std(std_udp))
}

fn encode_socket_addrs(addrs: &[SocketAddr], out: &mut [u8]) -> io::Result<usize> {
    if out.len() < RESOLVE_RECORD_BYTES {
        return Err(ErrorKind::InvalidInput.into());
    }
    let max_records = out.len() / RESOLVE_RECORD_BYTES;
    let mut written = 0usize;
    for addr in addrs.iter().take(max_records) {
        let slot = &mut out[written..written + RESOLVE_RECORD_BYTES];
        slot.fill(0);
        match addr {
            SocketAddr::V4(v4) => {
                slot[0] = 4;
                slot[2..4].copy_from_slice(&v4.port().to_be_bytes());
                slot[20..24].copy_from_slice(&v4.ip().octets());
            }
            SocketAddr::V6(v6) => {
                slot[0] = 6;
                slot[2..4].copy_from_slice(&v6.port().to_be_bytes());
                slot[4..8].copy_from_slice(&v6.scope_id().to_be_bytes());
                slot[8..24].copy_from_slice(&v6.ip().octets());
            }
        }
        written += RESOLVE_RECORD_BYTES;
    }
    Ok(written)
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
        self.faults.insert(address_with_sim(buf, true)?);
        Ok(0)
    }
    pub fn scope_id(&self, buf: &[u8], sim: bool) -> io::Result<i64> {
        let zone = std::str::from_utf8(buf).map_err(|_| ErrorKind::InvalidInput)?;
        resolve_zone_id(zone, sim).map(i64::from)
    }
    pub fn sim_dns(&mut self, host: &str, buf: &[u8], mode: i64, sim: bool) -> io::Result<i64> {
        if !sim {
            return Err(ErrorKind::Unsupported.into());
        }
        if host.is_empty() || host.contains('\0') {
            return Err(ErrorKind::InvalidInput.into());
        }
        match mode {
            0 => {
                let text = std::str::from_utf8(buf).map_err(|_| ErrorKind::InvalidInput)?;
                let (ip, _) = parse_ip_with_zone(text, true)?;
                self.dns_timeouts.remove(host);
                self.dns_sim.insert(host.to_owned(), vec![ip]);
                Ok(0)
            }
            1 => {
                let text = std::str::from_utf8(buf).map_err(|_| ErrorKind::InvalidInput)?;
                let (ip, _) = parse_ip_with_zone(text, true)?;
                self.dns_timeouts.remove(host);
                self.dns_sim.entry(host.to_owned()).or_default().push(ip);
                Ok(0)
            }
            2 => {
                self.dns_timeouts.remove(host);
                self.dns_sim.insert(host.to_owned(), Vec::new());
                Ok(0)
            }
            3 => {
                self.dns_timeouts.insert(host.to_owned());
                Ok(0)
            }
            _ => Err(ErrorKind::InvalidInput.into()),
        }
    }
    pub fn resolve_sim(
        &mut self,
        host: &str,
        port: u16,
        timed_out: bool,
        out: &mut [u8],
    ) -> io::Result<usize> {
        if host.is_empty() || host.contains('\0') {
            return Err(ErrorKind::InvalidInput.into());
        }
        if self.dns_timeouts.contains(host) {
            if timed_out {
                self.dns_timeouts.remove(host);
                return Err(ErrorKind::TimedOut.into());
            }
            return Err(ErrorKind::WouldBlock.into());
        }
        if let Ok((ip, scope)) = parse_ip_with_zone(host, true) {
            let sa = match ip {
                IpAddr::V4(v4) => SocketAddr::from((v4, port)),
                IpAddr::V6(v6) => SocketAddr::V6(SocketAddrV6::new(v6, port, 0, scope)),
            };
            return encode_socket_addrs(&[sa], out);
        }
        let ips: Vec<IpAddr> = if let Some(list) = self.dns_sim.get(host) {
            list.clone()
        } else if host.eq_ignore_ascii_case("localhost") {
            vec![
                IpAddr::V6(Ipv6Addr::LOCALHOST),
                IpAddr::V4(std::net::Ipv4Addr::LOCALHOST),
            ]
        } else {
            return Err(ErrorKind::AddrNotAvailable.into());
        };
        if ips.is_empty() {
            return Err(ErrorKind::AddrNotAvailable.into());
        }
        let addrs: Vec<SocketAddr> = ips
            .into_iter()
            .map(|ip| SocketAddr::new(ip, port))
            .collect();
        encode_socket_addrs(&addrs, out)
    }
    #[cfg(not(target_family = "wasm"))]
    pub(crate) fn parse_numeric_host(
        host: &str,
        port: u16,
        out: &mut [u8],
    ) -> Option<io::Result<usize>> {
        if host.is_empty() || host.contains('\0') {
            return Some(Err(ErrorKind::InvalidInput.into()));
        }
        if let Ok((ip, scope)) = parse_ip_with_zone(host, false) {
            let sa = match ip {
                IpAddr::V4(v4) => SocketAddr::from((v4, port)),
                IpAddr::V6(v6) => SocketAddr::V6(SocketAddrV6::new(v6, port, 0, scope)),
            };
            return Some(encode_socket_addrs(&[sa], out));
        }
        None
    }

    #[cfg(not(target_family = "wasm"))]
    pub(crate) fn finish_resolved_addrs(
        resolved: io::Result<Vec<SocketAddr>>,
        out: &mut [u8],
    ) -> io::Result<usize> {
        let resolved = match resolved {
            Ok(list) => list,
            Err(e) => {
                return Err(if e.kind() == ErrorKind::Other {
                    ErrorKind::AddrNotAvailable.into()
                } else {
                    e
                });
            }
        };
        let mut deduped = Vec::new();
        for addr in resolved {
            if !deduped.contains(&addr) {
                deduped.push(addr);
            }
        }
        if deduped.is_empty() {
            return Err(ErrorKind::AddrNotAvailable.into());
        }
        encode_socket_addrs(&deduped, out)
    }

    #[cfg(not(target_family = "wasm"))]
    pub fn resolve_host(
        &self,
        host: &str,
        port: u16,
        deadline: Instant,
        out: &mut [u8],
    ) -> io::Result<usize> {
        if let Some(res) = Self::parse_numeric_host(host, port, out) {
            return res;
        }
        let host_owned = host.to_owned();
        let remaining = deadline.saturating_duration_since(Instant::now());
        let (tx, rx) = std::sync::mpsc::channel();
        let lookup = std::thread::Builder::new().spawn(move || {
            let res = (host_owned.as_str(), port)
                .to_socket_addrs()
                .map(|it| it.collect::<Vec<_>>());
            let _ = tx.send(res);
        })?;
        let wait_dur = if remaining.is_zero() {
            Duration::from_millis(1)
        } else {
            remaining
        };
        let result = rx.recv_timeout(wait_dur);
        // A platform resolver call cannot be interrupted once started. Never
        // block past a timeout, but join every completed lookup before return.
        if !matches!(result, Err(std::sync::mpsc::RecvTimeoutError::Timeout)) {
            lookup.join().map_err(|_| ErrorKind::AddrNotAvailable)?;
        }
        let resolved = match result {
            Ok(res) => res,
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                return Err(ErrorKind::TimedOut.into());
            }
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                return Err(ErrorKind::AddrNotAvailable.into());
            }
        };
        Self::finish_resolved_addrs(resolved, out)
    }
    pub fn bind(
        &mut self,
        op: Op,
        buf: &[u8],
        flags: i64,
        sim: bool,
        owner: usize,
        id: i64,
    ) -> io::Result<i64> {
        let addr = address_with_sim(buf, sim)?;
        let (only_v6, reuse_addr) = decode_bind_opts(addr, flags)?;
        #[cfg(target_family = "wasm")]
        let _ = reuse_addr;
        self.fault(addr)?;
        let is_tcp = matches!(op, Op::NetListen | Op::NetListenOpts);
        let is_udp = matches!(op, Op::NetUdpBind | Op::NetUdpBindOpts);
        let socket = match (is_tcp, is_udp, sim) {
            (true, false, true) => {
                let v6_only = only_v6.unwrap_or(true);
                Socket::VListen {
                    addr: self.local(addr, v6_only, false, false)?,
                    only_v6: v6_only,
                    queue: VecDeque::new(),
                }
            }
            #[cfg(not(target_family = "wasm"))]
            (true, false, false) => {
                if flags == 0 {
                    Socket::Listener(TcpListener::bind(addr)?)
                } else {
                    Socket::Listener(bind_host_tcp(addr, only_v6, reuse_addr)?)
                }
            }
            (false, true, true) => {
                let v6_only = only_v6.unwrap_or(true);
                Socket::VUdp {
                    reuse: reuse_addr.unwrap_or(false),
                    multicast: Default::default(),
                    addr: self.local(addr, v6_only, true, reuse_addr.unwrap_or(false))?,
                    only_v6: v6_only,
                    queue: VecDeque::new(),
                }
            }
            #[cfg(not(target_family = "wasm"))]
            (false, true, false) => {
                if flags == 0 {
                    Socket::Udp(UdpSocket::bind(addr)?)
                } else {
                    Socket::Udp(bind_host_udp(addr, only_v6, reuse_addr)?)
                }
            }
            #[cfg(target_family = "wasm")]
            (_, _, false) => return Err(ErrorKind::Unsupported.into()),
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
            // A deadline or another socket may wake the scheduler while
            // Winsock is still retrying. A peer address and no pending error
            // alone do not establish that this connect finished.
            #[cfg(windows)]
            if !self.selector.as_ref().is_some_and(|s| s.delivered(id)) {
                return Err(ErrorKind::WouldBlock.into());
            }
            let Socket::Stream(stream) = &self.entry(id)?.socket else {
                return Err(ErrorKind::InvalidInput.into());
            };
            return check_connected(stream).map(|()| id);
        }
        let addr = address_with_sim(buf, sim)?;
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
            #[cfg(unix)]
            Socket::UnixListener(l) => Socket::UnixStream(l.socket.accept()?.0),
            Socket::VListen { queue: q, .. } | Socket::VUnixListen { queue: q, .. } => {
                Socket::VStream(q.pop_front().ok_or(ErrorKind::WouldBlock)?)
            }
            _ => return Err(ErrorKind::InvalidInput.into()),
        };
        Ok(self.insert(id, owner, socket))
    }
    pub fn shutdown(&mut self, id: i64, mode: i64) -> io::Result<i64> {
        let how = match mode {
            0 => Shutdown::Read,
            1 => Shutdown::Write,
            2 => Shutdown::Both,
            _ => return Err(ErrorKind::InvalidInput.into()),
        };
        match &self.entry(id)?.socket {
            #[cfg(not(target_family = "wasm"))]
            Socket::Stream(s) => s.shutdown(how)?,
            #[cfg(unix)]
            Socket::UnixStream(s) => s.shutdown(how)?,
            Socket::VStream(s) => s.shutdown(how),
            _ => return Err(ErrorKind::InvalidInput.into()),
        }
        Ok(0)
    }
    pub fn set_nodelay(&mut self, id: i64, enabled: i64) -> io::Result<i64> {
        let on = match enabled {
            0 => false,
            1 => true,
            _ => return Err(ErrorKind::InvalidInput.into()),
        };
        match &mut self.entry(id)?.socket {
            #[cfg(not(target_family = "wasm"))]
            Socket::Stream(s) => s.set_nodelay(on)?,
            #[cfg(not(target_family = "wasm"))]
            Socket::Tls(t) => match t.stream() {
                Some(s) => s?.set_nodelay(on)?,
                None => return Err(ErrorKind::InvalidInput.into()),
            },
            Socket::VStream(s) => s.set_nodelay(on),
            _ => return Err(ErrorKind::InvalidInput.into()),
        }
        Ok(0)
    }
    pub fn target(&mut self, id: i64, buf: &[u8], sim: bool) -> io::Result<i64> {
        let addr = address_with_sim(buf, sim)?;
        let e = self.entry(id)?;
        match e.socket {
            Socket::VUdp { .. } => {}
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
            #[cfg(unix)]
            (Socket::UnixStream(s), Op::NetSend) => s.write(buf),
            (Socket::VStream(s), Op::NetSend) => s.send(buf),
            #[cfg(not(target_family = "wasm"))]
            (Socket::Udp(s), Op::NetSendTo) => {
                s.send_to(buf, e.target.ok_or(ErrorKind::AddrNotAvailable)?)
            }
            (
                Socket::VUdp {
                    addr: a, multicast, ..
                },
                Op::NetSendTo,
            ) => {
                let (src, dst) = (*a, e.target.ok_or(ErrorKind::AddrNotAvailable)?);
                let loopback = multicast.loopback(dst.ip());
                let src = if dst.ip().is_multicast() {
                    multicast.outbound(src, dst)?
                } else {
                    src
                };
                self.fault(dst)?;
                self.datagram(src, dst, loopback, buf)
            }
            _ => Err(ErrorKind::InvalidInput.into()),
        }
    }
    pub fn recv(&mut self, op: Op, id: i64, buf: &mut [u8]) -> io::Result<usize> {
        let e = self.entry(id)?;
        match (&mut e.socket, op) {
            #[cfg(not(target_family = "wasm"))]
            (Socket::Stream(s), Op::NetRecv) => s.read(buf),
            #[cfg(unix)]
            (Socket::UnixStream(s), Op::NetRecv) => s.read(buf),
            (Socket::VStream(s), Op::NetRecv) => s.recv(buf),
            #[cfg(not(target_family = "wasm"))]
            (Socket::Stream(s), Op::NetPeek) => s.peek(buf),
            (Socket::VStream(s), Op::NetPeek) => s.peek(buf),
            #[cfg(not(target_family = "wasm"))]
            (Socket::Udp(s), Op::NetRecvFrom) => {
                let (n, addr) = s.recv_from(buf)?;
                e.peer = Some(addr);
                Ok(n)
            }
            (Socket::VUdp { queue: q, .. }, Op::NetRecvFrom) => {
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
            match &e.socket {
                #[cfg(not(target_family = "wasm"))]
                Socket::Stream(s) => s.peer_addr()?,
                #[cfg(not(target_family = "wasm"))]
                Socket::Tls(t) => match t.stream() {
                    Some(s) => s?.peer_addr()?,
                    None => return Err(ErrorKind::InvalidInput.into()),
                },
                Socket::VStream(s) => s.peer_addr()?,
                Socket::VUdp { .. } => e.peer.ok_or(ErrorKind::NotConnected)?,
                #[cfg(not(target_family = "wasm"))]
                Socket::Udp(_) => e.peer.ok_or(ErrorKind::NotConnected)?,
                _ => return Err(ErrorKind::InvalidInput.into()),
            }
        } else {
            match &e.socket {
                #[cfg(not(target_family = "wasm"))]
                Socket::Listener(l) => l.local_addr()?,
                #[cfg(not(target_family = "wasm"))]
                Socket::Stream(s) => s.local_addr()?,
                #[cfg(not(target_family = "wasm"))]
                Socket::Tls(t) => match (t.listener(), t.stream()) {
                    (Some(l), _) => l.local_addr()?,
                    (None, Some(s)) => s?.local_addr()?,
                    (None, None) => return Err(ErrorKind::InvalidInput.into()),
                },
                #[cfg(not(target_family = "wasm"))]
                Socket::Udp(s) => s.local_addr()?,
                Socket::VListen { addr: a, .. } | Socket::VUdp { addr: a, .. } => *a,
                Socket::VStream(s) => s.local_addr()?,
                _ => return Err(ErrorKind::InvalidInput.into()),
            }
        };
        let text = addr.to_string();
        buf.get_mut(..text.len())
            .ok_or(ErrorKind::InvalidInput)?
            .copy_from_slice(text.as_bytes());
        Ok(text.len())
    }
    pub(super) fn read_vectors(
        &mut self,
        id: i64,
        views: &mut [io::IoSliceMut<'_>],
    ) -> io::Result<usize> {
        match &mut self.entry(id)?.socket {
            #[cfg(not(target_family = "wasm"))]
            Socket::Stream(s) => s.read_vectored(views),
            #[cfg(unix)]
            Socket::UnixStream(s) => s.read_vectored(views),
            Socket::VStream(s) => crate::standard_io::vectored::transfer(
                views.iter_mut().map(|b| (b.len(), s.recv(b))),
            ),
            _ => Err(ErrorKind::InvalidInput.into()),
        }
    }

    pub(super) fn write_vectors(
        &mut self,
        id: i64,
        views: &[io::IoSlice<'_>],
    ) -> io::Result<usize> {
        match &mut self.entry(id)?.socket {
            #[cfg(not(target_family = "wasm"))]
            Socket::Stream(s) => s.write_vectored(views),
            #[cfg(unix)]
            Socket::UnixStream(s) => s.write_vectored(views),
            Socket::VStream(s) => {
                crate::standard_io::vectored::transfer(views.iter().map(|b| (b.len(), s.send(b))))
            }
            _ => Err(ErrorKind::InvalidInput.into()),
        }
    }

    #[cfg(unix)]
    fn register(&self, poll: &Reactor, id: i64, interest: Interest) -> io::Result<()> {
        let fd = match &self.entries.get(&id).ok_or(ErrorKind::NotFound)?.socket {
            Socket::Listener(s) => s.as_raw_fd(),
            Socket::Stream(s) => s.as_raw_fd(),
            #[cfg(unix)]
            Socket::UnixStream(s) => s.as_raw_fd(),
            #[cfg(unix)]
            Socket::UnixListener(s) => s.socket.as_raw_fd(),
            Socket::Udp(s) => s.as_raw_fd(),
            Socket::Tls(t) => match (t.listener(), t.stream()) {
                (Some(l), _) => l.as_raw_fd(),
                (None, Some(s)) => s?.as_raw_fd(),
                (None, None) => return Err(ErrorKind::InvalidInput.into()),
            },
            _ => return Err(ErrorKind::InvalidInput.into()),
        };
        poll.register(&mut SourceFd(&fd), id as usize, interest)
    }
    #[cfg(not(target_family = "wasm"))]
    fn tls_wants_write(&self, id: i64) -> bool {
        matches!(self.entries.get(&id).map(|e| &e.socket), Some(Socket::Tls(t)) if t.wants_write())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::services::Services;

    #[cfg(windows)]
    #[test]
    fn consecutive_polls_keep_the_original_socket_usable() {
        let mut net = Network::default();
        let listener = TcpListener::bind("127.0.0.1:0".parse().unwrap()).unwrap();
        let addr = listener.local_addr().unwrap();
        net.entries.insert(
            7,
            Entry {
                owner: 0,
                socket: Socket::Listener(listener),
                target: None,
                peer: None,
            },
        );
        for id in 8..10 {
            let _client = std::net::TcpStream::connect(addr).unwrap();
            let mut ready = Vec::new();
            net.wait(
                &[(7, false)],
                Some(Instant::now() + Duration::from_secs(5)),
                Some(&mut ready),
                &[],
            )
            .unwrap();
            assert!(ready.contains(&7));
            assert_eq!(net.accept(7, 0, id).unwrap(), id);
        }
    }

    #[test]
    fn ipv6_zone_ids_parse_numeric_and_native_interface() {
        let numeric = address_with_sim(b"[fe80::1%3]:8080", true).unwrap();
        let SocketAddr::V6(v6) = numeric else {
            panic!("expected V6");
        };
        assert_eq!(v6.port(), 8080);
        assert_eq!(v6.scope_id(), 3);
        assert!(address_with_sim(b"[fe80::1%]:8080", true).is_err());
        assert!(address_with_sim(b"[fe80::1%lo]:8080", true).is_err());
        #[cfg(target_os = "linux")]
        {
            let lo = address_with_sim(b"[fe80::1%lo]:8080", false).unwrap();
            let SocketAddr::V6(v6_lo) = lo else {
                panic!("expected V6");
            };
            assert!(v6_lo.scope_id() > 0);
        }
    }

    #[test]
    fn virtual_dual_stack_endpoints_half_close_peek_and_sim_dns() {
        let mut s = Services::seeded(110);

        // IPV6_V6ONLY = true rejects IPv4 clients and allows IPv4 listener on same port.
        let l_only = s.input(Op::NetListenOpts, b"[::]:4301", NET_OPT_V6ONLY_TRUE, 10);
        assert!(l_only > 0);
        assert!(s.input(Op::NetConnect, b"127.0.0.1:4301", 0, 10) < 0);
        let l_v4 = s.input(Op::NetListen, b"127.0.0.1:4301", 0, 10);
        assert!(l_v4 > 0);
        assert_eq!(s.close(l_v4), 0);
        assert_eq!(s.close(l_only), 0);

        // IPV6_V6ONLY = false accepts IPv4 clients and reports mapped IPv6 server endpoints.
        let l_dual = s.input(
            Op::NetListenOpts,
            b"[::]:4302",
            NET_OPT_V6ONLY_FALSE | NET_OPT_REUSE_ADDR_TRUE,
            10,
        );
        assert!(l_dual > 0);
        assert!(s.input(Op::NetListen, b"127.0.0.1:4302", 0, 10) < 0);
        let c = s.input(Op::NetConnect, b"127.0.0.1:4302", 0, 10);
        assert!(c > 0);
        let srv = s.input(Op::NetAccept, b"", l_dual, 10);
        assert!(srv > 0);

        let mut addr_buf = [0u8; 64];
        let n_local = s.output(Op::NetLocal, &mut addr_buf, c) as usize;
        assert!(
            std::str::from_utf8(&addr_buf[..n_local])
                .unwrap()
                .starts_with("127.0.0.1:")
        );
        let n_peer = s.output(Op::NetPeer, &mut addr_buf, c) as usize;
        assert_eq!(
            std::str::from_utf8(&addr_buf[..n_peer]).unwrap(),
            "127.0.0.1:4302"
        );
        let n_srv_peer = s.output(Op::NetPeer, &mut addr_buf, srv) as usize;
        assert!(
            std::str::from_utf8(&addr_buf[..n_srv_peer])
                .unwrap()
                .starts_with("[::ffff:127.0.0.1]:")
        );

        // set_nodelay, peek without draining, then recv + shutdown(Write) half-close.
        assert_eq!(s.input(Op::NetSetNodelay, &1i64.to_le_bytes(), c, 0), 0);
        assert_eq!(s.input(Op::NetSend, b"hello world", c, 0), 11);
        let mut peek_buf = [0u8; 5];
        assert_eq!(s.output(Op::NetPeek, &mut peek_buf, srv), 5);
        assert_eq!(&peek_buf, b"hello");
        let mut recv_buf = [0u8; 11];
        assert_eq!(s.output(Op::NetRecv, &mut recv_buf, srv), 11);
        assert_eq!(&recv_buf, b"hello world");

        // Half-close write on client -> server reads EOF (0), server can still write back!
        assert_eq!(s.input(Op::NetShutdown, &1i64.to_le_bytes(), c, 0), 0);
        assert_eq!(s.output(Op::NetRecv, &mut peek_buf, srv), 0);
        assert_eq!(s.input(Op::NetSend, b"bye", srv, 0), 3);
        let mut reply = [0u8; 3];
        assert_eq!(s.output(Op::NetRecv, &mut reply, c), 3);
        assert_eq!(&reply, b"bye");

        assert_eq!(s.close(c), 0);
        assert_eq!(s.close(srv), 0);
        assert_eq!(s.close(l_dual), 0);

        // Simulated DNS: default localhost -> [::1, 127.0.0.1], custom set/add/clear/timeout.
        let mut dns_buf = [0u8; 96];
        assert_eq!(s.input(Op::NetResolveHost, b"localhost", 443, 0), 0);
        let n_dns = s.output(Op::NetResolve, &mut dns_buf, 0) as usize;
        assert_eq!(n_dns, 48);
        assert_eq!(dns_buf[0], 6);
        assert_eq!(u16::from_be_bytes([dns_buf[2], dns_buf[3]]), 443);
        assert_eq!(dns_buf[24], 4);

        assert_eq!(s.input(Op::NetResolveHost, b"svc.local", 0, 0), 0);
        assert_eq!(s.input(Op::NetSimDns, b"2001:db8::7", 0, 0), 0);
        assert_eq!(s.input(Op::NetResolveHost, b"svc.local", 0, 0), 0);
        assert_eq!(s.input(Op::NetSimDns, b"10.0.0.7", 1, 0), 0);
        assert_eq!(s.input(Op::NetResolveHost, b"svc.local", 8080, 0), 0);
        assert_eq!(s.output(Op::NetResolve, &mut dns_buf, 0), 48);

        assert_eq!(s.input(Op::NetResolveHost, b"svc.local", 0, 0), 0);
        assert_eq!(s.input(Op::NetSimDns, b"", 3, 0), 0);
        assert_eq!(s.input(Op::NetTimeout, b"", 25, 0), 0);
        assert_eq!(s.input(Op::NetResolveHost, b"svc.local", 8080, 0), 0);
        assert_eq!(s.output(Op::NetResolve, &mut dns_buf, 0), -3);
        assert_eq!(s.millis(), 25);

        assert_eq!(s.input(Op::NetResolveHost, b"svc.local", 0, 0), 0);
        assert_eq!(s.input(Op::NetSimDns, b"", 2, 0), 0);
        assert_eq!(s.input(Op::NetResolveHost, b"svc.local", 8080, 0), 0);
        assert!(s.output(Op::NetResolve, &mut dns_buf, 0) < 0);
    }
}
