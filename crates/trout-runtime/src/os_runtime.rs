//! Real Non-Simulated OS Async Reactor (`OsRuntime`).
//!
//! Shares the exact `TaskPool` completion-before-reclaim I/O guard, disjoint `StackPool::try_split`
//! subpools, and eager `try_join` sibling cancellation contract as `SimRuntime` (Spec v0.1 §7.2),
//! driving real non-blocking OS TCP sockets (`std::net::TcpStream`) against real wall-clock deadlines.

use crate::async_sim::{CompiledScopeOutcome, ContextResult, FetchErr, TaskPool};
use crate::pools::{StackPool, SubPool};
use crate::reactor::Reactor;
use std::net::SocketAddr;
mod compiled;
mod exchange;
use exchange::Exchange;
use std::time::{Duration, Instant};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OsTrace {
    pub elapsed_ms: u64,
    pub retried_count: u32,
    pub cancelled_requested: u32,
    pub cancelled_acked: u32,
    pub premature_reclaim_rejected: bool,
    pub reclaim_after_ack: bool,
    pub leaked_handles: usize,
    pub events: Vec<String>,
}

/// Real OS single-threaded cooperative async reactor using non-blocking TCP sockets.
#[derive(Debug)]
pub struct OsRuntime {
    base_addr: SocketAddr,
    open_sockets: usize,
    events: Vec<String>,
}

impl OsRuntime {
    pub fn new(base_addr: SocketAddr) -> Self {
        Self {
            base_addr,
            open_sockets: 0,
            events: Vec::new(),
        }
    }

    /// Executes `fetch_context` concurrently against a real OS TCP endpoint using:
    /// - Two disjoint child subpools via `parent_pool.try_split(...)`
    /// - Fixed-capacity `TaskPool` slots
    /// - Non-blocking `TcpStream` HTTP/1.1 requests with cooperative retry & wall-clock deadline
    /// - Eager `try_join` cancellation on first sibling error
    /// - Strict completion-before-reclaim (`TaskPool::try_reclaim_scope` only after OS cancel ack)
    pub fn run_fetch_context_os(
        &mut self,
        user_id: u64,
        max_retries: u32,
        deadline: Duration,
        tasks: &mut TaskPool,
        parent_pool: &mut StackPool,
    ) -> (Result<ContextResult, FetchErr>, OsTrace) {
        let started = Instant::now();
        let Some(deadline_at) = started.checked_add(deadline) else {
            return (
                Err(FetchErr::DeadlineExceeded),
                self.build_trace(started, 0, 0, 0, false, true),
            );
        };
        let mut reactor = match Reactor::new() {
            Ok(r) => r,
            Err(e) => {
                return (
                    Err(FetchErr::NetFault(e.to_string())),
                    self.build_trace(started, 0, 0, 0, false, true),
                );
            }
        };

        if tasks.remaining() < 2 {
            return (
                Err(FetchErr::PoolFull),
                self.build_trace(started, 0, 0, 0, false, true),
            );
        }
        let half = parent_pool.remaining() / 2;
        let Ok((mut p_prof, mut p_mem)) = parent_pool.try_split("os_prof", half, "os_mem", half)
        else {
            return (
                Err(FetchErr::PoolFull),
                self.build_trace(started, 0, 0, 0, false, true),
            );
        };

        for _ in 0..2 {
            tasks.try_spawn_slot().expect("two available task slots");
        }

        let mut st_prof =
            OsChildMachine::new(0, format!("/users/{user_id}"), max_retries, deadline_at);
        let mut st_mem =
            OsChildMachine::new(1, format!("/memory/{user_id}"), max_retries, deadline_at);

        self.start_attempt(&reactor, &mut st_prof, started, tasks, &mut p_prof);
        self.start_attempt(&reactor, &mut st_mem, started, tasks, &mut p_mem);

        let mut retried_count = 0u32;
        let mut cancelled_requested = 0u32;
        let mut cancelled_acked = 0u32;
        let mut premature_reclaim_rejected = false;

        let outcome = loop {
            let now = Instant::now();
            self.poll_child(
                &reactor,
                &mut st_prof,
                started,
                now,
                tasks,
                &mut p_prof,
                &mut retried_count,
                &mut cancelled_acked,
            );
            self.poll_child(
                &reactor,
                &mut st_mem,
                started,
                now,
                tasks,
                &mut p_mem,
                &mut retried_count,
                &mut cancelled_acked,
            );

            // Eager `try_join` cancellation on first sibling error (Spec §7.2)
            if let Some(Err(e)) = &st_prof.result
                && !st_mem.is_terminal_and_acked()
                && !st_mem.cancel_requested
            {
                let err_clone = e.clone();
                self.request_cancel(
                    &mut st_mem,
                    started,
                    tasks,
                    &mut cancelled_requested,
                    &mut premature_reclaim_rejected,
                );
                self.events.push(format!(
                    "t={}ms os_try_join eager-cancel sibling=1 due_to=0:{err_clone:?}",
                    started.elapsed().as_millis()
                ));
            }
            if let Some(Err(e)) = &st_mem.result
                && !st_prof.is_terminal_and_acked()
                && !st_prof.cancel_requested
            {
                let err_clone = e.clone();
                self.request_cancel(
                    &mut st_prof,
                    started,
                    tasks,
                    &mut cancelled_requested,
                    &mut premature_reclaim_rejected,
                );
                self.events.push(format!(
                    "t={}ms os_try_join eager-cancel sibling=0 due_to=1:{err_clone:?}",
                    started.elapsed().as_millis()
                ));
            }

            if st_prof.is_terminal_and_acked() && st_mem.is_terminal_and_acked() {
                match (&st_prof.result, &st_mem.result) {
                    (Some(Ok(p_body)), Some(Ok(m_body))) => {
                        break Ok(ContextResult {
                            profile: p_body.clone(),
                            memory: m_body.clone(),
                            fetched_at_ms: started.elapsed().as_millis() as u64,
                        });
                    }
                    (Some(Err(e)), _) if !matches!(e, FetchErr::Cancelled) => {
                        break Err(e.clone());
                    }
                    (_, Some(Err(e))) if !matches!(e, FetchErr::Cancelled) => {
                        break Err(e.clone());
                    }
                    (Some(Err(e)), _) => break Err(e.clone()),
                    (_, Some(Err(e))) => break Err(e.clone()),
                    _ => break Err(FetchErr::Cancelled),
                }
            }

            let wake = st_prof
                .next_wake(deadline_at)
                .min(st_mem.next_wake(deadline_at));
            if let Err(e) = reactor.wait(wake) {
                for child in [&mut st_prof, &mut st_mem] {
                    self.finish_io(child, tasks);
                }
                break Err(FetchErr::NetFault(e.to_string()));
            }
        };

        let reclaim_ok = tasks.try_reclaim_scope().is_ok();
        self.events.push(format!(
            "t={}ms os_scope_reclaim ok={} open_sockets={}",
            started.elapsed().as_millis(),
            reclaim_ok,
            self.open_sockets
        ));
        let trace = self.build_trace(
            started,
            retried_count,
            cancelled_requested,
            cancelled_acked,
            premature_reclaim_rejected,
            reclaim_ok,
        );
        (outcome, trace)
    }

    fn start_attempt(
        &mut self,
        reactor: &Reactor,
        child: &mut OsChildMachine,
        started: Instant,
        tasks: &mut TaskPool,
        subpool: &mut SubPool,
    ) {
        if subpool.try_alloc(child.path.len()).is_err() {
            child.result = Some(Err(FetchErr::PoolFull));
            child.state = OsChildState::Done;
            return;
        }
        match Exchange::start(
            reactor,
            self.base_addr,
            child.spawn_id,
            &child.path,
            subpool.remaining(),
        ) {
            Ok(exchange) => {
                self.open_sockets += 1;
                tasks.begin_io();
                child.io_in_flight = true;
                child.stream = Some(exchange);
                child.state = OsChildState::ReadingResp;
                self.events.push(format!(
                    "t={}ms spawn={} os_start_tcp path={} subpool={}",
                    started.elapsed().as_millis(),
                    child.spawn_id,
                    child.path,
                    subpool.id
                ));
            }
            Err(e) => {
                child.result = Some(Err(FetchErr::NetFault(format!("connect_failed:{e}"))));
                child.state = OsChildState::Done;
            }
        }
    }

    fn request_cancel(
        &mut self,
        child: &mut OsChildMachine,
        started: Instant,
        tasks: &mut TaskPool,
        cancelled_requested: &mut u32,
        premature_reclaim_rejected: &mut bool,
    ) {
        child.cancel_requested = true;
        *cancelled_requested += 1;
        if child.io_in_flight {
            // Prove TaskPool refuses premature scope reclaim while OS socket is still in flight!
            if tasks.try_reclaim_scope().is_err() {
                *premature_reclaim_rejected = true;
            }
            child.state = OsChildState::WaitingCancelAck;
            self.events.push(format!(
                "t={}ms spawn={} os_cancel_signaled path={}",
                started.elapsed().as_millis(),
                child.spawn_id,
                child.path
            ));
        } else {
            child.result = Some(Err(FetchErr::Cancelled));
            child.state = OsChildState::Done;
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn poll_child(
        &mut self,
        reactor: &Reactor,
        child: &mut OsChildMachine,
        started: Instant,
        now: Instant,
        tasks: &mut TaskPool,
        subpool: &mut SubPool,
        retried_count: &mut u32,
        cancelled_acked: &mut u32,
    ) {
        match child.state {
            OsChildState::Done => {}
            OsChildState::WaitingCancelAck => {
                // Close & release OS socket handle before acknowledging completion to TaskPool.
                self.finish_io(child, tasks);
                *cancelled_acked += 1;
                if child.result.is_none() {
                    child.result = Some(Err(FetchErr::Cancelled));
                }
                child.state = OsChildState::Done;
                self.events.push(format!(
                    "t={}ms spawn={} os_cancel_acked path={}",
                    started.elapsed().as_millis(),
                    child.spawn_id,
                    child.path
                ));
            }
            OsChildState::WaitingBackoff { wake_at } => {
                if now >= child.deadline_at {
                    child.result = Some(Err(FetchErr::DeadlineExceeded));
                    child.state = OsChildState::Done;
                } else if now >= wake_at {
                    self.start_attempt(reactor, child, started, tasks, subpool);
                }
            }
            OsChildState::ReadingResp => {
                if now >= child.deadline_at {
                    let mut dummy_req = 0;
                    let mut dummy_rej = false;
                    self.request_cancel(child, started, tasks, &mut dummy_req, &mut dummy_rej);
                    child.result = Some(Err(FetchErr::DeadlineExceeded));
                    self.events.push(format!(
                        "t={}ms spawn={} os_deadline_exceeded path={}",
                        started.elapsed().as_millis(),
                        child.spawn_id,
                        child.path
                    ));
                    return;
                }

                if !reactor.ready(child.spawn_id) {
                    return;
                }
                let response = child
                    .stream
                    .as_mut()
                    .expect("registered exchange")
                    .advance();
                if matches!(response, Ok(None)) {
                    return;
                }
                self.finish_io(child, tasks);
                let buf = match response {
                    Ok(Some(data)) => data,
                    Err(e) => {
                        child.result = Some(Err(FetchErr::NetFault(e.to_string())));
                        child.state = OsChildState::Done;
                        return;
                    }
                    Ok(None) => unreachable!(),
                };
                let text = String::from_utf8_lossy(&buf);
                let status_line = text.lines().next().unwrap_or("");
                let body = text
                    .split_once("\r\n\r\n")
                    .map(|(_, b)| b.to_string())
                    .unwrap_or_default();

                if status_line.contains(" 503 ") {
                    child.attempts_done += 1;
                    if child.attempts_done <= child.max_retries {
                        *retried_count += 1;
                        let backoff = Duration::from_millis(15 * (child.attempts_done as u64));
                        child.state = OsChildState::WaitingBackoff {
                            wake_at: Instant::now() + backoff,
                        };
                        self.events.push(format!(
                            "t={}ms spawn={} os_transient_503 retry={}",
                            started.elapsed().as_millis(),
                            child.spawn_id,
                            child.attempts_done
                        ));
                    } else {
                        child.result =
                            Some(Err(FetchErr::NetFault("503_retries_exhausted".into())));
                        child.state = OsChildState::Done;
                    }
                } else if status_line.contains(" 200 ") {
                    if subpool.try_alloc(body.len()).is_err() {
                        child.result = Some(Err(FetchErr::PoolFull));
                    } else {
                        child.result = Some(Ok(body));
                    }
                    child.state = OsChildState::Done;
                    self.events.push(format!(
                        "t={}ms spawn={} os_ok path={}",
                        started.elapsed().as_millis(),
                        child.spawn_id,
                        child.path
                    ));
                } else {
                    child.result = Some(Err(FetchErr::NetFault(format!("http:{status_line}"))));
                    child.state = OsChildState::Done;
                    self.events.push(format!(
                        "t={}ms spawn={} os_perm_err={} path={}",
                        started.elapsed().as_millis(),
                        child.spawn_id,
                        status_line,
                        child.path
                    ));
                }
            }
        }
    }

    fn finish_io(&mut self, child: &mut OsChildMachine, tasks: &mut TaskPool) {
        if child.stream.take().is_some() {
            self.open_sockets -= 1;
            child.io_in_flight = false;
            tasks.ack_io_complete();
        }
    }

    fn build_trace(
        &self,
        started: Instant,
        retried_count: u32,
        cancelled_requested: u32,
        cancelled_acked: u32,
        premature_reclaim_rejected: bool,
        reclaim_after_ack: bool,
    ) -> OsTrace {
        OsTrace {
            elapsed_ms: started.elapsed().as_millis() as u64,
            retried_count,
            cancelled_requested,
            cancelled_acked,
            premature_reclaim_rejected,
            reclaim_after_ack,
            leaked_handles: self.open_sockets,
            events: self.events.clone(),
        }
    }
}

#[derive(Debug, Clone, Copy)]
enum OsChildState {
    ReadingResp,
    WaitingBackoff { wake_at: Instant },
    WaitingCancelAck,
    Done,
}

#[derive(Debug)]
struct OsChildMachine {
    spawn_id: usize,
    path: String,
    max_retries: u32,
    attempts_done: u32,
    deadline_at: Instant,
    io_in_flight: bool,
    cancel_requested: bool,
    stream: Option<Exchange>,
    state: OsChildState,
    result: Option<Result<String, FetchErr>>,
}

impl OsChildMachine {
    fn new(spawn_id: usize, path: String, max_retries: u32, deadline_at: Instant) -> Self {
        Self {
            spawn_id,
            path,
            max_retries,
            attempts_done: 0,
            deadline_at,
            io_in_flight: false,
            cancel_requested: false,
            stream: None,
            state: OsChildState::Done,
            result: None,
        }
    }

    fn next_wake(&self, deadline: Instant) -> Instant {
        match self.state {
            OsChildState::WaitingCancelAck => Instant::now(),
            OsChildState::WaitingBackoff { wake_at } => deadline.min(wake_at),
            _ => deadline,
        }
    }

    fn is_terminal_and_acked(&self) -> bool {
        matches!(self.state, OsChildState::Done) && !self.io_in_flight
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn unavailable_task_slots_preserve_the_callers_pool_and_active_slots() {
        let mut tasks = TaskPool::fixed(1);
        tasks.try_spawn_slot().unwrap();
        let mut pool = StackPool::new(128);
        let mut runtime = OsRuntime::new(([127, 0, 0, 1], 0).into());
        let (result, _) =
            runtime.run_fetch_context_os(0, 0, Duration::from_millis(1), &mut tasks, &mut pool);
        assert_eq!(result, Err(FetchErr::PoolFull));
        assert_eq!(tasks.remaining(), 0);
        assert_eq!(pool.remaining(), 128);
    }
    #[test]
    fn refused_connections_notify_the_compiled_frame_before_its_deadline() {
        let port = SocketAddr::from(([127, 0, 0, 1], 0));
        let mut tasks = TaskPool::fixed(2);
        let mut error_event = false;
        let result = OsRuntime::new(port).drive_compiled_scope_os(
            Duration::from_millis(150),
            &mut tasks,
            &mut StackPool::new(32),
            |event, _, value| {
                if event == 0 {
                    [3, 1, 2, 16, 16]
                } else {
                    error_event = event == 2;
                    [2, value, 0, 0, 0]
                }
            },
        );
        assert!(error_event);
        assert_eq!(result.value, Err(-500));
        assert!(result.reclaim_after_ack);
        assert_eq!(tasks.remaining(), 2);
    }
}
