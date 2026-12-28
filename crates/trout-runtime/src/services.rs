//! Per-process clock, entropy, socket operations and ordered simulator trace.
use crate::{
    SimRng,
    network::Network,
    scheduler::{Scope, Wait},
    standard_io::Op,
};
use std::{io, time::Duration};

#[derive(Debug)]
enum Clock {
    Sim,
    #[cfg(not(all(target_family = "wasm", target_os = "unknown")))]
    Host(std::time::Instant),
    #[cfg(all(target_family = "wasm", target_os = "unknown"))]
    Unavailable,
}

#[derive(Debug)]
pub(crate) struct Services {
    clock: Clock,
    #[cfg(unix)]
    pub(super) signals: crate::signals::Signals,
    pub virtual_time: Duration,
    pub rng: SimRng,
    pub trace: Vec<String>,
    pub net: Network,
    pub next_id: i64,
    pub scope: Option<Scope>,
    pub(super) scope_parents: Vec<Scope>,
    pub(super) wait_ticket: u64,
    timeout: i64,
    resolve_target: Option<(String, u16)>,
    interface_snapshot: Option<Vec<u8>>,
}
impl Default for Services {
    fn default() -> Self {
        Self {
            #[cfg(not(all(target_family = "wasm", target_os = "unknown")))]
            clock: Clock::Host(std::time::Instant::now()),
            #[cfg(all(target_family = "wasm", target_os = "unknown"))]
            clock: Clock::Unavailable,
            ..Self::seeded(0)
        }
    }
}
impl Services {
    pub fn seeded(seed: u64) -> Self {
        Self {
            clock: Clock::Sim,
            #[cfg(unix)]
            signals: Default::default(),
            virtual_time: Duration::ZERO,
            rng: SimRng::seeded(seed),
            trace: Vec::new(),
            net: Network::default(),
            next_id: 0,
            scope: None,
            scope_parents: Vec::new(),
            wait_ticket: 0,
            timeout: 0,
            resolve_target: None,
            interface_snapshot: None,
        }
    }
    fn set_resolve_target(&mut self, host: String, port: u16) {
        if let Some(scope) = &mut self.scope {
            scope.set_resolve_target(host, port);
        } else {
            self.resolve_target = Some((host, port));
        }
    }
    fn current_resolve_target(&self) -> Option<(String, u16)> {
        if let Some(scope) = &self.scope {
            scope.resolve_target().cloned()
        } else {
            self.resolve_target.clone()
        }
    }
    fn take_resolve_target(&mut self) -> Option<(String, u16)> {
        if let Some(scope) = &mut self.scope {
            scope.take_resolve_target()
        } else {
            self.resolve_target.take()
        }
    }
    pub fn is_sim(&self) -> bool {
        matches!(self.clock, Clock::Sim)
    }
    pub fn signal(&mut self, id: i64, wait: bool) -> i64 {
        #[cfg(unix)]
        if !self.is_sim() {
            if let Err(e) = self.signals.listen(id) {
                return crate::standard_io::io_error_code(e.kind());
            }
            if !wait {
                return 0;
            }
            let pending = Wait {
                op: Op::SignalWait,
                id,
                deadline: Duration::MAX,
                pending_socket: None,
            };
            loop {
                let result = match self.signals.receive(id) {
                    Ok(()) => 0,
                    Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                        if self.suspend(pending) {
                            return crate::standard_io::IO_PENDING;
                        }
                        if let Err(e) = self.wait_for(&[pending]) {
                            return crate::standard_io::io_error_code(e.kind());
                        }
                        continue;
                    }
                    Err(e) => crate::standard_io::io_error_code(e.kind()),
                };
                self.ack();
                return result;
            }
        }
        #[cfg(not(unix))]
        let _ = (id, wait);
        crate::standard_io::io_error_code(io::ErrorKind::Unsupported)
    }
    pub fn tty_read(&mut self, buf: &mut [u8]) -> i64 {
        #[cfg(unix)]
        if !self.is_sim() {
            let pending = Wait {
                op: Op::TtyRead,
                id: 0,
                deadline: Duration::MAX,
                pending_socket: None,
            };
            loop {
                let result = match crate::tty::read_ready(buf) {
                    Ok(n) => i64::try_from(n).unwrap_or(-1),
                    Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                        if self.suspend(pending) {
                            return crate::standard_io::IO_PENDING;
                        }
                        if let Err(e) = self.wait_for(&[pending]) {
                            return crate::standard_io::io_error_code(e.kind());
                        }
                        continue;
                    }
                    Err(e) => crate::standard_io::io_error_code(e.kind()),
                };
                self.ack();
                return result;
            }
        }
        #[cfg(not(unix))]
        let _ = buf;
        crate::standard_io::io_error_code(io::ErrorKind::Unsupported)
    }
    pub fn record(&mut self, event: impl FnOnce() -> String) {
        if self.is_sim() {
            self.trace
                .push(format!("{} {}", self.virtual_time.as_millis(), event()));
        }
    }
    pub(super) fn monotonic(&self) -> Option<Duration> {
        match self.clock {
            Clock::Sim => Some(self.virtual_time),
            #[cfg(not(all(target_family = "wasm", target_os = "unknown")))]
            Clock::Host(start) => Some(start.elapsed()),
            #[cfg(all(target_family = "wasm", target_os = "unknown"))]
            Clock::Unavailable => None,
        }
    }
    pub fn millis(&self) -> i64 {
        self.monotonic()
            .map_or(-1, |v| i64::try_from(v.as_millis()).unwrap_or(i64::MAX))
    }
    pub fn clock_now(&mut self) -> i64 {
        let now = self.millis();
        self.record(|| format!("clock.now {now}"));
        now
    }
    pub fn clock_now_ns(&mut self) -> i64 {
        let ns = self
            .monotonic()
            .map_or(-1, |v| i64::try_from(v.as_nanos()).unwrap_or(i64::MAX));
        self.record(|| format!("clock.now_ns {ns}"));
        ns
    }
    // Write both components of one clock sample. Separate host reads could
    // otherwise straddle a second boundary.
    pub fn clock_snapshot(&mut self, realtime: bool, out: &mut [u8]) -> i64 {
        if out.len() != 12 {
            return crate::standard_io::io_error_code(io::ErrorKind::InvalidInput);
        }
        let stamp: Option<(i64, u32)> = if realtime && !self.is_sim() {
            #[cfg(all(target_family = "wasm", target_os = "unknown"))]
            {
                None
            }
            #[cfg(not(all(target_family = "wasm", target_os = "unknown")))]
            {
                unix_parts(std::time::SystemTime::now())
            }
        } else {
            self.monotonic()
                .and_then(|d| Some((d.as_secs().try_into().ok()?, d.subsec_nanos())))
        };
        let Some((secs, nanos)) = stamp else {
            return crate::standard_io::io_error_code(io::ErrorKind::Unsupported);
        };
        out[..8].copy_from_slice(&secs.to_le_bytes());
        out[8..].copy_from_slice(&nanos.to_le_bytes());
        self.record(|| {
            if realtime {
                format!("clock.realtime {secs} {nanos}")
            } else if nanos.is_multiple_of(1_000_000) {
                // Keep whole-millisecond now() traces compatible with existing replays.
                format!(
                    "clock.now {}",
                    i128::from(secs) * 1000 + i128::from(nanos / 1_000_000)
                )
            } else {
                format!("clock.instant {secs} {nanos}")
            }
        });
        12
    }
    pub fn sleep_for(&mut self, op: Op, millis: i64, submillis: i64) -> i64 {
        let Ok(ms) = u64::try_from(millis) else {
            return -1;
        };
        if !(0..1_000_000).contains(&submillis) || self.monotonic().is_none() {
            return -1;
        }
        let duration = Duration::from_millis(ms) + Duration::from_nanos(submillis as u64);
        self.drive_for(op, 0, duration, |this, wait| {
            if this.monotonic().is_some_and(|now| now >= wait.deadline) {
                Ok(0)
            } else {
                Err(io::ErrorKind::WouldBlock.into())
            }
        })
    }
    pub fn random(&mut self, buf: &mut [u8]) -> i64 {
        if self.is_sim() {
            for chunk in buf.chunks_mut(8) {
                chunk.copy_from_slice(&self.rng.next_u64().to_le_bytes()[..chunk.len()]);
            }
            self.record(|| {
                format!(
                    "rand.fill {} {}",
                    buf.len(),
                    trout_core::sha256_prefixed(buf)
                )
            });
        } else {
            #[cfg(target_family = "wasm")]
            return -1;
            #[cfg(not(target_family = "wasm"))]
            return self.secure_random(buf);
        }
        buf.len() as i64
    }
    pub fn secure_random(&self, buf: &mut [u8]) -> i64 {
        #[cfg(any(not(target_family = "wasm"), target_os = "wasi"))]
        if !self.is_sim() && getrandom::fill(buf).is_ok() {
            return buf.len() as i64;
        }
        // A failing host RNG may have partially filled the destination.
        buf.fill(0);
        -1
    }
    pub fn new_id(&mut self) -> Option<i64> {
        self.next_id = self.next_id.checked_add(1)?;
        Some(self.next_id)
    }
    pub fn close(&mut self, id: i64) -> i64 {
        let ok = self.net.close(id);
        if ok && let Some(scope) = &mut self.scope {
            scope.released(id);
        }
        self.record(|| format!("net.close {id} {ok}"));
        if ok { 0 } else { -1 }
    }
    fn operation_timeout(&self, op: Op) -> i64 {
        if op.can_suspend() {
            self.scope.as_ref().map_or(self.timeout, Scope::timeout)
        } else {
            0
        }
    }
    pub fn input(&mut self, op: Op, buf: &[u8], arg: i64, owner: usize) -> i64 {
        if op.is_tls() && (self.is_sim() || cfg!(target_family = "wasm")) {
            return -4;
        }
        if op == Op::NetTimeout {
            if arg < 0 {
                return -1;
            }
            if let Some(scope) = &mut self.scope {
                scope.set_timeout(arg);
            } else {
                self.timeout = arg;
            }
            return 0;
        }
        if op == Op::NetResolveHost {
            let Ok(host) = std::str::from_utf8(buf) else {
                return crate::standard_io::io_error_code(io::ErrorKind::InvalidInput);
            };
            let Ok(port) = u16::try_from(arg) else {
                return crate::standard_io::io_error_code(io::ErrorKind::InvalidInput);
            };
            self.set_resolve_target(host.to_owned(), port);
            return 0;
        }
        if op == Op::NetClose {
            return self.close(arg);
        }
        let result = self.drive(op, arg, self.operation_timeout(op), |s, w| {
            s.try_input(op, buf, arg, owner, w)
        });
        if result >= 0
            && matches!(
                op,
                Op::NetListen
                    | Op::NetListenOpts
                    | Op::NetUnixListen
                    | Op::NetUnixConnect
                    | Op::NetUdpBind
                    | Op::NetUdpBindOpts
                    | Op::NetConnect
                    | Op::NetAccept
                    | Op::TlsSystem
                    | Op::TlsRoot
                    | Op::TlsMutualRoot
                    | Op::TlsMutualRootFile
                    | Op::TlsPrepareListener
                    | Op::TlsAccept
            )
            && let Some(scope) = &mut self.scope
        {
            scope.acquired(result);
        }
        if result != crate::standard_io::IO_PENDING {
            self.record(|| {
                format!(
                    "net.input {op:?} {arg} {}",
                    trout_core::sha256_prefixed(buf)
                )
            });
        }
        result
    }
    fn try_input(
        &mut self,
        op: Op,
        buf: &[u8],
        arg: i64,
        owner: usize,
        w: &mut Wait,
    ) -> io::Result<i64> {
        let sim = self.is_sim();
        match op {
            #[cfg(not(target_family = "wasm"))]
            Op::TlsSystem
            | Op::TlsRoot
            | Op::TlsMutualRoot
            | Op::TlsMutualRootFile
            | Op::TlsPrepareListener => {
                let id = self.new_id().ok_or(io::ErrorKind::OutOfMemory)?;
                self.net.tls_config(op, buf, arg, owner, id)
            }
            #[cfg(not(target_family = "wasm"))]
            Op::TlsAccept => {
                let deadline = self.host_deadline(w)?;
                let id = match w.pending_socket {
                    Some(id) => id,
                    None => {
                        let id = self
                            .next_id
                            .checked_add(1)
                            .ok_or(io::ErrorKind::OutOfMemory)?;
                        self.net.tls_accept(arg, owner, id)?;
                        self.next_id = id;
                        w.pending_socket = Some(id);
                        id
                    }
                };
                self.net.tls_handshake(id, deadline)
            }
            #[cfg(not(target_family = "wasm"))]
            op if op.is_tls() => self.net.tls_input(op, buf, arg, self.host_deadline(w)?),
            Op::NetListen | Op::NetUdpBind => {
                let id = self.new_id().ok_or(io::ErrorKind::OutOfMemory)?;
                self.net.bind(op, buf, 0, sim, owner, id)
            }
            Op::NetListenOpts | Op::NetUdpBindOpts => {
                let id = self.new_id().ok_or(io::ErrorKind::OutOfMemory)?;
                self.net.bind(op, buf, arg, sim, owner, id)
            }
            Op::NetUnixListen => {
                let id = self.new_id().ok_or(io::ErrorKind::OutOfMemory)?;
                self.net.unix_listen(buf, sim, owner, id)
            }
            Op::NetInterfacesSize => {
                self.interface_snapshot = None;
                let snapshot = Network::interfaces(sim)?;
                let size = snapshot.len() as i64;
                self.interface_snapshot = Some(snapshot);
                Ok(size)
            }
            op if (Op::NetJoinV4 as i64..=Op::NetMulticastIfV6 as i64).contains(&(op as i64)) => {
                self.net.multicast(op, arg, buf, sim)
            }
            Op::NetConnect | Op::NetUnixConnect => {
                let id = match w.pending_socket {
                    Some(id) => id,
                    None => self.new_id().ok_or(io::ErrorKind::OutOfMemory)?,
                };
                if op == Op::NetUnixConnect {
                    self.net
                        .unix_connect(buf, sim, owner, id, &mut w.pending_socket)
                } else {
                    self.net.connect(buf, sim, owner, id, &mut w.pending_socket)
                }
            }
            Op::NetAccept => {
                let id = self
                    .next_id
                    .checked_add(1)
                    .ok_or(io::ErrorKind::OutOfMemory)?;
                let accepted = self.net.accept(arg, owner, id)?;
                self.next_id = id;
                Ok(accepted)
            }
            Op::NetShutdown => {
                if buf.len() != 8 {
                    return Err(io::ErrorKind::InvalidInput.into());
                }
                let mode = i64::from_le_bytes(buf.try_into().unwrap());
                self.net.shutdown(arg, mode)
            }
            Op::NetSetNodelay => {
                if buf.len() != 8 {
                    return Err(io::ErrorKind::InvalidInput.into());
                }
                let enabled = i64::from_le_bytes(buf.try_into().unwrap());
                self.net.set_nodelay(arg, enabled)
            }
            Op::NetSend | Op::NetSendTo => self.net.send(op, arg, buf).map(|n| n as i64),
            Op::NetTarget => self.net.target(arg, buf, sim),
            Op::NetFault => self.net.inject(buf, sim),
            Op::NetSimDns => {
                let (host, _) = self
                    .take_resolve_target()
                    .ok_or(io::ErrorKind::InvalidInput)?;
                self.net.sim_dns(&host, buf, arg, sim)
            }
            Op::NetScopeId => self.net.scope_id(buf, sim),
            _ => Err(io::ErrorKind::InvalidInput.into()),
        }
    }
    pub fn output(&mut self, op: Op, buf: &mut [u8], arg: i64) -> i64 {
        if op.is_tls() && (self.is_sim() || cfg!(target_family = "wasm")) {
            return -4;
        }
        let result = self.drive(op, arg, self.operation_timeout(op), |s, wait| {
            let count = match op {
                #[cfg(not(target_family = "wasm"))]
                Op::TlsRecv => s.net.tls_receive(arg, buf, s.host_deadline(wait)?),
                #[cfg(not(target_family = "wasm"))]
                Op::TlsPeerIdentity => s.net.tls_peer_identity(arg, buf),
                Op::NetRecv | Op::NetPeek | Op::NetRecvFrom => s.net.recv(op, arg, buf),
                Op::NetLocal | Op::NetPeer => s.net.endpoint(arg, op == Op::NetPeer, buf),
                Op::NetInterfaces => {
                    let snapshot = s
                        .interface_snapshot
                        .take()
                        .ok_or(io::ErrorKind::InvalidInput)?;
                    let out = buf
                        .get_mut(..snapshot.len())
                        .ok_or(io::ErrorKind::OutOfMemory)?;
                    out.copy_from_slice(&snapshot);
                    Ok(out.len())
                }
                Op::NetResolve => {
                    let (host, port) = s
                        .current_resolve_target()
                        .ok_or(io::ErrorKind::InvalidInput)?;
                    if s.is_sim() {
                        s.net
                            .resolve_sim(&host, port, s.virtual_time >= wait.deadline, buf)
                    } else {
                        #[cfg(not(target_family = "wasm"))]
                        {
                            let deadline = s.host_deadline(wait)?;
                            s.net.resolve_host(&host, port, deadline, buf)
                        }
                        #[cfg(target_family = "wasm")]
                        {
                            let _ = (host, port, wait);
                            Err(io::ErrorKind::Unsupported.into())
                        }
                    }
                }
                _ => Err(io::ErrorKind::InvalidInput.into()),
            }?;
            Ok(count as i64)
        });
        if op == Op::NetResolve && result != crate::standard_io::IO_PENDING {
            let _ = self.take_resolve_target();
        }
        if result >= 0 {
            self.record(|| {
                format!(
                    "net.recv {arg} {result} {}",
                    trout_core::sha256_prefixed(&buf[..result as usize])
                )
            });
        }
        result
    }
    #[cfg(not(target_family = "wasm"))]
    fn host_deadline(&self, wait: &Wait) -> io::Result<std::time::Instant> {
        let Clock::Host(start) = self.clock else {
            return Err(io::ErrorKind::Unsupported.into());
        };
        start
            .checked_add(wait.deadline)
            .ok_or(io::ErrorKind::InvalidInput.into())
    }

    pub(crate) fn read_vectors(&mut self, id: i64, views: &mut [io::IoSliceMut<'_>]) -> i64 {
        self.drive(
            Op::NetReadv,
            id,
            self.operation_timeout(Op::NetRecv),
            |s, _| s.net.read_vectors(id, views).map(|n| n as i64),
        )
    }

    pub(crate) fn write_vectors(&mut self, id: i64, views: &[io::IoSlice<'_>]) -> i64 {
        self.drive(
            Op::NetWritev,
            id,
            self.operation_timeout(Op::NetSend),
            |s, _| s.net.write_vectors(id, views).map(|n| n as i64),
        )
    }

    fn drive(
        &mut self,
        op: Op,
        arg: i64,
        timeout: i64,
        attempt: impl FnMut(&mut Self, &mut Wait) -> io::Result<i64>,
    ) -> i64 {
        let Ok(ms) = u64::try_from(timeout) else {
            return -1;
        };
        self.drive_for(op, arg, Duration::from_millis(ms), attempt)
    }
    fn drive_for(
        &mut self,
        op: Op,
        arg: i64,
        timeout: Duration,
        mut attempt: impl FnMut(&mut Self, &mut Wait) -> io::Result<i64>,
    ) -> i64 {
        let previous = self.current_wait();
        let mut wait = previous.unwrap_or(Wait {
            deadline: Duration::ZERO,
            op,
            id: arg,
            pending_socket: None,
        });
        if previous.is_none() {
            // Freestanding service calls still get to report their own unsupported
            // status, even without a host monotonic clock.
            let deadline = self.monotonic().unwrap_or_default().checked_add(timeout);
            let Some(deadline) = deadline.filter(|t| t.as_millis() <= i64::MAX as u128) else {
                if let Some(id) = wait.abort_handle() {
                    self.close(id);
                }
                return -1;
            };
            wait.deadline = deadline;
        }
        let result = loop {
            match attempt(self, &mut wait) {
                Ok(n) => break n,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                    if self.monotonic().unwrap_or_default() >= wait.deadline {
                        break -3;
                    }
                    if self.suspend(wait) {
                        return crate::standard_io::IO_PENDING;
                    }
                    if self.wait_for(&[wait]).is_err() {
                        break -1;
                    }
                }
                #[cfg(not(target_family = "wasm"))]
                Err(e) if op.is_tls() => break crate::network::tls::error_status(op, &e),
                Err(e) => break crate::standard_io::io_error_code(e.kind()),
            }
        };
        if result < 0
            && let Some(id) = wait.abort_handle()
        {
            self.close(id);
        } else if result >= 0 && op == Op::TlsClose {
            self.close(arg);
        }
        if previous.is_some() {
            self.ack();
        }
        self.record(|| {
            let count = if op == Op::ClockSleepNs {
                timeout.as_nanos()
            } else {
                timeout.as_millis()
            };
            format!(
                "{} {arg} {count} {result}",
                if op == Op::ClockSleepNs {
                    "clock.sleep_ns".into()
                } else if op == Op::ClockSleep {
                    "clock.sleep".into()
                } else {
                    format!("net.{op:?}")
                }
            )
        });
        result
    }
}

#[cfg(not(all(target_family = "wasm", target_os = "unknown")))]
fn unix_parts(time: std::time::SystemTime) -> Option<(i64, u32)> {
    match time.duration_since(std::time::UNIX_EPOCH) {
        Ok(d) => Some((i64::try_from(d.as_secs()).ok()?, d.subsec_nanos())),
        Err(before) => {
            let d = before.duration();
            let fraction = d.subsec_nanos();
            // Floor toward negative infinity; nanos is always nonnegative.
            let secs = -i128::from(d.as_secs()) - i128::from(fraction != 0);
            Some((
                secs.try_into().ok()?,
                if fraction == 0 {
                    0
                } else {
                    1_000_000_000 - fraction
                },
            ))
        }
    }
}

#[cfg(all(test, not(target_family = "wasm")))]
mod clock_tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    #[test]
    fn realtime_normalizes_negative_seconds_and_uses_one_host_sample() {
        assert_eq!(unix_parts(UNIX_EPOCH), Some((0, 0)));
        assert_eq!(
            unix_parts(UNIX_EPOCH - Duration::from_secs(1)),
            Some((-1, 0))
        );
        assert_eq!(
            unix_parts(UNIX_EPOCH - Duration::from_nanos(1)),
            Some((-1, 999_999_999))
        );
        let mut clock = Services::default();
        let mut out = [0; 12];
        let before = SystemTime::now();
        assert_eq!(clock.clock_snapshot(true, &mut out), 12);
        let after = SystemTime::now();
        let secs = i64::from_le_bytes(out[..8].try_into().unwrap());
        let ns = u32::from_le_bytes(out[8..].try_into().unwrap());
        let read = UNIX_EPOCH + Duration::new(secs.try_into().unwrap(), ns);
        assert!((before..=after).contains(&read));
        assert!(clock.clock_snapshot(true, &mut []) < 0);
    }

    #[test]
    fn concurrent_timer_deadlines_keep_nanoseconds_and_legacy_millisecond_range() {
        use crate::standard_io::IO_PENDING;
        let mut s = Services::seeded(1);
        assert_eq!(s.schedule(Op::ScopeBegin, 2), 0);
        assert_eq!(s.sleep_for(Op::ClockSleep, 1, 0), IO_PENDING);
        assert_eq!(s.schedule(Op::ScopeTask, 1), 0);
        assert_eq!(s.sleep_for(Op::ClockSleepNs, 0, 999_999), IO_PENDING);
        assert_eq!(s.schedule(Op::ScopeWait, 0), 0);
        assert_eq!(s.clock_now_ns(), 999_999);
        assert_eq!(s.sleep_for(Op::ClockSleepNs, 0, 999_999), 0);
        assert_eq!(s.schedule(Op::ScopeTask, 0), 0);
        assert_eq!(s.sleep_for(Op::ClockSleep, 1, 0), IO_PENDING);
        assert_eq!(s.schedule(Op::ScopeWait, 0), 0);
        assert_eq!(s.sleep_for(Op::ClockSleep, 1, 0), 0);
        assert_eq!(s.schedule(Op::ScopeEnd, 0), 0);
        assert_eq!(s.clock_now_ns(), 1_000_000);
        assert_eq!(s.sleep_for(Op::ClockSleep, i64::MAX - 1, 0), 0);
        assert_eq!(s.millis(), i64::MAX);
        assert_eq!(s.sleep_for(Op::ClockSleep, 1, 0), -1);
        assert_eq!(s.clock_now_ns(), i64::MAX);
    }
}
