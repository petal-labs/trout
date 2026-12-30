//! Structured Stackless Async Runtime, Fixed-Capacity `TaskPool`, Completion-Before-Reclaim
//! I/O Guard, and `SimRuntime::seeded(seed)` Deterministic Simulation Testing (Spec v0.1 §7).

use crate::pools::{PoolFull, StackPool, SubPool};
use std::collections::BTreeMap;
use trout_core::JsonVal;

pub const SIM_SCHEDULER_VERSION: &str = "trout-sim-sched-0.1.0";
/// Trace compatibility version for deterministic cooperative budget yield events (`async.coop.yield`).
/// Programs without cooperative yields emit bit-identical `trout-sim-sched-0.1.0` traces.
pub const COOP_TRACE_VERSION: &str = "trout-coop-trace-1";

/// Deterministic SplitMix64 PRNG (zero external deps, bit-identical across all platforms).
#[derive(Debug, Clone)]
pub struct SimRng {
    state: u64,
}

impl SimRng {
    pub const fn seeded(seed: u64) -> Self {
        Self { state: seed }
    }

    pub fn next_u64(&mut self) -> u64 {
        self.state = self.state.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.state;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }

    pub fn range_u64(&mut self, lo: u64, hi: u64) -> u64 {
        if hi <= lo {
            return lo;
        }
        lo + (self.next_u64() % (hi - lo))
    }
}

pub use crate::task_pool::TaskPool;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FetchErr {
    PoolFull,
    DeadlineExceeded,
    NetFault(String),
    Cancelled,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ContextResult {
    pub profile: String,
    pub memory: String,
    pub fetched_at_ms: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SimEndpointRule {
    pub latency_ms: u64,
    pub transient_failures: u32,
    pub permanent_error: Option<String>,
    pub payload: String,
    pub cancel_ack_delay_ms: u64,
}

/// Result of driving a compiled Trout stackless `async scope` `FutureFrame` through `SimRuntime` or `OsRuntime`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompiledScopeOutcome {
    pub value: Result<i64, i64>,
    pub elapsed_ms: u64,
    pub premature_reclaim_rejected: bool,
    pub reclaim_after_ack: bool,
    pub cancelled_child: Option<usize>,
    pub cancelled_acked: u32,
    pub subpool_budgets: (usize, usize),
    pub events: Vec<String>,
}

/// Deterministic simulation trace recording every scheduler event for bit-identical replay.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SimTrace {
    pub seed: u64,
    pub scheduler_version: String,
    pub elapsed_virtual_ms: u64,
    pub retried_count: u32,
    pub cancelled_requested: u32,
    pub cancelled_acked: u32,
    pub reclaim_after_ack: bool,
    pub leaked_handles: usize,
    pub outcome: String,
    pub events: Vec<String>,
}

impl SimTrace {
    pub fn to_json(&self) -> JsonVal {
        let mut o = BTreeMap::new();
        o.insert("seed".into(), JsonVal::Int(self.seed as i128));
        o.insert(
            "scheduler_version".into(),
            JsonVal::Str(self.scheduler_version.clone()),
        );
        o.insert(
            "elapsed_virtual_ms".into(),
            JsonVal::Int(self.elapsed_virtual_ms as i128),
        );
        o.insert(
            "retried_count".into(),
            JsonVal::Int(self.retried_count as i128),
        );
        o.insert(
            "cancelled_requested".into(),
            JsonVal::Int(self.cancelled_requested as i128),
        );
        o.insert(
            "cancelled_acked".into(),
            JsonVal::Int(self.cancelled_acked as i128),
        );
        o.insert(
            "reclaim_after_ack".into(),
            JsonVal::Bool(self.reclaim_after_ack),
        );
        o.insert(
            "leaked_handles".into(),
            JsonVal::Int(self.leaked_handles as i128),
        );
        o.insert("outcome".into(), JsonVal::Str(self.outcome.clone()));
        o.insert(
            "events".into(),
            JsonVal::Array(self.events.iter().cloned().map(JsonVal::Str).collect()),
        );
        JsonVal::Object(o)
    }
}

/// Deterministic single-threaded simulation runtime (`SimRuntime::seeded`) handling
/// `Async`, `Clock`, `Rand`, and `Net` effects with zero wall-clock sleeps.
#[derive(Debug)]
pub struct SimRuntime {
    files: crate::standard_io::FileTable,
    seed: u64,
    rules: BTreeMap<String, SimEndpointRule>,
    open_sockets: usize,
    events: Vec<String>,
}

impl SimRuntime {
    pub fn files_mut(&mut self) -> &mut crate::standard_io::FileTable {
        &mut self.files
    }

    pub fn enable_telemetry(&mut self, enabled: bool) {
        self.files.enable_telemetry(enabled);
    }

    pub fn telemetry_snapshot(&self) -> crate::telemetry::TelemetrySnapshot {
        self.files.telemetry_snapshot()
    }

    /// Configures deterministic cooperative execution budgets for this simulated runtime.
    pub fn set_coop_config(&mut self, cfg: crate::services::CoopConfig) -> bool {
        if crate::services::CoopConfig::validate(
            cfg.task_budget,
            cfg.max_consecutive_polls,
            cfg.reactor_cadence,
        )
        .is_none()
        {
            return false;
        }
        self.files.services.coop.enabled = true;
        self.files.services.coop.config = cfg;
        self.files.services.coop.consecutive_polls = 0;
        self.files.services.coop.polls_since_reactor = 0;
        self.files.services.coop.inherited_remaining = None;
        true
    }

    /// Explicitly disables cooperative budget enforcement on this simulated runtime.
    pub fn disable_coop_budget(&mut self) {
        self.files.services.coop.enabled = false;
        self.files.services.coop.consecutive_polls = 0;
        self.files.services.coop.polls_since_reactor = 0;
        self.files.services.coop.inherited_remaining = None;
    }

    /// Returns the active cooperative configuration (`None` if disabled).
    pub fn coop_config(&self) -> Option<crate::services::CoopConfig> {
        self.files
            .services
            .coop
            .enabled
            .then_some(self.files.services.coop.config)
    }

    pub fn seeded(seed: u64) -> Self {
        Self {
            files: crate::standard_io::FileTable::seeded(seed),
            seed,
            rules: BTreeMap::new(),
            open_sockets: 0,
            events: Vec::new(),
        }
    }

    /// Ordered virtual service events for comparing independent interpreted runs.
    pub fn service_trace(&self) -> &[String] {
        &self.files.services.trace
    }

    pub fn now_ms(&self) -> u64 {
        self.files
            .services
            .virtual_time
            .as_millis()
            .try_into()
            .unwrap_or(u64::MAX)
    }

    pub fn configure_endpoint(&mut self, path: impl Into<String>, rule: SimEndpointRule) {
        self.rules.insert(path.into(), rule);
    }

    /// Executes Benchmark 4 (`fetch_context`) using two disjoint subpools (`p.try_split`),
    /// fixed-capacity `TaskPool`, cooperative retry with backoff, eager `try_join` sibling
    /// cancellation, and strict completion-before-reclaim I/O acknowledgement.
    pub fn run_fetch_context_sim(
        &mut self,
        user_id: u64,
        max_retries: u32,
        deadline_ms: u64,
        tasks: &mut TaskPool,
        parent_pool: &mut StackPool,
    ) -> (Result<ContextResult, FetchErr>, SimTrace) {
        let half = parent_pool.remaining() / 2;
        let split = parent_pool.try_split("p_prof", half, "p_mem", half);
        let (mut p_prof, mut p_mem) = match split {
            Ok(pair) => pair,
            Err(PoolFull) => {
                return (
                    Err(FetchErr::PoolFull),
                    self.build_trace(0, 0, 0, true, "Err(PoolFull)"),
                );
            }
        };

        if tasks.try_spawn_slot().is_err() || tasks.try_spawn_slot().is_err() {
            let _ = tasks.try_reclaim_scope();
            return (
                Err(FetchErr::PoolFull),
                self.build_trace(0, 0, 0, true, "Err(PoolFull)"),
            );
        }

        let prof_path = format!("/users/{user_id}");
        let mem_path = format!("/memory/{user_id}");

        let mut st_prof =
            ChildHttpMachine::new(0, prof_path, max_retries, self.now_ms(), deadline_ms);
        let mut st_mem =
            ChildHttpMachine::new(1, mem_path, max_retries, self.now_ms(), deadline_ms);

        // Start both child HTTP requests concurrently in disjoint subpools
        self.start_attempt(&mut st_prof, tasks, &mut p_prof);
        self.start_attempt(&mut st_mem, tasks, &mut p_mem);

        let mut retried_count = 0u32;
        let mut cancelled_requested = 0u32;
        let mut cancelled_acked = 0u32;

        // Deterministic event-driven cooperative tick loop (eager `try_join` cancellation!)
        let outcome = loop {
            let next_t = [st_prof.next_wakeup_ms(), st_mem.next_wakeup_ms()]
                .into_iter()
                .flatten()
                .min();
            let Some(t) = next_t else {
                break Err(FetchErr::DeadlineExceeded);
            };
            self.files.services.virtual_time = self
                .files
                .services
                .virtual_time
                .max(std::time::Duration::from_millis(t));

            // Deterministic poll order: lowest spawn_id (0 = prof, 1 = mem) breaks ties!
            self.step_child(
                &mut st_prof,
                tasks,
                &mut p_prof,
                &mut retried_count,
                &mut cancelled_acked,
            );
            self.step_child(
                &mut st_mem,
                tasks,
                &mut p_mem,
                &mut retried_count,
                &mut cancelled_acked,
            );

            // Eager cancellation on first sibling Err (Spec §7.2 `try_join`)
            if let Some(Err(e)) = &st_prof.result
                && !st_mem.is_terminal_and_acked()
                && !st_mem.cancel_requested
            {
                let err_clone = e.clone();
                self.request_cancel(&mut st_mem, &mut cancelled_requested);
                self.events.push(format!(
                    "t={}ms try_join eager-cancel sibling=1 due_to=0:{err_clone:?}",
                    self.now_ms()
                ));
            }
            if let Some(Err(e)) = &st_mem.result
                && !st_prof.is_terminal_and_acked()
                && !st_prof.cancel_requested
            {
                let err_clone = e.clone();
                self.request_cancel(&mut st_prof, &mut cancelled_requested);
                self.events.push(format!(
                    "t={}ms try_join eager-cancel sibling=0 due_to=1:{err_clone:?}",
                    self.now_ms()
                ));
            }

            if st_prof.is_terminal_and_acked() && st_mem.is_terminal_and_acked() {
                match (&st_prof.result, &st_mem.result) {
                    (Some(Ok(p_body)), Some(Ok(m_body))) => {
                        break Ok(ContextResult {
                            profile: p_body.clone(),
                            memory: m_body.clone(),
                            fetched_at_ms: self.now_ms(),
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
        };

        // Enforce Completion-Before-Reclaim invariant before releasing TaskPool & subpools!
        let reclaim_ok = tasks.try_reclaim_scope().is_ok();
        let outcome_str = match &outcome {
            Ok(ctx) => format!(
                "Ok(profile={},memory={},t={})",
                ctx.profile, ctx.memory, ctx.fetched_at_ms
            ),
            Err(e) => format!("Err({e:?})"),
        };
        self.events.push(format!(
            "t={}ms scope_reclaim ok={} open_sockets={}",
            self.now_ms(),
            reclaim_ok,
            self.open_sockets
        ));

        let trace = self.build_trace(
            retried_count,
            cancelled_requested,
            cancelled_acked,
            reclaim_ok,
            &outcome_str,
        );
        (outcome, trace)
    }

    /// Drives a compiled Trout stackless `async scope` `FutureFrame` state machine
    /// (`step(ev_kind, ev_child, ev_val) -> [i64; 5]`) on the deterministic virtual-clock
    /// `SimRuntime`, bridging compiled MIR/Cranelift/LLVM O3 coroutines directly with
    /// `StackPool::try_split`, fixed-capacity `TaskPool`, eager `try_join` cancellation,
    /// and strict completion-before-reclaim I/O verification.
    pub fn drive_compiled_scope<F>(
        &mut self,
        tasks: &mut TaskPool,
        parent_pool: &mut StackPool,
        child_specs: [(u64, Result<i64, i64>, u64); 2],
        mut step: F,
    ) -> CompiledScopeOutcome
    where
        F: FnMut(i64, i64, i64) -> [i64; 5],
    {
        const EV_START: i64 = 0;
        const EV_CHILD_OK: i64 = 1;
        const EV_CHILD_ERR: i64 = 2;
        const EV_CANCEL_ACK: i64 = 3;
        const POLL_READY_OK: i64 = 1;
        const POLL_READY_ERR: i64 = 2;
        const POLL_SPAWN_PAIR: i64 = 3;
        const POLL_CANCEL_CHILD: i64 = 4;

        let mut events = Vec::new();
        let cmd = step(EV_START, 0, 0);
        if cmd[0] == POLL_READY_ERR {
            events.push(format!(
                "t={}ms compiled_scope_early_err={}",
                self.now_ms(),
                cmd[1]
            ));
            return CompiledScopeOutcome {
                value: Err(cmd[1]),
                elapsed_ms: self.now_ms(),
                premature_reclaim_rejected: false,
                reclaim_after_ack: true,
                cancelled_child: None,
                cancelled_acked: 0,
                subpool_budgets: (0, 0),
                events,
            };
        }
        if cmd[0] != POLL_SPAWN_PAIR {
            return CompiledScopeOutcome {
                value: if cmd[0] == POLL_READY_OK {
                    Ok(cmd[1])
                } else {
                    Err(-103)
                },
                elapsed_ms: self.now_ms(),
                premature_reclaim_rejected: false,
                reclaim_after_ack: true,
                cancelled_child: None,
                cancelled_acked: 0,
                subpool_budgets: (0, 0),
                events,
            };
        }

        let arg0 = cmd[1];
        let arg1 = cmd[2];
        let bud0 = cmd[3].max(0) as usize;
        let bud1 = cmd[4].max(0) as usize;
        if parent_pool
            .try_split("scope_a", bud0, "scope_b", bud1)
            .is_err()
        {
            return CompiledScopeOutcome {
                value: Err(-101),
                elapsed_ms: self.now_ms(),
                premature_reclaim_rejected: false,
                reclaim_after_ack: true,
                cancelled_child: None,
                cancelled_acked: 0,
                subpool_budgets: (bud0, bud1),
                events,
            };
        }
        if tasks.try_spawn_slot().is_err() || tasks.try_spawn_slot().is_err() {
            let _ = tasks.try_reclaim_scope();
            return CompiledScopeOutcome {
                value: Err(-101),
                elapsed_ms: self.now_ms(),
                premature_reclaim_rejected: false,
                reclaim_after_ack: true,
                cancelled_child: None,
                cancelled_acked: 0,
                subpool_budgets: (bud0, bud1),
                events,
            };
        }

        #[derive(Clone, Copy)]
        enum SimSlotState {
            WaitingIo(u64),
            WaitingCancelAck(u64),
            Done,
        }

        tasks.begin_io();
        tasks.begin_io();
        let j0 = self.files.services.rng.range_u64(0, 3);
        let j1 = self.files.services.rng.range_u64(0, 3);
        let mut slots = [
            SimSlotState::WaitingIo(self.now_ms() + child_specs[0].0 + j0),
            SimSlotState::WaitingIo(self.now_ms() + child_specs[1].0 + j1),
        ];
        events.push(format!(
            "t={}ms compiled_spawn arg0={arg0} arg1={arg1} budgets=({bud0},{bud1})",
            self.now_ms()
        ));

        let mut premature_reclaim_rejected = false;
        let mut cancelled_child = None;
        let mut cancelled_acked = 0u32;

        let final_val = loop {
            let next_t = slots
                .iter()
                .filter_map(|s| match *s {
                    SimSlotState::WaitingIo(t) | SimSlotState::WaitingCancelAck(t) => Some(t),
                    SimSlotState::Done => None,
                })
                .min();
            let Some(t) = next_t else {
                break Err(-104);
            };
            self.files.services.virtual_time = self
                .files
                .services
                .virtual_time
                .max(std::time::Duration::from_millis(t));

            let mut completed: Option<Result<i64, i64>> = None;
            for i in 0..2 {
                let ev = match slots[i] {
                    SimSlotState::WaitingIo(fin) if self.now_ms() >= fin => {
                        slots[i] = SimSlotState::Done;
                        tasks.ack_io_complete();
                        match child_specs[i].1 {
                            Ok(v) => Some((EV_CHILD_OK, v)),
                            Err(e) => Some((EV_CHILD_ERR, e)),
                        }
                    }
                    SimSlotState::WaitingCancelAck(ack_t) if self.now_ms() >= ack_t => {
                        slots[i] = SimSlotState::Done;
                        tasks.ack_io_complete();
                        cancelled_acked += 1;
                        events.push(format!(
                            "t={}ms compiled_cancel_acked child={i}",
                            self.now_ms()
                        ));
                        Some((EV_CANCEL_ACK, 0))
                    }
                    _ => None,
                };
                if let Some((ev_kind, ev_val)) = ev {
                    let resp = step(ev_kind, i as i64, ev_val);
                    match resp[0] {
                        POLL_READY_OK => {
                            completed = Some(Ok(resp[1]));
                            break;
                        }
                        POLL_READY_ERR => {
                            completed = Some(Err(resp[1]));
                            break;
                        }
                        POLL_CANCEL_CHILD => {
                            let target = resp[1] as usize;
                            cancelled_child = Some(target);
                            if tasks.try_reclaim_scope().is_err() {
                                premature_reclaim_rejected = true;
                            }
                            if let SimSlotState::WaitingIo(_) = slots[target] {
                                let ack_at = self.now_ms() + child_specs[target].2;
                                slots[target] = SimSlotState::WaitingCancelAck(ack_at);
                                events.push(format!(
                                    "t={}ms compiled_eager_cancel target={target} root_err={} ack_at={ack_at}ms",
                                    self.now_ms(), resp[2]
                                ));
                            }
                        }
                        _ => {}
                    }
                }
            }
            if let Some(res) = completed {
                break res;
            }
        };

        let reclaim_after_ack = tasks.try_reclaim_scope().is_ok();
        events.push(format!(
            "t={}ms compiled_scope_reclaim ok={reclaim_after_ack} outcome={final_val:?}",
            self.now_ms()
        ));
        CompiledScopeOutcome {
            value: final_val,
            elapsed_ms: self.now_ms(),
            premature_reclaim_rejected,
            reclaim_after_ack,
            cancelled_child,
            cancelled_acked,
            subpool_budgets: (bud0, bud1),
            events,
        }
    }

    fn start_attempt(
        &mut self,
        child: &mut ChildHttpMachine,
        tasks: &mut TaskPool,
        subpool: &mut SubPool,
    ) {
        if subpool.try_alloc(child.path.len()).is_err() {
            child.result = Some(Err(FetchErr::PoolFull));
            child.state = ChildState::Done;
            return;
        }
        let jitter = self.files.services.rng.range_u64(0, 5);
        let lat = self
            .rules
            .get(&child.path)
            .map(|r| r.latency_ms)
            .unwrap_or(10);
        let finish_t = self.now_ms() + lat + jitter;
        self.open_sockets += 1;
        tasks.begin_io();
        child.io_in_flight = true;
        child.state = ChildState::WaitingIo {
            finish_ms: finish_t,
        };
        self.events.push(format!(
            "t={}ms spawn={} start_http path={} subpool={} eta={}ms",
            self.now_ms(),
            child.spawn_id,
            child.path,
            subpool.id,
            finish_t
        ));
    }

    fn request_cancel(&mut self, child: &mut ChildHttpMachine, cancelled_requested: &mut u32) {
        child.cancel_requested = true;
        *cancelled_requested += 1;
        if child.io_in_flight {
            let ack_delay = self
                .rules
                .get(&child.path)
                .map(|r| r.cancel_ack_delay_ms)
                .unwrap_or(5);
            child.state = ChildState::WaitingCancelAck {
                ack_ms: self.now_ms() + ack_delay,
            };
        } else {
            child.result = Some(Err(FetchErr::Cancelled));
            child.state = ChildState::Done;
        }
    }

    fn step_child(
        &mut self,
        child: &mut ChildHttpMachine,
        tasks: &mut TaskPool,
        subpool: &mut SubPool,
        retried_count: &mut u32,
        cancelled_acked: &mut u32,
    ) {
        match child.state {
            ChildState::Done => {}
            ChildState::WaitingCancelAck { ack_ms } => {
                if self.now_ms() >= ack_ms {
                    child.io_in_flight = false;
                    self.open_sockets = self.open_sockets.saturating_sub(1);
                    tasks.ack_io_complete();
                    *cancelled_acked += 1;
                    child.result = Some(Err(FetchErr::Cancelled));
                    child.state = ChildState::Done;
                    self.events.push(format!(
                        "t={}ms spawn={} cancel_acked path={}",
                        self.now_ms(),
                        child.spawn_id,
                        child.path
                    ));
                }
            }
            ChildState::WaitingBackoff { wake_ms } => {
                if self.now_ms() >= child.deadline_ms {
                    child.result = Some(Err(FetchErr::DeadlineExceeded));
                    child.state = ChildState::Done;
                } else if self.now_ms() >= wake_ms {
                    self.start_attempt(child, tasks, subpool);
                }
            }
            ChildState::WaitingIo { finish_ms } => {
                if self.now_ms() >= child.deadline_ms && child.deadline_ms < finish_ms {
                    // Request cooperative cancel on deadline exceeded
                    let mut dummy = 0;
                    self.request_cancel(child, &mut dummy);
                    child.result = Some(Err(FetchErr::DeadlineExceeded));
                    self.events.push(format!(
                        "t={}ms spawn={} deadline_exceeded path={}",
                        self.now_ms(),
                        child.spawn_id,
                        child.path
                    ));
                    return;
                }
                if self.now_ms() >= finish_ms {
                    child.io_in_flight = false;
                    self.open_sockets = self.open_sockets.saturating_sub(1);
                    tasks.ack_io_complete();

                    let rule = self.rules.get(&child.path).cloned();
                    if let Some(r) = rule {
                        if let Some(perm) = r.permanent_error {
                            child.result = Some(Err(FetchErr::NetFault(perm.clone())));
                            child.state = ChildState::Done;
                            self.events.push(format!(
                                "t={}ms spawn={} perm_err={} path={}",
                                self.now_ms(),
                                child.spawn_id,
                                perm,
                                child.path
                            ));
                            return;
                        }
                        if child.attempts_done < r.transient_failures {
                            child.attempts_done += 1;
                            if child.attempts_done <= child.max_retries {
                                *retried_count += 1;
                                let backoff = 25 * (child.attempts_done as u64);
                                child.state = ChildState::WaitingBackoff {
                                    wake_ms: self.now_ms() + backoff,
                                };
                                self.events.push(format!(
                                    "t={}ms spawn={} transient_fail retry={} backoff={}ms",
                                    self.now_ms(),
                                    child.spawn_id,
                                    child.attempts_done,
                                    backoff
                                ));
                                return;
                            }
                            child.result =
                                Some(Err(FetchErr::NetFault("retries_exhausted".into())));
                            child.state = ChildState::Done;
                            return;
                        }
                        if subpool.try_alloc(r.payload.len()).is_err() {
                            child.result = Some(Err(FetchErr::PoolFull));
                            child.state = ChildState::Done;
                            return;
                        }
                        child.result = Some(Ok(r.payload.clone()));
                        child.state = ChildState::Done;
                        self.events.push(format!(
                            "t={}ms spawn={} ok path={}",
                            self.now_ms(),
                            child.spawn_id,
                            child.path
                        ));
                    } else {
                        child.result = Some(Ok(format!("default:{}", child.path)));
                        child.state = ChildState::Done;
                    }
                }
            }
        }
    }

    fn build_trace(
        &self,
        retried_count: u32,
        cancelled_requested: u32,
        cancelled_acked: u32,
        reclaim_after_ack: bool,
        outcome: &str,
    ) -> SimTrace {
        SimTrace {
            seed: self.seed,
            scheduler_version: SIM_SCHEDULER_VERSION.to_string(),
            elapsed_virtual_ms: self.now_ms(),
            retried_count,
            cancelled_requested,
            cancelled_acked,
            reclaim_after_ack,
            leaked_handles: self.open_sockets,
            outcome: outcome.to_string(),
            events: self.events.clone(),
        }
    }
}

#[derive(Debug, Clone, Copy)]
enum ChildState {
    WaitingIo { finish_ms: u64 },
    WaitingBackoff { wake_ms: u64 },
    WaitingCancelAck { ack_ms: u64 },
    Done,
}

#[derive(Debug)]
struct ChildHttpMachine {
    spawn_id: usize,
    path: String,
    max_retries: u32,
    attempts_done: u32,
    deadline_ms: u64,
    io_in_flight: bool,
    cancel_requested: bool,
    state: ChildState,
    result: Option<Result<String, FetchErr>>,
}

impl ChildHttpMachine {
    fn new(
        spawn_id: usize,
        path: String,
        max_retries: u32,
        start_ms: u64,
        deadline_ms: u64,
    ) -> Self {
        Self {
            spawn_id,
            path,
            max_retries,
            attempts_done: 0,
            deadline_ms: start_ms.saturating_add(deadline_ms),
            io_in_flight: false,
            cancel_requested: false,
            state: ChildState::Done,
            result: None,
        }
    }

    fn next_wakeup_ms(&self) -> Option<u64> {
        match self.state {
            ChildState::WaitingIo { finish_ms } => Some(finish_ms.min(self.deadline_ms)),
            ChildState::WaitingBackoff { wake_ms } => Some(wake_ms.min(self.deadline_ms)),
            ChildState::WaitingCancelAck { ack_ms } => Some(ack_ms),
            ChildState::Done => None,
        }
    }

    fn is_terminal_and_acked(&self) -> bool {
        matches!(self.state, ChildState::Done) && !self.io_in_flight
    }
}

/// Runs the canonical Benchmark 4 simulation scenario (retry + eager sibling cancellation +
/// I/O cancel acknowledgement before reclaim + zero handle leaks) under `seed`.
pub fn run_canonical_planner_sim(seed: u64) -> (Result<ContextResult, FetchErr>, SimTrace) {
    let mut sim = SimRuntime::seeded(seed);
    // Profile experiences 1 transient failure, retries after 25ms, then succeeds;
    // Memory hits a permanent 503 after 80ms, triggering eager cancellation if profile is still running,
    // OR profile completes a retry then memory fails -> exercises BOTH retry AND cancellation cleanup!
    sim.configure_endpoint(
        "/users/42",
        SimEndpointRule {
            latency_ms: 40,
            transient_failures: 1,
            permanent_error: None,
            payload: "{\"user\":42,\"name\":\"Ada\"}".into(),
            cancel_ack_delay_ms: 8,
        },
    );
    sim.configure_endpoint(
        "/memory/42",
        SimEndpointRule {
            latency_ms: 75,
            transient_failures: 0,
            permanent_error: Some("503_upstream_unavailable".into()),
            payload: String::new(),
            cancel_ack_delay_ms: 6,
        },
    );
    let mut parent_pool = StackPool::new(4096);
    let mut tasks = TaskPool::fixed(8);
    sim.run_fetch_context_sim(42, 2, 500, &mut tasks, &mut parent_pool)
}
