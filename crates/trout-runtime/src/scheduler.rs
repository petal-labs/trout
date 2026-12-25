//! Guards and readiness for the two children of a native structured join.
use crate::{TaskPool, services::Services, standard_io::Op};
use std::{collections::BTreeSet, io, time::Duration};

#[derive(Debug, Clone, Copy)]
pub(crate) struct Wait {
    pub deadline: Duration,
    pub op: Op,
    pub id: i64,
    pub pending_socket: Option<i64>,
}
impl Wait {
    pub(crate) fn abort_handle(self) -> Option<i64> {
        match self.op {
            Op::TlsConnect | Op::TlsSend | Op::TlsRecv | Op::TlsClose => Some(self.id),
            _ => self.pending_socket,
        }
    }

    fn source(self) -> Option<(i64, bool)> {
        match self.op {
            Op::ClockSleep | Op::ClockSleepNs | Op::NetResolve | Op::SignalWait => None,
            Op::NetConnect => self.pending_socket.map(|id| (id, true)),
            // Once TCP is accepted, wait on the new connection for the handshake.
            Op::TlsAccept => Some((self.pending_socket.unwrap_or(self.id), false)),
            _ => Some((self.id, matches!(self.op, Op::NetSend | Op::NetSendTo))),
        }
    }
}
#[derive(Debug)]
pub(crate) struct Scope {
    task: usize,
    waits: [Option<Wait>; 2],
    timeouts: [i64; 2],
    resolve_targets: [Option<(String, u16)>; 2],
    handles: [BTreeSet<i64>; 2],
    pool: TaskPool,
}
impl Scope {
    pub fn acquired(&mut self, id: i64) {
        self.handles[self.task].insert(id);
    }
    pub fn released(&mut self, id: i64) {
        for set in &mut self.handles {
            set.remove(&id);
        }
    }
    pub fn cancelled_handles(&mut self) -> BTreeSet<i64> {
        std::mem::take(&mut self.handles[self.task])
    }
    pub fn set_timeout(&mut self, ms: i64) {
        self.timeouts[self.task] = ms;
    }
    pub fn timeout(&self) -> i64 {
        self.timeouts[self.task]
    }
    pub fn set_resolve_target(&mut self, host: String, port: u16) {
        self.resolve_targets[self.task] = Some((host, port));
    }
    pub fn resolve_target(&self) -> Option<&(String, u16)> {
        self.resolve_targets[self.task].as_ref()
    }
    pub fn take_resolve_target(&mut self) -> Option<(String, u16)> {
        self.resolve_targets[self.task].take()
    }
}
impl Services {
    pub(super) fn current_wait(&self) -> Option<Wait> {
        let s = self.scope.as_ref()?;
        s.waits[s.task]
    }
    pub(super) fn suspend(&mut self, w: Wait) -> bool {
        let Some(s) = self.scope.as_mut() else {
            return false;
        };
        let task = s.task;
        let first = s.waits[task].replace(w).is_none();
        if first {
            s.pool.begin_io();
            self.record(|| format!("async.pending {task} {:?}", w.op));
        }
        true
    }
    pub(super) fn ack(&mut self) {
        if let Some(s) = self.scope.as_mut()
            && s.waits[s.task].take().is_some()
        {
            s.pool.ack_io_complete();
            let task = s.task;
            self.record(|| format!("async.ack {task}"));
        }
    }
    pub(super) fn wait_for(&mut self, waits: &[Wait]) -> io::Result<()> {
        let Some(deadline) = waits.iter().map(|w| w.deadline).min() else {
            return Ok(());
        };
        if self.is_sim() {
            if !waits
                .iter()
                .filter_map(|w| w.source())
                .any(|(id, write)| self.net.ready(id, write))
            {
                self.virtual_time = self.virtual_time.max(deadline);
            }
            return Ok(());
        }
        #[cfg(target_family = "wasm")]
        {
            Err(io::ErrorKind::Unsupported.into())
        }
        #[cfg(not(target_family = "wasm"))]
        self.wait_for_host(waits, deadline)
    }
    #[cfg(not(target_family = "wasm"))]
    fn wait_for_host(&self, waits: &[Wait], deadline: Duration) -> io::Result<()> {
        use crate::reactor::Reactor;
        use mio::Interest;
        use std::{collections::BTreeMap, time::Instant};
        let remaining =
            deadline.saturating_sub(self.monotonic().ok_or(io::ErrorKind::Unsupported)?);
        if waits
            .iter()
            .all(|w| matches!(w.op, Op::ClockSleep | Op::ClockSleepNs))
        {
            // A timer-only wait need not round up to the OS poller's millisecond timeout.
            std::thread::sleep(remaining);
            return Ok(());
        }
        let mut reactor = Reactor::new()?;
        #[cfg(unix)]
        for id in waits
            .iter()
            .filter(|w| w.op == Op::SignalWait)
            .map(|w| w.id)
            .collect::<BTreeSet<_>>()
        {
            self.signals.register(&reactor, id)?;
        }
        let mut interests = BTreeMap::<i64, Interest>::new();
        for (id, write) in waits.iter().filter_map(|w| w.source()) {
            // Handshake and record reads may also need to flush a TLS flight.
            let interest = if write || self.net.tls_wants_write(id) {
                Interest::WRITABLE
            } else {
                Interest::READABLE
            };
            interests
                .entry(id)
                .and_modify(|v| *v = v.add(interest))
                .or_insert(interest);
        }
        for (id, interest) in interests {
            self.net.register(&reactor, id, interest)?;
        }
        if deadline == Duration::MAX {
            return reactor.poll_until(None);
        }
        let end = Instant::now()
            .checked_add(
                deadline.saturating_sub(self.monotonic().ok_or(io::ErrorKind::Unsupported)?),
            )
            .ok_or(io::ErrorKind::InvalidInput)?;
        reactor.wait(end)
    }
    pub fn schedule(&mut self, op: Op, arg: i64) -> i64 {
        match op {
            Op::ScopeBegin => {
                if self.scope.is_some() {
                    return -1;
                }
                let mut pool = TaskPool::fixed(usize::try_from(arg).unwrap_or(0));
                if pool.try_spawn_slot().is_err() || pool.try_spawn_slot().is_err() {
                    return -1;
                }
                self.scope = Some(Scope {
                    timeouts: [0; 2],
                    resolve_targets: [None, None],
                    handles: Default::default(),
                    task: 0,
                    waits: [None; 2],
                    pool,
                });
                self.record(|| "async.begin".into());
            }
            Op::ScopeTask | Op::ScopeCancel => {
                let Some(s) = self.scope.as_mut() else {
                    return -1;
                };
                let task = match arg {
                    0 => 0,
                    1 => 1,
                    _ => return -1,
                };
                s.task = task;
                if op == Op::ScopeCancel {
                    self.record(|| format!("async.cancel {task}"));
                    if let Some(id) = self.current_wait().and_then(Wait::abort_handle) {
                        self.close(id);
                    }
                    self.ack();
                }
            }
            Op::ScopeWait => {
                let Some(s) = self.scope.as_ref() else {
                    return -1;
                };
                let result = match s.waits {
                    [Some(a), Some(b)] => self.wait_for(&[a, b]),
                    [Some(a), None] | [None, Some(a)] => self.wait_for(&[a]),
                    [None, None] => return -1,
                };
                if result.is_err() {
                    return -1;
                }
            }
            Op::ScopeEnd => {
                if !self
                    .scope
                    .as_mut()
                    .is_some_and(|s| s.pool.try_reclaim_scope().is_ok())
                {
                    return -1;
                }
                self.scope = None;
                self.record(|| "async.reclaim".into());
            }
            _ => return -1,
        }
        0
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::standard_io::{FileTable, IO_PENDING, process, replay};

    #[test]
    fn a_pending_operation_must_ack_before_reclaim() {
        let mut s = Services::seeded(8);
        assert_eq!(s.schedule(Op::ScopeBegin, 1), -1);
        assert_eq!(s.schedule(Op::ScopeBegin, 2), 0);
        assert_eq!(s.sleep_for(Op::ClockSleep, 6, 0), IO_PENDING);
        assert_eq!(s.schedule(Op::ScopeEnd, 0), -1);
        assert_eq!(s.schedule(Op::ScopeCancel, 0), 0);
        assert_eq!(s.schedule(Op::ScopeEnd, 0), 0);
        assert_eq!(s.virtual_time, Duration::ZERO);
    }

    #[test]
    fn replay_rejects_a_leak_and_an_observably_different_second_run() {
        extern "C" fn leak() -> i64 {
            process(|p| p.input(Op::NetUdpBind as i64, b"[::1]:0", 0, 8));
            0
        }
        extern "C" fn different() -> i64 {
            use std::sync::atomic::{AtomicBool, Ordering};
            static SECOND: AtomicBool = AtomicBool::new(false);
            if SECOND.swap(true, Ordering::Relaxed) {
                process(|p| p.services.clock_now());
            }
            0
        }
        let leaked = replay(1, leak);
        assert_eq!((leaked.deterministic, leaked.passed), (1, 0));
        let mismatch = replay(1, different);
        assert_eq!((mismatch.deterministic, mismatch.passed), (0, 0));
        assert_eq!(process(|p| FileTable::active(p)), 0);
    }
}
