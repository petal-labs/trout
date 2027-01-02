//! Per-process clock, entropy, socket operations and ordered simulator trace.
use crate::{
    SimRng,
    scheduler::{Scope, Wait},
    standard_io::Op,
    telemetry::{ReactorWaitStats, SchedulerTelemetry, TelemetrySnapshot},
};
use std::{io, time::Duration};

/// Coalesced owner-thread wakeup sink armed before blocking on an OS reactor or condvar.
/// Reached through dynamic dispatch so programs without an executor link zero executor code.
#[cfg(not(target_family = "wasm"))]
pub(crate) trait WakeSink: Send + Sync + std::fmt::Debug {
    /// Arms `trigger` to fire on the next wakeup. Returns `true` if a completion/notification
    /// is already pending (so the caller must skip blocking and drain immediately).
    fn arm(&self, trigger: std::sync::Arc<dyn Fn() + Send + Sync>) -> bool;
    /// Disarms any previously installed reactor trigger.
    fn disarm(&self);
    /// Parks until a completion/notification arrives or `deadline` elapses.
    fn wait_until(&self, deadline: Option<std::time::Instant>);
    /// Returns `true` if completions are already queued.
    fn has_pending(&self) -> bool;
}

/// Bridges a `TaskGroupRuntime` (Core) to a `PersistentExecutor` (Thread) via dynamic dispatch,
/// preserving binary dead-stripping for single-threaded programs.
pub(crate) trait ExecBridge: Send + Sync + std::any::Any + std::fmt::Debug {
    fn has_live_jobs(&self) -> bool;
    fn has_completions(&self) -> bool;
    fn drain_completions(&self, out: &mut Vec<(i64, i64)>);
    fn cancel_and_wait_all(&self);
    #[cfg(not(target_family = "wasm"))]
    fn wake_sink(&self) -> std::sync::Arc<dyn WakeSink>;
    fn as_any(&self) -> &dyn std::any::Any;
}

/// The network's state, created by the first Net or Tls op. Core code (the scheduler, close
/// and pool release) reaches it only through this trait, so a program that never calls the
/// network links none of its code.
pub(crate) trait NetSlot: std::any::Any + std::fmt::Debug {
    /// Live sockets, for `FileTable::active`.
    fn active(&self) -> usize;
    /// The highest socket id owned by `[start, start + extent)`.
    fn last_owned(&self, start: usize, extent: usize) -> Option<i64>;
    fn close(&mut self, id: i64) -> bool;
    /// Transfers pool ownership of an active socket/TLS handle to `owner` (used for single-owner handoff).
    fn reown(&mut self, id: i64, owner: usize) -> bool;
    /// Whether a simulated wait on `id` can make progress. Unknown ids are ready.
    fn ready(&self, id: i64, write: bool) -> bool;
    /// Blocks until a socket in `sources` (id, wants write) or a signal descriptor in
    /// `signals` (token, fd) is ready, an armed `WakeSink` fires, or `end` passes. If `ready_out`
    /// is `Some`, appends ready socket/signal tokens reported by the OS reactor.
    #[cfg(not(target_family = "wasm"))]
    fn wait(
        &mut self,
        sources: &[(i64, bool)],
        #[cfg(unix)] signals: &[(usize, std::os::fd::RawFd)],
        end: Option<std::time::Instant>,
        ready_out: Option<&mut Vec<usize>>,
        wake_sinks: &[std::sync::Arc<dyn WakeSink>],
    ) -> io::Result<ReactorWaitStats>;
    fn as_any_mut(&mut self) -> &mut dyn std::any::Any;
}

/// How an operation's final error becomes its status code.
type Status = fn(Op, &io::Error) -> i64;

fn io_status(_: Op, e: &io::Error) -> i64 {
    if e.kind() == io::ErrorKind::ResourceBusy {
        return crate::standard_io::io_error_code(io::ErrorKind::OutOfMemory);
    }
    crate::standard_io::io_error_code(e.kind())
}

#[cfg(not(target_family = "wasm"))]
fn blocking_code_to_io_error(code: i64) -> io::Error {
    use crate::blocking::*;
    match code {
        BLOCKING_ERR_BUDGET => io::Error::new(io::ErrorKind::OutOfMemory, "blocking_budget"),
        BLOCKING_ERR_TIMED_OUT => io::Error::new(io::ErrorKind::TimedOut, "blocking_timed_out"),
        BLOCKING_ERR_UNSUPPORTED => {
            io::Error::new(io::ErrorKind::Unsupported, "blocking_unsupported")
        }
        BLOCKING_ERR_QUEUE_FULL => {
            io::Error::new(io::ErrorKind::ResourceBusy, "blocking_queue_full")
        }
        BLOCKING_ERR_CLOSED => io::Error::new(io::ErrorKind::BrokenPipe, "blocking_closed"),
        BLOCKING_ERR_SPAWN_FAILED => io::Error::other("blocking_spawn_failed"),
        _ => io::Error::new(io::ErrorKind::InvalidInput, "blocking_invalid"),
    }
}

#[cfg(not(target_family = "wasm"))]
fn blocking_io_status(_: Op, err: &io::Error) -> i64 {
    use crate::blocking::*;
    match err.kind() {
        io::ErrorKind::OutOfMemory => BLOCKING_ERR_BUDGET,
        io::ErrorKind::TimedOut => BLOCKING_ERR_TIMED_OUT,
        io::ErrorKind::Unsupported => BLOCKING_ERR_UNSUPPORTED,
        io::ErrorKind::ResourceBusy => BLOCKING_ERR_QUEUE_FULL,
        io::ErrorKind::BrokenPipe => BLOCKING_ERR_CLOSED,
        io::ErrorKind::Other if err.to_string() == "blocking_spawn_failed" => {
            BLOCKING_ERR_SPAWN_FAILED
        }
        _ => BLOCKING_ERR_INVALID,
    }
}

#[derive(Debug)]
enum Clock {
    Sim,
    #[cfg(not(all(target_family = "wasm", target_os = "unknown")))]
    Host(std::time::Instant),
    #[cfg(all(target_family = "wasm", target_os = "unknown"))]
    Unavailable,
}

/// Default cooperative work units per task poll turn.
pub const DEFAULT_COOP_BUDGET: i64 = 256;
/// Maximum cooperative work units per task poll turn.
pub const MAX_COOP_BUDGET: i64 = 1_048_576;
/// Default maximum consecutive runnable child polls before servicing reactor/producer.
pub const DEFAULT_MAX_CONSECUTIVE_POLLS: i64 = 64;
/// Maximum consecutive runnable child polls allowed by configuration.
pub const MAX_CONSECUTIVE_POLLS: i64 = 65_536;
/// Default reactor/timer non-blocking service cadence (in polls).
pub const DEFAULT_REACTOR_CADENCE: i64 = 64;
/// Maximum reactor/timer service cadence allowed by configuration.
pub const MAX_REACTOR_CADENCE: i64 = 65_536;

/// Validated cooperative execution budget and reactor service cadence configuration.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CoopConfig {
    pub task_budget: i64,
    pub max_consecutive_polls: i64,
    pub reactor_cadence: i64,
}

impl Default for CoopConfig {
    fn default() -> Self {
        Self {
            task_budget: DEFAULT_COOP_BUDGET,
            max_consecutive_polls: DEFAULT_MAX_CONSECUTIVE_POLLS,
            reactor_cadence: DEFAULT_REACTOR_CADENCE,
        }
    }
}

impl CoopConfig {
    /// Validates `1 <= task_budget <= MAX_COOP_BUDGET`,
    /// `1 <= max_consecutive_polls <= MAX_CONSECUTIVE_POLLS`, and
    /// `1 <= reactor_cadence <= MAX_REACTOR_CADENCE`.
    pub fn validate(
        task_budget: i64,
        max_consecutive_polls: i64,
        reactor_cadence: i64,
    ) -> Option<Self> {
        if !(1..=MAX_COOP_BUDGET).contains(&task_budget) {
            return None;
        }
        if !(1..=MAX_CONSECUTIVE_POLLS).contains(&max_consecutive_polls) {
            return None;
        }
        if !(1..=MAX_REACTOR_CADENCE).contains(&reactor_cadence) {
            return None;
        }
        Some(Self {
            task_budget,
            max_consecutive_polls,
            reactor_cadence,
        })
    }
}

/// Per-scheduler deterministic cooperative execution state (no wall clock in simulated decisions).
#[derive(Debug, Clone)]
pub(crate) struct CoopState {
    pub enabled: bool,
    pub config: CoopConfig,
    pub consecutive_polls: u64,
    pub polls_since_reactor: u64,
    /// Remaining budget inherited by nested `async scope`s (so nested scopes never grant fresh unlimited budgets).
    pub inherited_remaining: Option<i64>,
}

impl Default for CoopState {
    fn default() -> Self {
        Self {
            enabled: true,
            config: CoopConfig::default(),
            consecutive_polls: 0,
            polls_since_reactor: 0,
            inherited_remaining: None,
        }
    }
}

impl CoopState {
    #[cfg(not(target_family = "wasm"))]
    pub(crate) fn from_env() -> Self {
        let mut st = Self::default();
        if let Ok(raw) = std::env::var("TROUT_COOP_BUDGET") {
            let trimmed = raw.trim();
            if trimmed.eq_ignore_ascii_case("off") || trimmed == "0" {
                st.enabled = false;
            } else if let Ok(v) = trimmed.parse::<i64>()
                && (1..=MAX_COOP_BUDGET).contains(&v)
            {
                st.config.task_budget = v;
            }
        }
        st
    }

    #[inline]
    pub(crate) fn turn_budget(&self) -> i64 {
        if !self.enabled {
            return 0;
        }
        match self.inherited_remaining {
            Some(rem) if rem > 0 => rem.min(self.config.task_budget),
            _ => self.config.task_budget,
        }
    }
}

#[derive(Debug)]
pub(crate) struct Services {
    clock: Clock,
    #[cfg(unix)]
    pub(super) signals: crate::signals::Signals,
    pub virtual_time: Duration,
    pub rng: SimRng,
    pub trace: Vec<String>,
    pub net: Option<Box<dyn NetSlot>>,
    pub next_id: i64,
    pub scope: Option<Scope>,
    pub(super) scope_parents: Vec<Scope>,
    pub(super) wait_ticket: u64,
    timeout: i64,
    pub(crate) coop: CoopState,
    pub(crate) blocking_config: crate::blocking::BlockingConfig,
    pub(crate) blocking_enabled: bool,
    pub(crate) blocking: Option<crate::blocking::BlockingPool>,
    pub(crate) telemetry: SchedulerTelemetry,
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
            net: None,
            next_id: 0,
            scope: None,
            scope_parents: Vec::new(),
            wait_ticket: 0,
            timeout: 0,
            coop: CoopState::default(),
            blocking_config: crate::blocking::BlockingConfig::default(),
            blocking_enabled: true,
            blocking: None,
            telemetry: SchedulerTelemetry::disabled(),
        }
    }
    #[cfg(not(target_family = "wasm"))]
    pub(crate) fn from_env() -> Self {
        let (blocking_config, blocking_enabled) = crate::blocking::BlockingConfig::from_env();
        Self {
            coop: CoopState::from_env(),
            blocking_config,
            blocking_enabled,
            telemetry: SchedulerTelemetry::from_env(),
            ..Self::default()
        }
    }
    pub fn enable_telemetry(&mut self, enabled: bool) {
        self.telemetry.set_enabled(enabled);
    }
    pub fn telemetry_snapshot(&self) -> TelemetrySnapshot {
        let mut snap = self.telemetry.snapshot(self.is_sim(), self.monotonic());
        if let Some(pool) = self.blocking.as_ref() {
            snap.blocking_late_discards = snap.blocking_late_discards.max(pool.late_discards());
            snap.blocking_workers_peak = snap.blocking_workers_peak.max(pool.peak_workers() as u64);
            snap.blocking_outstanding_bytes_live = pool.outstanding_bytes() as u64;
            snap.blocking_outstanding_bytes_peak = snap
                .blocking_outstanding_bytes_peak
                .max(pool.peak_outstanding_bytes() as u64);
        }
        snap
    }
    pub(crate) fn blocking_pool(&mut self) -> &mut crate::blocking::BlockingPool {
        let cfg = self.blocking_config;
        self.blocking
            .get_or_insert_with(|| crate::blocking::BlockingPool::new(cfg))
    }
    pub(crate) fn cancel_blocking_job(&mut self, token: i64) {
        if let Some(pool) = self.blocking.as_mut() {
            let _ = pool.cancel(token, &mut self.telemetry);
        }
    }
    #[cfg(not(target_family = "wasm"))]
    pub(crate) fn blocking_wake_sink(&self) -> Option<std::sync::Arc<dyn WakeSink>> {
        self.blocking
            .as_ref()
            .filter(|b| b.has_pending_jobs())
            .map(crate::blocking::BlockingPool::wake_sink)
    }
    #[inline]
    pub(super) fn telemetry_now(&self) -> Option<Duration> {
        if self.telemetry.enabled {
            self.monotonic()
        } else {
            None
        }
    }
    fn set_resolve_target(&mut self, host: String, port: u16) {
        if let Some(scope) = &mut self.scope {
            scope.set_resolve_target(host, port);
        } else {
            self.network().resolve_target = Some((host, port));
        }
    }
    fn current_resolve_target(&mut self) -> Option<(String, u16)> {
        if let Some(scope) = &self.scope {
            scope.resolve_target().cloned()
        } else {
            self.network().resolve_target.clone()
        }
    }
    fn take_resolve_target(&mut self) -> Option<(String, u16)> {
        if let Some(scope) = &mut self.scope {
            scope.take_resolve_target()
        } else {
            self.network().resolve_target.take()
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
        self.drive_for(op, 0, duration, io_status, |_, _| {
            Err(io::ErrorKind::WouldBlock.into())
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
        let ok = self.net.as_mut().is_some_and(|net| net.close(id));
        if ok {
            self.telemetry.on_handles_released(1);
            if let Some(scope) = &mut self.scope {
                scope.released(id);
            }
        }
        self.record(|| format!("net.close {id} {ok}"));
        if ok { 0 } else { -1 }
    }
    fn net_active(&self) -> usize {
        self.net.as_ref().map_or(0, |net| net.active())
    }
    fn sync_net_handles(&mut self, before: usize) {
        if !self.telemetry.enabled {
            return;
        }
        let after = self.net_active();
        if after > before {
            for _ in 0..(after - before) {
                self.telemetry.on_handle_acquired();
            }
        } else if before > after {
            self.telemetry.on_handles_released((before - after) as u64);
        }
    }
    fn operation_timeout(&self, op: Op) -> i64 {
        if op.can_suspend() {
            self.scope.as_ref().map_or(self.timeout, Scope::timeout)
        } else {
            0
        }
    }
    /// Net or Tls input, for unit tests that drive the services directly.
    #[cfg(test)]
    pub fn input(&mut self, op: Op, buf: &[u8], arg: i64, owner: usize) -> i64 {
        if op.subsystem() == crate::standard_io::Subsystem::Tls {
            self.tls_input(op, buf, arg, owner)
        } else {
            self.net_input(op, buf, arg, owner)
        }
    }
    /// Net or Tls output, for unit tests that drive the services directly.
    #[cfg(test)]
    pub fn output(&mut self, op: Op, buf: &mut [u8], arg: i64) -> i64 {
        if op.subsystem() == crate::standard_io::Subsystem::Tls {
            self.tls_output(op, buf, arg)
        } else {
            self.net_output(op, buf, arg)
        }
    }
    /// A Net op. It never reaches TLS code.
    pub fn net_input(&mut self, op: Op, buf: &[u8], arg: i64, owner: usize) -> i64 {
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
        let before = self.net_active();
        let result = self.drive(op, arg, self.operation_timeout(op), io_status, |s, w| {
            s.try_net_input(op, buf, arg, owner, w)
        });
        self.sync_net_handles(before);
        self.input_done(op, buf, arg, result)
    }
    /// A Tls op. TLS runs over the network's sockets, so it may use Net code.
    pub fn tls_input(&mut self, op: Op, buf: &[u8], arg: i64, owner: usize) -> i64 {
        #[cfg(target_family = "wasm")]
        {
            let _ = (op, buf, arg, owner);
            -4
        }
        #[cfg(not(target_family = "wasm"))]
        {
            if self.is_sim() {
                return -4;
            }
            let before = self.net_active();
            let timeout = self.operation_timeout(op);
            let result = self.drive(
                op,
                arg,
                timeout,
                crate::network::tls::error_status,
                |s, w| s.try_tls_input(op, buf, arg, owner, w),
            );
            self.sync_net_handles(before);
            self.input_done(op, buf, arg, result)
        }
    }
    // Scope bookkeeping and the trace line of a completed Net or Tls input op.
    fn input_done(&mut self, op: Op, buf: &[u8], arg: i64, result: i64) -> i64 {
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
                    | Op::TlsAcceptRaw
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
    #[cfg(not(target_family = "wasm"))]
    fn try_tls_input(
        &mut self,
        op: Op,
        buf: &[u8],
        arg: i64,
        owner: usize,
        w: &mut Wait,
    ) -> io::Result<i64> {
        match op {
            Op::TlsSystem
            | Op::TlsRoot
            | Op::TlsMutualRoot
            | Op::TlsMutualRootFile
            | Op::TlsPrepareListener => {
                let id = self.new_id().ok_or(io::ErrorKind::OutOfMemory)?;
                self.network().tls_config(op, buf, arg, owner, id)
            }
            Op::TlsAccept => {
                let deadline = self.host_deadline(w)?;
                let id = match w.pending_socket {
                    Some(id) => id,
                    None => {
                        let id = self
                            .next_id
                            .checked_add(1)
                            .ok_or(io::ErrorKind::OutOfMemory)?;
                        self.network().tls_accept(arg, owner, id)?;
                        self.next_id = id;
                        w.pending_socket = Some(id);
                        id
                    }
                };
                self.network().tls_handshake(id, deadline)
            }
            Op::TlsAcceptRaw => {
                let id = self
                    .next_id
                    .checked_add(1)
                    .ok_or(io::ErrorKind::OutOfMemory)?;
                self.network().tls_accept(arg, owner, id)?;
                self.next_id = id;
                Ok(id)
            }
            Op::TlsHandshake => {
                let deadline = self.host_deadline(w)?;
                self.network().tls_handshake(arg, deadline)
            }
            _ => {
                let deadline = self.host_deadline(w)?;
                self.network().tls_input(op, buf, arg, deadline)
            }
        }
    }
    fn try_net_input(
        &mut self,
        op: Op,
        buf: &[u8],
        arg: i64,
        owner: usize,
        w: &mut Wait,
    ) -> io::Result<i64> {
        let sim = self.is_sim();
        match op {
            Op::NetListen | Op::NetUdpBind => {
                let id = self.new_id().ok_or(io::ErrorKind::OutOfMemory)?;
                self.network().bind(op, buf, 0, sim, owner, id)
            }
            Op::NetListenOpts | Op::NetUdpBindOpts => {
                let id = self.new_id().ok_or(io::ErrorKind::OutOfMemory)?;
                self.network().bind(op, buf, arg, sim, owner, id)
            }
            Op::NetUnixListen => {
                let id = self.new_id().ok_or(io::ErrorKind::OutOfMemory)?;
                self.network().unix_listen(buf, sim, owner, id)
            }
            Op::NetInterfacesSize => {
                self.network().interface_snapshot = None;
                let snapshot = crate::network::Network::interfaces(sim)?;
                let size = snapshot.len() as i64;
                self.network().interface_snapshot = Some(snapshot);
                Ok(size)
            }
            op if (Op::NetJoinV4 as i64..=Op::NetMulticastIfV6 as i64).contains(&(op as i64)) => {
                self.network().multicast(op, arg, buf, sim)
            }
            Op::NetConnect | Op::NetUnixConnect => {
                let id = match w.pending_socket {
                    Some(id) => id,
                    None => self.new_id().ok_or(io::ErrorKind::OutOfMemory)?,
                };
                if op == Op::NetUnixConnect {
                    self.network()
                        .unix_connect(buf, sim, owner, id, &mut w.pending_socket)
                } else {
                    self.network()
                        .connect(buf, sim, owner, id, &mut w.pending_socket)
                }
            }
            Op::NetAccept => {
                let id = self
                    .next_id
                    .checked_add(1)
                    .ok_or(io::ErrorKind::OutOfMemory)?;
                let accepted = self.network().accept(arg, owner, id)?;
                self.next_id = id;
                Ok(accepted)
            }
            Op::NetShutdown => {
                if buf.len() != 8 {
                    return Err(io::ErrorKind::InvalidInput.into());
                }
                let mode = i64::from_le_bytes(buf.try_into().unwrap());
                self.network().shutdown(arg, mode)
            }
            Op::NetSetNodelay => {
                if buf.len() != 8 {
                    return Err(io::ErrorKind::InvalidInput.into());
                }
                let enabled = i64::from_le_bytes(buf.try_into().unwrap());
                self.network().set_nodelay(arg, enabled)
            }
            Op::NetSend | Op::NetSendTo => self.network().send(op, arg, buf).map(|n| n as i64),
            Op::NetTarget => self.network().target(arg, buf, sim),
            Op::NetFault => self.network().inject(buf, sim),
            Op::NetSimDns => {
                let (host, _) = self
                    .take_resolve_target()
                    .ok_or(io::ErrorKind::InvalidInput)?;
                self.network().sim_dns(&host, buf, arg, sim)
            }
            Op::NetScopeId => self.network().scope_id(buf, sim),
            _ => Err(io::ErrorKind::InvalidInput.into()),
        }
    }
    /// A Net output op. It never reaches TLS code.
    pub fn net_output(&mut self, op: Op, buf: &mut [u8], arg: i64) -> i64 {
        let result = self.drive(op, arg, self.operation_timeout(op), io_status, |s, wait| {
            let count = match op {
                Op::NetRecv | Op::NetPeek | Op::NetRecvFrom => s.network().recv(op, arg, buf),
                Op::NetLocal | Op::NetPeer => s.network().endpoint(arg, op == Op::NetPeer, buf),
                Op::NetInterfaces => {
                    let snapshot = s
                        .network()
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
                        let timed_out = s.virtual_time >= wait.deadline;
                        s.network().resolve_sim(&host, port, timed_out, buf)
                    } else {
                        #[cfg(not(target_family = "wasm"))]
                        {
                            if let Some(res) =
                                crate::network::Network::parse_numeric_host(&host, port, buf)
                            {
                                res
                            } else if !s.blocking_enabled {
                                let deadline = s.host_deadline(wait)?;
                                s.network().resolve_host(&host, port, deadline, buf)
                            } else {
                                let deadline = s.host_deadline(wait)?;
                                let token = match wait.pending_socket {
                                    Some(tok) => tok,
                                    None => {
                                        let cfg = s.blocking_config;
                                        let pool = s.blocking.get_or_insert_with(|| {
                                            crate::blocking::BlockingPool::new(cfg)
                                        });
                                        match pool.submit_dns(
                                            host,
                                            port,
                                            buf.len(),
                                            Some(deadline),
                                            &mut s.telemetry,
                                        ) {
                                            Ok(tok) => {
                                                wait.pending_socket = Some(tok);
                                                tok
                                            }
                                            Err(code) => {
                                                return Err(blocking_code_to_io_error(code));
                                            }
                                        }
                                    }
                                };
                                let taken = s
                                    .blocking
                                    .as_mut()
                                    .and_then(|pool| pool.take_ready(token, &mut s.telemetry));
                                match taken {
                                    Some(crate::blocking::BlockingPayload::Dns(res)) => {
                                        wait.pending_socket = None;
                                        crate::network::Network::finish_resolved_addrs(res, buf)
                                    }
                                    Some(_) => {
                                        wait.pending_socket = None;
                                        Err(io::ErrorKind::AddrNotAvailable.into())
                                    }
                                    None => Err(io::ErrorKind::WouldBlock.into()),
                                }
                            }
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
        self.output_done(arg, buf, result)
    }
    /// Handles `Op::BlockingSetConfig..=Op::BlockingRun`.
    pub fn blocking_operation(&mut self, code: i64, buf: &[u8], arg: i64) -> i64 {
        use crate::blocking::*;
        match code {
            c if c == Op::BlockingSetConfig as i64 => {
                if buf.len() != 32 {
                    return BLOCKING_ERR_INVALID;
                }
                let max_workers = i64::from_le_bytes(buf[0..8].try_into().unwrap());
                let max_queue = i64::from_le_bytes(buf[8..16].try_into().unwrap());
                let max_owned_bytes = i64::from_le_bytes(buf[16..24].try_into().unwrap());
                let idle_timeout_ms = i64::from_le_bytes(buf[24..32].try_into().unwrap());
                let Some(cfg) = BlockingConfig::validate(
                    max_workers,
                    max_queue,
                    max_owned_bytes,
                    idle_timeout_ms,
                ) else {
                    return BLOCKING_ERR_INVALID;
                };
                if let Some(mut old) = self.blocking.take() {
                    let _ = old.shutdown(Some(Duration::from_secs(2)), &mut self.telemetry);
                }
                self.blocking_config = cfg;
                0
            }
            c if c == Op::BlockingGetConfig as i64 => match arg {
                0 => self.blocking_config.max_workers as i64,
                1 => self.blocking_config.max_queue as i64,
                2 => self.blocking_config.max_owned_bytes as i64,
                3 => self.blocking_config.idle_timeout_ms as i64,
                _ => BLOCKING_ERR_INVALID,
            },
            c if c == Op::BlockingShutdown as i64 => {
                if arg < 0 {
                    return BLOCKING_ERR_INVALID;
                }
                let timeout = if arg == 0 {
                    None
                } else {
                    Some(Duration::from_millis(arg as u64))
                };
                if let Some(mut pool) = self.blocking.take() {
                    let report = pool.shutdown(timeout, &mut self.telemetry);
                    report.detached_workers as i64
                } else {
                    0
                }
            }
            c if c == Op::BlockingQuery as i64 => match arg {
                BLOCKING_QUERY_ACTIVE_WORKERS => {
                    self.blocking
                        .as_ref()
                        .map_or(0, BlockingPool::active_workers) as i64
                }
                BLOCKING_QUERY_QUEUED => {
                    self.blocking.as_ref().map_or(0, BlockingPool::queued) as i64
                }
                BLOCKING_QUERY_INFLIGHT => {
                    self.blocking.as_ref().map_or(0, BlockingPool::inflight) as i64
                }
                BLOCKING_QUERY_OUTSTANDING_BYTES => {
                    self.blocking
                        .as_ref()
                        .map_or(0, BlockingPool::outstanding_bytes) as i64
                }
                BLOCKING_QUERY_PEAK_WORKERS => {
                    self.blocking.as_ref().map_or(0, BlockingPool::peak_workers) as i64
                }
                BLOCKING_QUERY_LATE_DISCARDS => {
                    if let Some(pool) = self.blocking.as_mut() {
                        pool.sync_telemetry(&mut self.telemetry);
                        pool.late_discards() as i64
                    } else {
                        0
                    }
                }
                BLOCKING_QUERY_GATE_CREATE => {
                    if self.is_sim() {
                        return 1;
                    }
                    self.blocking_pool().create_gate()
                }
                BLOCKING_QUERY_GATE_RELEASE => {
                    if self.is_sim() {
                        return 0;
                    }
                    if buf.len() != 8 {
                        return BLOCKING_ERR_INVALID;
                    }
                    let id = i64::from_le_bytes(buf.try_into().unwrap());
                    self.blocking
                        .as_mut()
                        .map_or(0, |pool| pool.release_gate(id))
                }
                BLOCKING_QUERY_GATE_WAITERS => {
                    if self.is_sim() {
                        return 0;
                    }
                    if buf.len() != 8 {
                        return BLOCKING_ERR_INVALID;
                    }
                    let id = i64::from_le_bytes(buf.try_into().unwrap());
                    self.blocking
                        .as_ref()
                        .map_or(0, |pool| pool.gate_waiters(id))
                }
                _ => BLOCKING_ERR_INVALID,
            },
            c if c == Op::BlockingRun as i64 => {
                if buf.len() != 24 {
                    return BLOCKING_ERR_INVALID;
                }
                let mode = i64::from_le_bytes(buf[0..8].try_into().unwrap());
                let param = i64::from_le_bytes(buf[8..16].try_into().unwrap());
                let timeout_ms = i64::from_le_bytes(buf[16..24].try_into().unwrap());
                if timeout_ms < 0 {
                    return BLOCKING_ERR_INVALID;
                }
                if self.is_sim() {
                    // Deterministic simulation: never spawn host OS threads!
                    return match mode {
                        BLOCKING_MODE_SLEEP_MS => {
                            if param < 0 {
                                return BLOCKING_ERR_INVALID;
                            }
                            if param > timeout_ms {
                                let rc = self.sleep_for(Op::ClockSleep, timeout_ms, 0);
                                if rc == crate::standard_io::IO_PENDING {
                                    return rc;
                                }
                                return BLOCKING_ERR_TIMED_OUT;
                            }
                            let rc = self.sleep_for(Op::ClockSleep, param, 0);
                            if rc == 0 { param } else { rc }
                        }
                        BLOCKING_MODE_WAIT_GATE => 1,
                        BLOCKING_MODE_ECHO => {
                            if param as usize > self.blocking_config.max_owned_bytes {
                                self.telemetry.on_blocking_budget_rejected();
                                return BLOCKING_ERR_BUDGET;
                            }
                            param
                        }
                        // Simulation never runs foreign code.
                        m if m >= crate::blocking::BLOCKING_MODE_FFI_BASE => {
                            BLOCKING_ERR_UNSUPPORTED
                        }
                        _ => BLOCKING_ERR_INVALID,
                    };
                }
                #[cfg(target_family = "wasm")]
                {
                    let _ = (mode, param, timeout_ms);
                    BLOCKING_ERR_UNSUPPORTED
                }
                #[cfg(not(target_family = "wasm"))]
                {
                    if !self.blocking_enabled {
                        // Explicit disabled baseline path for A/B benchmarks: executes blocking
                        // work inline on the calling scheduler thread!
                        return match mode {
                            BLOCKING_MODE_SLEEP_MS => {
                                let Ok(ms) = u64::try_from(param) else {
                                    return BLOCKING_ERR_INVALID;
                                };
                                if ms > 0 {
                                    std::thread::sleep(Duration::from_millis(ms));
                                }
                                param
                            }
                            BLOCKING_MODE_WAIT_GATE => 1,
                            BLOCKING_MODE_ECHO => param,
                            m => match crate::blocking::blocking_ffi_for_mode(m) {
                                Some(f) => f(param),
                                None => BLOCKING_ERR_INVALID,
                            },
                        };
                    }
                    self.drive(
                        Op::BlockingRun,
                        mode,
                        timeout_ms,
                        blocking_io_status,
                        |s, wait| {
                            let deadline = s.host_deadline(wait)?;
                            let token = match wait.pending_socket {
                                Some(tok) => tok,
                                None => {
                                    let cfg = s.blocking_config;
                                    let pool = s.blocking.get_or_insert_with(|| {
                                        crate::blocking::BlockingPool::new(cfg)
                                    });
                                    match pool.submit_controlled(
                                        mode,
                                        param,
                                        Some(deadline),
                                        &mut s.telemetry,
                                    ) {
                                        Ok(tok) => {
                                            wait.pending_socket = Some(tok);
                                            tok
                                        }
                                        Err(err_code) => {
                                            return Err(blocking_code_to_io_error(err_code));
                                        }
                                    }
                                }
                            };
                            let taken = s
                                .blocking
                                .as_mut()
                                .and_then(|pool| pool.take_ready(token, &mut s.telemetry));
                            match taken {
                                Some(BlockingPayload::Int(res)) => {
                                    wait.pending_socket = None;
                                    res
                                }
                                Some(_) => {
                                    wait.pending_socket = None;
                                    Err(io::ErrorKind::InvalidInput.into())
                                }
                                None => Err(io::ErrorKind::WouldBlock.into()),
                            }
                        },
                    )
                }
            }
            _ => BLOCKING_ERR_INVALID,
        }
    }
    /// Native async blocking file read isolated behind `BlockingPool` (falls back to synchronous
    /// host read when `TROUT_BLOCKING_POOL=off` or on WASI).
    pub(crate) fn file_read_async(
        &mut self,
        mut initial_path: Option<std::path::PathBuf>,
        buf: &mut [u8],
        timeout_ms: i64,
    ) -> i64 {
        if timeout_ms < 0 {
            return crate::standard_io::io_error_code(io::ErrorKind::InvalidInput);
        }
        #[cfg(all(target_family = "wasm", target_os = "unknown"))]
        {
            let _ = (initial_path, buf);
            crate::standard_io::io_error_code(io::ErrorKind::Unsupported)
        }
        #[cfg(all(target_family = "wasm", target_os = "wasi"))]
        {
            use std::io::Read;
            let Some(path) = initial_path else {
                return crate::standard_io::io_error_code(io::ErrorKind::InvalidInput);
            };
            let res = (|| -> io::Result<usize> {
                let mut f = std::fs::File::open(&path)?;
                let mut out = Vec::with_capacity(buf.len().min(64 * 1024));
                f.by_ref().take(buf.len() as u64).read_to_end(&mut out)?;
                buf[..out.len()].copy_from_slice(&out);
                Ok(out.len())
            })();
            match res {
                Ok(n) => i64::try_from(n).unwrap_or(-1),
                Err(e) => crate::standard_io::io_error_code(e.kind()),
            }
        }
        #[cfg(not(target_family = "wasm"))]
        {
            if !self.blocking_enabled {
                use std::io::Read;
                let Some(path) = initial_path else {
                    return crate::standard_io::io_error_code(io::ErrorKind::InvalidInput);
                };
                let res = (|| -> io::Result<usize> {
                    let mut f = std::fs::File::open(&path)?;
                    let mut out = Vec::with_capacity(buf.len().min(64 * 1024));
                    f.by_ref().take(buf.len() as u64).read_to_end(&mut out)?;
                    buf[..out.len()].copy_from_slice(&out);
                    Ok(out.len())
                })();
                return match res {
                    Ok(n) => i64::try_from(n).unwrap_or(-1),
                    Err(e) => crate::standard_io::io_error_code(e.kind()),
                };
            }
            self.drive(Op::FileReadAsync, 0, timeout_ms, io_status, |s, wait| {
                let deadline = s.host_deadline(wait)?;
                let token = match wait.pending_socket {
                    Some(tok) => tok,
                    None => {
                        let path = initial_path
                            .take()
                            .ok_or_else(|| io::Error::from(io::ErrorKind::InvalidInput))?;
                        let cfg = s.blocking_config;
                        let pool = s
                            .blocking
                            .get_or_insert_with(|| crate::blocking::BlockingPool::new(cfg));
                        match pool.submit_file_read(
                            path,
                            buf.len(),
                            Some(deadline),
                            &mut s.telemetry,
                        ) {
                            Ok(tok) => {
                                wait.pending_socket = Some(tok);
                                tok
                            }
                            Err(code) => return Err(blocking_code_to_io_error(code)),
                        }
                    }
                };
                let taken = s
                    .blocking
                    .as_mut()
                    .and_then(|pool| pool.take_ready(token, &mut s.telemetry));
                match taken {
                    Some(crate::blocking::BlockingPayload::Bytes(Ok(bytes))) => {
                        wait.pending_socket = None;
                        let n = bytes.len().min(buf.len());
                        buf[..n].copy_from_slice(&bytes[..n]);
                        Ok(n as i64)
                    }
                    Some(crate::blocking::BlockingPayload::Bytes(Err(e))) => {
                        wait.pending_socket = None;
                        Err(e)
                    }
                    Some(_) => {
                        wait.pending_socket = None;
                        Err(io::ErrorKind::InvalidInput.into())
                    }
                    None => Err(io::ErrorKind::WouldBlock.into()),
                }
            })
        }
    }
    /// A Tls output op. TLS runs over the network's sockets, so it may use Net code.
    pub fn tls_output(&mut self, op: Op, buf: &mut [u8], arg: i64) -> i64 {
        #[cfg(target_family = "wasm")]
        {
            let _ = (op, buf, arg);
            -4
        }
        #[cfg(not(target_family = "wasm"))]
        {
            if self.is_sim() {
                return -4;
            }
            let timeout = self.operation_timeout(op);
            let result = self.drive(
                op,
                arg,
                timeout,
                crate::network::tls::error_status,
                |s, wait| {
                    let count = match op {
                        Op::TlsRecv => {
                            let deadline = s.host_deadline(wait)?;
                            s.network().tls_receive(arg, buf, deadline)
                        }
                        Op::TlsPeerIdentity => s.network().tls_peer_identity(arg, buf),
                        _ => Err(io::ErrorKind::InvalidInput.into()),
                    }?;
                    Ok(count as i64)
                },
            );
            self.output_done(arg, buf, result)
        }
    }
    /// A Core scheduling op sent to the output entry point. It has no output form, so it
    /// fails the way an unserved network output op does.
    pub fn unserved_output(&mut self, op: Op, arg: i64) -> i64 {
        self.drive(op, arg, self.operation_timeout(op), io_status, |_, _| {
            Err(io::ErrorKind::InvalidInput.into())
        })
    }
    // The trace line of a completed Net or Tls output op.
    fn output_done(&mut self, arg: i64, buf: &[u8], result: i64) -> i64 {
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
            io_status,
            |s, _| s.network().read_vectors(id, views).map(|n| n as i64),
        )
    }

    pub(crate) fn write_vectors(&mut self, id: i64, views: &[io::IoSlice<'_>]) -> i64 {
        self.drive(
            Op::NetWritev,
            id,
            self.operation_timeout(Op::NetSend),
            io_status,
            |s, _| s.network().write_vectors(id, views).map(|n| n as i64),
        )
    }

    fn drive(
        &mut self,
        op: Op,
        arg: i64,
        timeout: i64,
        status: Status,
        attempt: impl FnMut(&mut Self, &mut Wait) -> io::Result<i64>,
    ) -> i64 {
        let Ok(ms) = u64::try_from(timeout) else {
            return -1;
        };
        self.drive_for(op, arg, Duration::from_millis(ms), status, attempt)
    }
    fn drive_for(
        &mut self,
        op: Op,
        arg: i64,
        timeout: Duration,
        status: Status,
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
            if matches!(op, Op::ClockSleep | Op::ClockSleepNs) {
                self.telemetry.on_timer_sleep();
            }
        }
        let result = loop {
            match attempt(self, &mut wait) {
                Ok(n) => break n,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                    if self.monotonic().unwrap_or_default() >= wait.deadline {
                        // Check once. A sleep completes at its deadline, even if
                        // the thread was preempted just before checking the clock.
                        break match op {
                            Op::ClockSleep | Op::ClockSleepNs => 0,
                            _ => -3,
                        };
                    }
                    if self.suspend(wait) {
                        return crate::standard_io::IO_PENDING;
                    }
                    if let Err(e) = self.wait_for(&[wait]) {
                        break status(op, &e);
                    }
                }
                Err(e) => break status(op, &e),
            }
        };
        if result == 0
            && matches!(op, Op::ClockSleep | Op::ClockSleepNs)
            && let Some(now) = self.telemetry_now()
        {
            self.telemetry
                .on_timer_deadline_error(self.is_sim(), now.saturating_sub(wait.deadline));
        }
        if result < 0 {
            if let Some(tok) = wait.blocking_token() {
                self.cancel_blocking_job(tok);
            } else if let Some(id) = wait.abort_handle() {
                self.close(id);
            }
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
        Err(before) => before_epoch(before.duration()),
    }
}

#[cfg(not(all(target_family = "wasm", target_os = "unknown")))]
fn before_epoch(d: Duration) -> Option<(i64, u32)> {
    let fraction = d.subsec_nanos();
    // Floor toward negative infinity, keeping nanos nonnegative.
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
            // Windows SystemTime uses 100 ns ticks. Test 1 ns directly too.
            unix_parts(UNIX_EPOCH - Duration::from_nanos(100)),
            Some((-1, 999_999_900))
        );
        assert_eq!(
            before_epoch(Duration::from_nanos(1)),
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
    fn deadline_reached_during_attempt_completes_sleep_and_times_out_io() {
        for (op, expected) in [
            (Op::ClockSleepNs, 0),
            (Op::ClockSleep, 0),
            (Op::NetRecv, -3),
        ] {
            let mut s = Services::seeded(1);
            let result = s.drive_for(op, 0, Duration::from_nanos(1), io_status, |s, wait| {
                s.virtual_time = wait.deadline;
                Err(io::ErrorKind::WouldBlock.into())
            });
            assert_eq!(result, expected);
        }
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
