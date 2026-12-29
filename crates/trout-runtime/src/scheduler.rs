//! Readiness, cancellation and completion guards for structured task scopes.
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
            Op::ClockSleep
            | Op::ClockSleepNs
            | Op::NetResolve
            | Op::SignalWait
            | Op::ScopePark
            | Op::ChannelWaitSend
            | Op::ChannelWaitRecv => None,
            Op::NetConnect | Op::NetUnixConnect => self.pending_socket.map(|id| (id, true)),
            // Once TCP is accepted, wait on the new connection for the handshake.
            Op::TlsAccept => Some((self.pending_socket.unwrap_or(self.id), false)),
            _ => Some((
                self.id,
                matches!(self.op, Op::NetSend | Op::NetSendTo | Op::NetWritev),
            )),
        }
    }
}
#[derive(Debug, Default)]
struct Task {
    wait: Option<Wait>,
    nested: Option<Scope>,
    ticket: u64,
    timeout: i64,
    resolve: Option<(String, u16)>,
    handles: BTreeSet<i64>,
    cancelled: bool,
    failed: bool,
    ready: bool,
    woken_at: Option<Duration>,
}
#[derive(Debug)]
pub(crate) struct Scope {
    task: usize,
    tasks: Vec<Task>,
    pool: TaskPool,
    reserved_bytes: u64,
}
impl Scope {
    fn new(capacity: usize, count: usize) -> Option<Self> {
        let mut pool = TaskPool::fixed(capacity);
        let mut tasks = Vec::new();
        tasks.try_reserve_exact(count).ok()?;
        for _ in 0..count {
            pool.try_spawn_slot().ok()?;
            tasks.push(Task {
                ready: true,
                ..Task::default()
            });
        }
        let reserved_bytes = (capacity as u64).saturating_mul(std::mem::size_of::<Task>() as u64);
        Some(Self {
            task: 0,
            tasks,
            pool,
            reserved_bytes,
        })
    }
    fn waits(&self, out: &mut Vec<Wait>) {
        for t in &self.tasks {
            if let Some(s) = &t.nested {
                s.waits(out);
            } else if let Some(w) = t.wait {
                out.push(w);
            }
        }
    }
    fn first_waiter(&self, id: i64, op: Option<Op>) -> Option<u64> {
        self.tasks
            .iter()
            .filter_map(|t| {
                if let Some(s) = &t.nested {
                    return s.first_waiter(id, op);
                }
                t.wait
                    .filter(|w| {
                        w.id == id
                            && w.deadline != Duration::ZERO
                            && matches!(w.op, Op::ChannelWaitRecv | Op::ChannelWaitSend)
                            && op.is_none_or(|op| op == w.op)
                    })
                    .map(|_| t.ticket)
            })
            .min()
    }
    fn wake(&mut self, ticket: u64, woken_at: Option<Duration>) -> Option<(usize, bool)> {
        for (i, t) in self.tasks.iter_mut().enumerate() {
            if let Some(s) = &mut t.nested {
                if let Some(found) = s.wake(ticket, woken_at) {
                    return Some(found);
                }
            } else if t.ticket == ticket
                && let Some(w) = &mut t.wait
            {
                w.deadline = Duration::ZERO;
                let became_ready = !t.ready;
                t.ready = true;
                t.woken_at = woken_at;
                return Some((i, became_ready));
            }
        }
        None
    }
    fn mark_due_ready(&mut self, now: Duration) -> u64 {
        let mut woken = 0u64;
        for t in &mut self.tasks {
            if let Some(s) = &mut t.nested {
                woken = woken.saturating_add(s.mark_due_ready(now));
            } else if let Some(w) = t.wait
                && w.deadline <= now
                && !t.ready
            {
                t.ready = true;
                t.woken_at = Some(now);
                woken = woken.saturating_add(1);
            }
        }
        woken
    }
    pub fn acquired(&mut self, id: i64) {
        self.tasks[self.task].handles.insert(id);
    }
    pub fn released(&mut self, id: i64) {
        for task in &mut self.tasks {
            task.handles.remove(&id);
        }
    }
    pub fn cancelled_handles(&mut self) -> BTreeSet<i64> {
        std::mem::take(&mut self.tasks[self.task].handles)
    }
    pub fn set_timeout(&mut self, ms: i64) {
        self.tasks[self.task].timeout = ms;
    }
    pub fn timeout(&self) -> i64 {
        self.tasks[self.task].timeout
    }
    pub fn set_resolve_target(&mut self, host: String, port: u16) {
        self.tasks[self.task].resolve = Some((host, port));
    }
    pub fn resolve_target(&self) -> Option<&(String, u16)> {
        self.tasks[self.task].resolve.as_ref()
    }
    pub fn take_resolve_target(&mut self) -> Option<(String, u16)> {
        self.tasks[self.task].resolve.take()
    }
}
impl Services {
    pub(super) fn current_wait(&self) -> Option<Wait> {
        let s = self.scope.as_ref()?;
        s.tasks[s.task].wait
    }
    pub(super) fn suspend(&mut self, w: Wait) -> bool {
        let Some(s) = self.scope.as_mut() else {
            return false;
        };
        let task = s.task;
        let first = s.tasks[task].wait.replace(w).is_none();
        if first {
            self.wait_ticket = self.wait_ticket.saturating_add(1);
            s.tasks[task].ticket = self.wait_ticket;
            let was_ready = std::mem::replace(&mut s.tasks[task].ready, false);
            s.tasks[task].woken_at = None;
            s.pool.begin_io();
            self.telemetry.on_io_begin(was_ready);
            if matches!(w.op, Op::ChannelWaitSend) {
                self.telemetry.on_admission_stall();
            }
            self.record(|| format!("async.pending {task} {:?}", w.op));
        }
        true
    }
    pub(super) fn ack(&mut self) {
        let now = self.telemetry_now();
        let is_sim = self.is_sim();
        if let Some(s) = self.scope.as_mut()
            && s.tasks[s.task].wait.take().is_some()
        {
            s.pool.ack_io_complete();
            let task = s.task;
            let cancelled = s.tasks[task].cancelled;
            let woken_at = s.tasks[task].woken_at.take();
            let became_ready = if !cancelled && !s.tasks[task].ready {
                s.tasks[task].ready = true;
                true
            } else {
                false
            };
            self.telemetry.on_io_ack(became_ready);
            if !cancelled && let (Some(ts), Some(now)) = (woken_at, now) {
                self.telemetry
                    .on_wake_to_poll(is_sim, now.saturating_sub(ts));
            }
            self.record(|| format!("async.ack {task}"));
        }
    }
    pub(super) fn wait_for(&mut self, waits: &[Wait]) -> io::Result<()> {
        let Some(deadline) = waits.iter().map(|w| w.deadline).min() else {
            return Ok(());
        };
        if waits
            .iter()
            .all(|w| matches!(w.op, Op::ChannelWaitRecv | Op::ChannelWaitSend))
        {
            // Only a sibling can make channel progress. All runnable notifications
            // have a zero deadline; without one the closed scope is deadlocked.
            return if deadline == Duration::ZERO {
                Ok(())
            } else {
                Err(io::ErrorKind::WouldBlock.into())
            };
        }
        if deadline == Duration::ZERO {
            return Ok(());
        }
        if self.is_sim() {
            // Without a network slot no wait has a socket to become ready.
            let net = self.net.as_deref();
            if !waits
                .iter()
                .filter_map(|w| w.source())
                .any(|(id, write)| net.is_none_or(|n| n.ready(id, write)))
            {
                let before = self.virtual_time;
                self.virtual_time = self.virtual_time.max(deadline);
                self.telemetry
                    .on_wait(true, self.virtual_time.saturating_sub(before));
            }
            return Ok(());
        }
        #[cfg(target_family = "wasm")]
        {
            Err(io::ErrorKind::Unsupported.into())
        }
        #[cfg(not(target_family = "wasm"))]
        {
            let started = self.telemetry.enabled.then(std::time::Instant::now);
            let stats = self.wait_for_host(waits, deadline)?;
            if let Some(t0) = started {
                self.telemetry.on_wait(false, t0.elapsed());
                if stats.polls > 0 || stats.registrations > 0 || stats.events > 0 {
                    self.telemetry.on_reactor_wait(stats);
                }
            }
            Ok(())
        }
    }
    #[cfg(not(target_family = "wasm"))]
    fn wait_for_host(
        &self,
        waits: &[Wait],
        deadline: Duration,
    ) -> io::Result<crate::telemetry::ReactorWaitStats> {
        use std::time::Instant;
        let remaining =
            deadline.saturating_sub(self.monotonic().ok_or(io::ErrorKind::Unsupported)?);
        if waits
            .iter()
            .all(|w| matches!(w.op, Op::ClockSleep | Op::ClockSleepNs))
        {
            // A timer-only wait need not round up to the OS poller's millisecond timeout.
            std::thread::sleep(remaining);
            return Ok(crate::telemetry::ReactorWaitStats::default());
        }
        #[cfg(unix)]
        let signals: Vec<i64> = waits
            .iter()
            .filter(|w| w.op == Op::SignalWait)
            .map(|w| w.id)
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect();
        let sources: Vec<(i64, bool)> = waits.iter().filter_map(|w| w.source()).collect();
        let end = if deadline == Duration::MAX {
            None
        } else {
            let left = deadline.saturating_sub(self.monotonic().ok_or(io::ErrorKind::Unsupported)?);
            Some(
                Instant::now()
                    .checked_add(left)
                    .ok_or(io::ErrorKind::InvalidInput)?,
            )
        };
        // Socket readiness needs the network's reactor, which only the network slot reaches.
        if let Some(net) = self.net.as_deref() {
            #[cfg(unix)]
            let signals: Vec<_> = signals
                .iter()
                .map(|&id| (usize::MAX - id as usize, self.signals.fd(id)))
                .collect();
            #[cfg(not(unix))]
            let signals = [];
            return net.wait(&sources, &signals, end);
        }
        if !sources.is_empty() {
            // Only network ops wait on a socket, so without the network no source exists.
            return Err(io::ErrorKind::NotFound.into());
        }
        #[cfg(unix)]
        {
            self.signals.wait(&signals, end)?;
            Ok(crate::telemetry::ReactorWaitStats::default())
        }
        #[cfg(not(unix))]
        match end {
            Some(end) => {
                std::thread::sleep(end.saturating_duration_since(Instant::now()));
                Ok(crate::telemetry::ReactorWaitStats::default())
            }
            None => loop {
                std::thread::park();
            },
        }
    }
    pub fn channel_operation(&mut self, code: i64, id: i64) -> i64 {
        if code == Op::ScopeBeginMany as i64 {
            let Ok(count) = usize::try_from(id) else {
                self.telemetry.on_admission_stall();
                return -1;
            };
            if count < 2 {
                self.telemetry.on_admission_stall();
                return -1;
            }
            let Some(scope) = Scope::new(count, count) else {
                self.telemetry.on_admission_stall();
                return -1;
            };
            let reserved_bytes = scope.reserved_bytes;
            if let Some(parent) = self.scope.replace(scope) {
                self.scope_parents.push(parent);
            }
            self.telemetry.on_scope_begin(count as u64, reserved_bytes);
            self.record(|| "async.begin".into());
            return 0;
        }
        if code == Op::ScopePark as i64 {
            let Some(mut parent) = self.scope_parents.pop() else {
                return -1;
            };
            let Some(child) = self.scope.take() else {
                return -1;
            };
            parent.tasks[parent.task].nested = Some(child);
            self.scope = Some(parent);
            self.suspend(Wait {
                deadline: Duration::MAX,
                op: Op::ScopePark,
                id: 0,
                pending_socket: None,
            });
            return 0;
        }
        if code == Op::ScopeResume as i64 {
            let Some(parent) = self.scope.as_mut() else {
                return -1;
            };
            let Some(child) = parent.tasks[parent.task].nested.take() else {
                return -1;
            };
            self.ack();
            let parent = self.scope.replace(child).unwrap();
            self.scope_parents.push(parent);
            return 0;
        }
        if code == Op::ChannelNew as i64 {
            return self.new_id().unwrap_or(-1);
        }
        if id <= 0 {
            return -1;
        }
        let send = code == Op::ChannelWaitSend as i64;
        if send || code == Op::ChannelWaitRecv as i64 {
            let op = if send {
                Op::ChannelWaitSend
            } else {
                Op::ChannelWaitRecv
            };
            if let Some(w) = self.current_wait() {
                if w.op != op || w.id != id {
                    return -1;
                }
                if w.deadline == Duration::ZERO {
                    self.ack();
                    return 0;
                }
            } else if !self.suspend(Wait {
                deadline: Duration::MAX,
                op,
                id,
                pending_socket: None,
            }) {
                return -1;
            }
            return crate::standard_io::IO_PENDING;
        }
        let (event, notify) = match code {
            c if c == Op::ChannelSent as i64 => ("send", Some(Op::ChannelWaitRecv)),
            c if c == Op::ChannelReceived as i64 => ("recv", Some(Op::ChannelWaitSend)),
            c if c == Op::ChannelClosed as i64 => ("close", None),
            _ => return -1,
        };
        self.record(|| format!("channel.{event} {id}"));
        while let Some(ticket) = self
            .scope
            .iter()
            .chain(&self.scope_parents)
            .filter_map(|s| s.first_waiter(id, notify))
            .min()
        {
            let woken_at = self.telemetry_now();
            let (task, became_ready) = self
                .scope
                .iter_mut()
                .chain(&mut self.scope_parents)
                .find_map(|s| s.wake(ticket, woken_at))
                .unwrap();
            if became_ready {
                self.telemetry.on_wakeup();
            }
            self.record(|| format!("channel.wake {id} {task}"));
            if notify.is_some() {
                break;
            }
        }
        0
    }

    pub fn schedule(&mut self, op: Op, arg: i64) -> i64 {
        match op {
            Op::ScopeBegin => {
                if self.scope.is_some() {
                    self.telemetry.on_admission_stall();
                    return -1;
                }
                let Some(scope) = Scope::new(usize::try_from(arg).unwrap_or(0), 2) else {
                    self.telemetry.on_admission_stall();
                    return -1;
                };
                let reserved_bytes = scope.reserved_bytes;
                self.scope = Some(scope);
                self.telemetry.on_scope_begin(2, reserved_bytes);
                self.record(|| "async.begin".into());
            }
            Op::ScopeTask | Op::ScopeCancel => {
                let now = self.telemetry_now();
                let is_sim = self.is_sim();
                let Some(s) = self.scope.as_mut() else {
                    return -1;
                };
                let Some(task) = usize::try_from(arg).ok().filter(|&i| i < s.tasks.len()) else {
                    return -1;
                };
                s.task = task;
                if op == Op::ScopeTask {
                    self.telemetry.on_poll();
                    let woken_at = s.tasks[task].woken_at.take();
                    if let (Some(ts), Some(now)) = (woken_at, now) {
                        self.telemetry
                            .on_wake_to_poll(is_sim, now.saturating_sub(ts));
                    }
                } else {
                    let first_cancel = !s.tasks[task].cancelled;
                    if first_cancel {
                        s.tasks[task].cancelled = true;
                        let was_ready = std::mem::replace(&mut s.tasks[task].ready, false);
                        s.tasks[task].woken_at = None;
                        self.telemetry.on_cancel_requested(was_ready);
                    }
                    self.record(|| format!("async.cancel {task}"));
                    if let Some(id) = self.current_wait().and_then(Wait::abort_handle) {
                        self.close(id);
                    }
                    if self.current_wait().is_some() {
                        self.ack();
                    } else {
                        self.record(|| format!("async.ack {task}"));
                    }
                    if first_cancel {
                        let delay = self
                            .telemetry_now()
                            .zip(now)
                            .map_or(Duration::ZERO, |(end, start)| end.saturating_sub(start));
                        self.telemetry.on_cancel_acked(is_sim, delay);
                    }
                }
            }
            Op::ScopeWait => {
                let Some(s) = self.scope.as_ref() else {
                    return -1;
                };
                let mut waits = Vec::new();
                s.waits(&mut waits);
                if waits.is_empty() {
                    return -1;
                }
                let result = self.wait_for(&waits);
                if result.is_err() {
                    return -1;
                }
                if let Some(now) = self.telemetry_now()
                    && let Some(scope) = self.scope.as_mut()
                {
                    let woken = scope.mark_due_ready(now);
                    for _ in 0..woken {
                        self.telemetry.on_wakeup();
                    }
                }
            }
            Op::ScopeEnd => {
                let Some(scope) = self.scope.as_mut() else {
                    return -1;
                };
                if scope.tasks.iter().any(|t| t.nested.is_some())
                    || scope.pool.try_reclaim_scope().is_err()
                {
                    if scope.pool.in_flight_io() > 0 {
                        self.telemetry.on_premature_reclaim_rejected();
                    }
                    return -1;
                }
                let mut completed = self.scope.take().unwrap();
                let mut completed_tasks = 0u64;
                let mut failed_tasks = 0u64;
                let mut ready_remaining = 0u64;
                for t in &completed.tasks {
                    if t.ready {
                        ready_remaining = ready_remaining.saturating_add(1);
                    }
                    if !t.cancelled {
                        if t.failed {
                            failed_tasks = failed_tasks.saturating_add(1);
                        } else {
                            completed_tasks = completed_tasks.saturating_add(1);
                        }
                    }
                }
                let reclaimed_slots = completed.tasks.len() as u64;
                let reserved_bytes = completed.reserved_bytes;
                self.scope = self.scope_parents.pop();
                if let Some(parent) = &mut self.scope {
                    for task in &mut completed.tasks {
                        parent.tasks[parent.task].handles.append(&mut task.handles);
                    }
                }
                self.telemetry.on_scope_end(
                    completed_tasks,
                    failed_tasks,
                    reclaimed_slots,
                    reserved_bytes,
                    ready_remaining,
                );
                self.record(|| "async.reclaim".into());
            }
            _ => return -1,
        }
        0
    }
    #[cfg(test)]
    pub(crate) fn mark_current_task_failed(&mut self) {
        if let Some(s) = self.scope.as_mut() {
            s.tasks[s.task].failed = true;
        }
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
    fn channel_notifications_wake_fifo_and_close_wakes_every_waiter() {
        let mut s = Services::seeded(42);
        assert_eq!(s.channel_operation(Op::ScopeBeginMany as i64, 3), 0);
        for task in [2, 0, 1] {
            assert_eq!(s.schedule(Op::ScopeTask, task), 0);
            assert_eq!(
                s.channel_operation(Op::ChannelWaitRecv as i64, 7),
                IO_PENDING
            );
        }
        assert_eq!(s.channel_operation(Op::ChannelSent as i64, 7), 0);
        assert_eq!(s.schedule(Op::ScopeWait, 0), 0);
        for (task, expected) in [(0, IO_PENDING), (2, 0), (1, IO_PENDING)] {
            assert_eq!(s.schedule(Op::ScopeTask, task), 0);
            assert_eq!(s.channel_operation(Op::ChannelWaitRecv as i64, 7), expected);
        }
        assert_eq!(s.channel_operation(Op::ChannelClosed as i64, 7), 0);
        for task in [0, 1] {
            assert_eq!(s.schedule(Op::ScopeTask, task), 0);
            assert_eq!(s.channel_operation(Op::ChannelWaitRecv as i64, 7), 0);
        }
        assert_eq!(s.schedule(Op::ScopeEnd, 0), 0);
    }

    #[test]
    fn cancellation_drops_a_file_owned_by_a_parked_child() {
        let path = std::env::temp_dir().join(format!("trout-race-cleanup-{}", std::process::id()));
        let bytes = path.to_str().unwrap().as_bytes();
        for mut table in [FileTable::simulated(), FileTable::default()] {
            let mut call = |op: Op, arg| table.input(op as i64, &[], arg, 0);
            assert_eq!(call(Op::ScopeBegin, 2), 0);
            assert_eq!(call(Op::ScopeBeginMany, 2), 0);
            let handle = table.input(Op::FileCreate as i64, bytes, 0, 123);
            assert!(handle > 0);
            assert_eq!(table.active(), 2); // the file and the active scope
            let mut call = |op: Op, arg| table.input(op as i64, &[], arg, 0);
            assert_eq!(call(Op::ChannelWaitRecv, 7), IO_PENDING);
            assert_eq!(call(Op::ScopePark, 0), 0);
            assert_eq!(call(Op::ScopeCancel, 0), 0);
            assert_eq!(call(Op::ScopeResume, 0), 0);
            assert_eq!(call(Op::ScopeCancel, 0), 0);
            assert_eq!(call(Op::ScopeEnd, 0), 0);
            assert_eq!(call(Op::ScopeEnd, 0), 0);
            assert_eq!(table.active(), 0);
        }
        std::fs::remove_file(path).unwrap();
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

    #[test]
    fn telemetry_is_disabled_by_default_and_never_changes_sim_traces() {
        let drive = |enable: bool| {
            let mut s = Services::seeded(77);
            if enable {
                s.enable_telemetry(true);
            }
            assert_eq!(s.schedule(Op::ScopeBegin, 1), -1); // admission stall
            assert_eq!(s.schedule(Op::ScopeBegin, 2), 0);
            assert_eq!(s.schedule(Op::ScopeTask, 0), 0);
            assert_eq!(s.sleep_for(Op::ClockSleep, 5, 0), IO_PENDING);
            assert_eq!(s.schedule(Op::ScopeTask, 1), 0);
            assert_eq!(
                s.channel_operation(Op::ChannelWaitSend as i64, 9),
                IO_PENDING
            );
            assert_eq!(s.schedule(Op::ScopeEnd, 0), -1); // premature reclaim rejected
            assert_eq!(s.channel_operation(Op::ChannelReceived as i64, 9), 0);
            assert_eq!(s.schedule(Op::ScopeTask, 1), 0);
            assert_eq!(s.channel_operation(Op::ChannelWaitSend as i64, 9), 0);
            assert_eq!(s.schedule(Op::ScopeWait, 0), 0);
            assert_eq!(s.schedule(Op::ScopeTask, 0), 0);
            assert_eq!(s.sleep_for(Op::ClockSleep, 5, 0), 0);
            assert_eq!(s.schedule(Op::ScopeEnd, 0), 0);
            let snap = s.telemetry_snapshot();
            (s.trace, s.virtual_time, snap)
        };

        let (trace_off, vt_off, snap_off) = drive(false);
        let (trace_on, vt_on, snap_on) = drive(true);
        assert_eq!(trace_off, trace_on, "telemetry must not alter sim traces");
        assert_eq!(vt_off, vt_on);
        assert!(!snap_off.enabled);
        assert_eq!(snap_off.tasks_admitted, 0);
        assert_eq!(snap_off.poll_count, 0);
        assert!(snap_on.enabled);
        assert!(snap_on.is_sim);
        assert!(snap_on.is_reconciled());
        assert_eq!(snap_on.scopes_started, 1);
        assert_eq!(snap_on.scopes_completed, 1);
        assert_eq!(snap_on.live_scopes, 0);
        assert_eq!(snap_on.peak_scopes, 1);
        assert_eq!(snap_on.tasks_admitted, 2);
        assert_eq!(snap_on.tasks_completed, 2);
        assert_eq!(snap_on.tasks_failed, 0);
        assert_eq!(snap_on.tasks_cancelled, 0);
        assert_eq!(snap_on.live_tasks, 0);
        assert_eq!(snap_on.peak_tasks, 2);
        assert_eq!(snap_on.slots_reclaimed, 2);
        assert_eq!(snap_on.admission_stalls, 2); // failed ScopeBegin + ChannelWaitSend
        assert_eq!(snap_on.premature_reclaim_rejections, 1);
        assert_eq!(snap_on.outstanding_io_current, 0);
        assert_eq!(snap_on.outstanding_io_peak, 2);
        assert_eq!(snap_on.acks_total, 2);
        assert!(snap_on.poll_count >= 4);
        assert!(snap_on.wakeups >= 2);
        assert!(snap_on.reserved_bytes_peak > 0);
        assert_eq!(snap_on.reserved_bytes_live, 0);
        assert_eq!(snap_on.ready_depth_current, 0);
        assert_eq!(snap_on.timer_sleeps, 1);
        assert_eq!(snap_on.sim_time.elapsed_ns, 5_000_000);
        assert_eq!(snap_on.sim_time.wait_ns, 5_000_000);
        assert_eq!(snap_on.sim_time.timer_deadline_error.count, 1);
        assert_eq!(snap_on.sim_time.timer_deadline_error.max_ns, 0);
        assert_eq!(
            snap_on.wall_time,
            crate::TimeDomainMetrics::default(),
            "sim snapshots must keep native wall_time strictly zero"
        );
        let json = snap_on.to_json_string();
        assert!(json.contains("\"time_domain\":\"sim\""));
        assert!(json.contains("\"reconciled\":true"));
    }

    #[test]
    fn telemetry_reconciles_completed_failed_cancelled_and_live_tasks() {
        let mut s = Services::seeded(99);
        s.enable_telemetry(true);
        assert_eq!(s.channel_operation(Op::ScopeBeginMany as i64, 3), 0);
        let mid = s.telemetry_snapshot();
        assert_eq!(mid.tasks_admitted, 3);
        assert_eq!(mid.live_tasks, 3);
        assert!(mid.is_reconciled());

        // Task 0 completes normally, task 1 fails, task 2 is cancelled while waiting.
        assert_eq!(s.schedule(Op::ScopeTask, 1), 0);
        s.mark_current_task_failed();
        assert_eq!(s.schedule(Op::ScopeTask, 2), 0);
        assert_eq!(s.sleep_for(Op::ClockSleep, 10, 0), IO_PENDING);
        assert_eq!(s.schedule(Op::ScopeCancel, 2), 0);
        let after_cancel = s.telemetry_snapshot();
        assert_eq!(after_cancel.tasks_cancelled, 1);
        assert_eq!(after_cancel.live_tasks, 2);
        assert_eq!(after_cancel.cancellations_requested, 1);
        assert_eq!(after_cancel.cancellations_acked, 1);
        assert!(after_cancel.is_reconciled());

        assert_eq!(s.schedule(Op::ScopeEnd, 0), 0);
        let done = s.telemetry_snapshot();
        assert_eq!(done.tasks_admitted, 3);
        assert_eq!(done.tasks_completed, 1);
        assert_eq!(done.tasks_failed, 1);
        assert_eq!(done.tasks_cancelled, 1);
        assert_eq!(done.live_tasks, 0);
        assert_eq!(done.slots_reclaimed, 3);
        assert!(done.is_reconciled());
    }

    #[test]
    fn task_pool_and_native_telemetry_track_handles_and_wall_time() {
        let mut pool = TaskPool::with_telemetry(2, 64);
        assert_eq!(pool.capacity(), 2);
        pool.try_spawn_slot().unwrap();
        pool.try_spawn_slot().unwrap();
        assert!(pool.try_spawn_slot().is_err());
        pool.begin_io();
        assert!(pool.try_reclaim_scope().is_err());
        pool.ack_io_complete();
        pool.try_reclaim_scope().unwrap();
        let pt = pool.telemetry().unwrap();
        assert_eq!(pt.slots_admitted, 2);
        assert_eq!(pt.slots_reclaimed, 2);
        assert_eq!(pt.live_slots, 0);
        assert_eq!(pt.peak_slots, 2);
        assert_eq!(pt.admission_stalls, 1);
        assert_eq!(pt.reserved_bytes_live, 0);
        assert_eq!(pt.reserved_bytes_peak, 128);
        assert_eq!(pt.outstanding_io_current, 0);
        assert_eq!(pt.outstanding_io_peak, 1);
        assert_eq!(pt.io_acks, 1);
        assert_eq!(pt.premature_reclaim_rejections, 1);

        let mut table = FileTable::default();
        table.enable_telemetry(true);
        let sock = table.input(Op::NetUdpBind as i64, b"127.0.0.1:0", 0, 100);
        assert!(sock > 0);
        assert_eq!(table.telemetry_snapshot().handles_live, 1);
        assert_eq!(table.input(Op::NetClose as i64, &[], sock, 0), 0);
        let snap = table.telemetry_snapshot();
        assert!(!snap.is_sim);
        assert_eq!(snap.handles_acquired, 1);
        assert_eq!(snap.handles_released, 1);
        assert_eq!(snap.handles_live, 0);
        assert_eq!(snap.handles_peak, 1);
        assert_eq!(
            snap.sim_time,
            crate::TimeDomainMetrics::default(),
            "native snapshots must keep sim_time strictly zero"
        );
    }
}
