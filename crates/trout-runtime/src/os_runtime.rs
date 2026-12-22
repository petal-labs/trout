//! Real Non-Simulated OS Async Reactor (`OsRuntime`, zero `unsafe`, zero external crates).
//!
//! Shares the exact `TaskPool` completion-before-reclaim I/O guard, disjoint `StackPool::try_split`
//! subpools, and eager `try_join` sibling cancellation contract as `SimRuntime` (Spec v0.1 §7.2),
//! driving real non-blocking OS TCP sockets (`std::net::TcpStream`) against real wall-clock deadlines.

use crate::async_sim::{ContextResult, FetchErr, TaskPool};
use crate::pools::{PoolFull, StackPool, SubPool};
use std::io::{ErrorKind, Read, Write};
use std::net::{Shutdown, SocketAddr, TcpStream};
use std::thread;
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
        let deadline_at = started + deadline;

        let half = parent_pool.remaining() / 2;
        let Ok((mut p_prof, mut p_mem)) = parent_pool.try_split("os_prof", half, "os_mem", half)
        else {
            return (
                Err(FetchErr::PoolFull),
                self.build_trace(started, 0, 0, 0, false, true),
            );
        };

        if tasks.try_spawn_slot().is_err() || tasks.try_spawn_slot().is_err() {
            let _ = tasks.try_reclaim_scope();
            return (
                Err(FetchErr::PoolFull),
                self.build_trace(started, 0, 0, 0, false, true),
            );
        }

        let mut st_prof =
            OsChildMachine::new(0, format!("/users/{user_id}"), max_retries, deadline_at);
        let mut st_mem =
            OsChildMachine::new(1, format!("/memory/{user_id}"), max_retries, deadline_at);

        self.start_attempt(&mut st_prof, started, tasks, &mut p_prof);
        self.start_attempt(&mut st_mem, started, tasks, &mut p_mem);

        let mut retried_count = 0u32;
        let mut cancelled_requested = 0u32;
        let mut cancelled_acked = 0u32;
        let mut premature_reclaim_rejected = false;

        let outcome = loop {
            let now = Instant::now();
            self.poll_child(
                &mut st_prof,
                started,
                now,
                tasks,
                &mut p_prof,
                &mut retried_count,
                &mut cancelled_acked,
            );
            self.poll_child(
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

            thread::sleep(Duration::from_millis(2));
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
        match TcpStream::connect_timeout(&self.base_addr, Duration::from_millis(500)) {
            Ok(mut stream) => {
                if stream.set_nonblocking(true).is_err() {
                    child.result = Some(Err(FetchErr::NetFault("set_nonblocking_failed".into())));
                    child.state = OsChildState::Done;
                    return;
                }
                let req = format!(
                    "GET {} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n",
                    child.path
                );
                let _ = stream.write_all(req.as_bytes());
                self.open_sockets += 1;
                tasks.begin_io();
                child.io_in_flight = true;
                child.buf.clear();
                child.stream = Some(stream);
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
            if let Some(ref stream) = child.stream {
                let _ = stream.shutdown(Shutdown::Both);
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
                child.stream.take();
                child.io_in_flight = false;
                self.open_sockets = self.open_sockets.saturating_sub(1);
                tasks.ack_io_complete();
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
                    self.start_attempt(child, started, tasks, subpool);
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

                let mut tmp = [0u8; 512];
                let mut eof = false;
                let mut io_err: Option<String> = None;
                if let Some(ref mut stream) = child.stream {
                    loop {
                        match stream.read(&mut tmp) {
                            Ok(0) => {
                                eof = true;
                                break;
                            }
                            Ok(n) => child.buf.extend_from_slice(&tmp[..n]),
                            Err(e) if e.kind() == ErrorKind::WouldBlock => break,
                            Err(e) => {
                                io_err = Some(e.to_string());
                                break;
                            }
                        }
                    }
                }

                if let Some(err_str) = io_err {
                    child.stream.take();
                    child.io_in_flight = false;
                    self.open_sockets = self.open_sockets.saturating_sub(1);
                    tasks.ack_io_complete();
                    child.result = Some(Err(FetchErr::NetFault(err_str)));
                    child.state = OsChildState::Done;
                    return;
                }

                if !eof {
                    return;
                }

                // Completed OS read: drop socket & ack I/O before processing payload
                child.stream.take();
                child.io_in_flight = false;
                self.open_sockets = self.open_sockets.saturating_sub(1);
                tasks.ack_io_complete();

                let text = String::from_utf8_lossy(&child.buf).to_string();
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
    stream: Option<TcpStream>,
    buf: Vec<u8>,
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
            buf: Vec::new(),
            state: OsChildState::Done,
            result: None,
        }
    }

    fn is_terminal_and_acked(&self) -> bool {
        matches!(self.state, OsChildState::Done) && !self.io_in_flight
    }
}

/// Ensures `PoolFull` is used cleanly for split/spawn failures.
#[allow(dead_code)]
fn _assert_pool_full(_: PoolFull) {}
