//! Opt-in persistent multithreaded executor for independently owned CPU/sync tasks (#234).
//!
//! Design invariants:
//! - Lazy worker creation: constructing an executor spawns 0 OS threads until the first
//!   submitted job or explicit `warm_up()`. Default single-threaded programs never construct
//!   an executor and spawn 0 threads.
//! - Fixed bounded worker count (`1 ..= MAX_EXECUTOR_WORKERS`) and bounded per-worker queues
//!   (`1 ..= MAX_EXECUTOR_QUEUE`). Saturated queues reject immediately with `EXEC_ERR_QUEUE_FULL`
//!   without spawning overflow threads or blocking the scheduler thread.
//! - No global lock across job execution: each worker owns its own `Mutex<WorkerQueue>` +
//!   `Condvar`, pops one job, unlocks, and executes the compiled worker frame lock-free.
//! - Atomic job state transitions (`QUEUED -> RUNNING -> COMPLETED` or `QUEUED -> CANCELLED`)
//!   guarantee no two workers ever poll the same frame and no frame is reclaimed while a worker
//!   is still running it (completion-before-reclaim).
//! - Owner-directed wakeup (`OwnerWake`): combines a `Condvar` (for timer/compute waits) with
//!   an optional `WakeSink` trigger (`mio::Waker`) that interrupts an idle OS reactor
//!   (`epoll`/`kqueue`/IOCP) with zero busy polling and zero lost wakeups.
//! - Deterministic simulation (`SimRuntime`): spawns 0 OS threads and executes jobs
//!   deterministically on the calling thread with bit-identical traces.

use crate::services::ExecBridge;
#[cfg(not(target_family = "wasm"))]
use crate::services::WakeSink;
use crate::task_pool::RingBuf;
use crate::threads::Registry;
#[cfg(not(target_family = "wasm"))]
use crate::threads::run_with_worker_registry;
use std::collections::{BTreeMap, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
#[cfg(not(target_family = "wasm"))]
use std::thread::JoinHandle;
#[cfg(not(target_family = "wasm"))]
use std::time::Instant;

/// Upper bound on persistent OS workers in a single executor.
pub const MAX_EXECUTOR_WORKERS: usize = 256;
/// Upper bound on total queued jobs across an executor's bounded queues.
pub const MAX_EXECUTOR_QUEUE: usize = 65_536;
/// Explicit native OS stack size per persistent worker thread (2 MiB).
pub const EXECUTOR_WORKER_STACK_BYTES: usize = 2 * 1024 * 1024;

/// Status/error codes shared with `std::task::ExecutorError` and runtime ops.
pub const EXEC_ERR_INVALID: i64 = -1;
pub const EXEC_ERR_UNSUPPORTED: i64 = -4;
pub const EXEC_ERR_QUEUE_FULL: i64 = -5;
pub const EXEC_ERR_CLOSED: i64 = -6;
pub const EXEC_ERR_SPAWN_FAILED: i64 = -7;

/// Query selectors for `Op::ExecutorQuery`.
pub const EXEC_QUERY_WORKERS: i64 = 0;
pub const EXEC_QUERY_ACTIVE_WORKERS: i64 = 1;
pub const EXEC_QUERY_QUEUE_CAP: i64 = 2;
pub const EXEC_QUERY_QUEUED: i64 = 3;
pub const EXEC_QUERY_INFLIGHT: i64 = 4;
pub const EXEC_QUERY_IS_CLOSED: i64 = 5;
pub const EXEC_QUERY_COMPLETED: i64 = 6;
pub const EXEC_QUERY_QUEUE_FULL_COUNT: i64 = 7;

const STATE_QUEUED: u8 = 1;
const STATE_RUNNING: u8 = 2;
const STATE_COMPLETED: u8 = 3;
const STATE_CANCELLED: u8 = 4;

/// Outcome value returned by `__trout_tg_poll_<N>` (`TG_OK = 1`, `TG_ERR = 2`).
pub const EXEC_OUTCOME_OK: i64 = 1;
pub const EXEC_OUTCOME_ERR: i64 = 2;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ExecutorConfig {
    pub workers: usize,
    pub queue_capacity: usize,
}

impl ExecutorConfig {
    pub fn validate(workers: i64, queue_capacity: i64) -> Result<Self, i64> {
        let Ok(w) = usize::try_from(workers) else {
            return Err(EXEC_ERR_INVALID);
        };
        let Ok(q) = usize::try_from(queue_capacity) else {
            return Err(EXEC_ERR_INVALID);
        };
        if w == 0 || w > MAX_EXECUTOR_WORKERS || q == 0 || q > MAX_EXECUTOR_QUEUE {
            return Err(EXEC_ERR_INVALID);
        }
        Ok(Self {
            workers: w,
            queue_capacity: q,
        })
    }
}

/// Per-job atomic lifecycle token ensuring exclusive frame ownership and race-free cancellation.
#[derive(Debug)]
pub(crate) struct JobToken {
    state: AtomicU8,
}

impl JobToken {
    fn new() -> Self {
        Self {
            state: AtomicU8::new(STATE_QUEUED),
        }
    }

    /// Worker claims exclusive ownership to execute the frame.
    fn try_start(&self) -> bool {
        self.state
            .compare_exchange(
                STATE_QUEUED,
                STATE_RUNNING,
                Ordering::AcqRel,
                Ordering::Acquire,
            )
            .is_ok()
    }

    /// Owner attempts to cancel before a worker starts executing the job.
    fn try_cancel_before_run(&self) -> bool {
        self.state
            .compare_exchange(
                STATE_QUEUED,
                STATE_CANCELLED,
                Ordering::AcqRel,
                Ordering::Acquire,
            )
            .is_ok()
    }

    /// Worker marks the frame completed after all frame writes are visible.
    fn mark_completed(&self) {
        self.state.store(STATE_COMPLETED, Ordering::Release);
    }

    fn state(&self) -> u8 {
        self.state.load(Ordering::Acquire)
    }
}

struct OwnerWakeInner {
    completions: VecDeque<(i64, i64)>,
    notified: bool,
    reactor_wake: Option<Arc<dyn Fn() + Send + Sync>>,
}

/// Owner-directed completion queue and coalesced wakeup primitive.
/// Supports both direct `Condvar` waiting and interrupting an idle `mio::Poll` reactor.
pub(crate) struct OwnerWake {
    inner: Mutex<OwnerWakeInner>,
    cv: Condvar,
}

impl std::fmt::Debug for OwnerWake {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OwnerWake").finish_non_exhaustive()
    }
}

impl OwnerWake {
    pub(crate) fn new() -> Self {
        Self {
            inner: Mutex::new(OwnerWakeInner {
                completions: VecDeque::new(),
                notified: false,
                reactor_wake: None,
            }),
            cv: Condvar::new(),
        }
    }

    pub(crate) fn push_completion(&self, slot_id: i64, outcome: i64) {
        let reactor_wake = {
            let mut g = self.inner.lock().unwrap();
            g.completions.push_back((slot_id, outcome));
            g.notified = true;
            g.reactor_wake.clone()
        };
        self.cv.notify_one();
        if let Some(wake) = reactor_wake {
            wake();
        }
    }

    pub(crate) fn notify_only(&self) {
        let reactor_wake = {
            let mut g = self.inner.lock().unwrap();
            g.notified = true;
            g.reactor_wake.clone()
        };
        self.cv.notify_one();
        if let Some(wake) = reactor_wake {
            wake();
        }
    }

    pub(crate) fn drain_completions(&self, out: &mut Vec<(i64, i64)>) {
        let mut g = self.inner.lock().unwrap();
        out.extend(g.completions.drain(..));
        g.notified = false;
    }

    pub(crate) fn has_completions(&self) -> bool {
        let g = self.inner.lock().unwrap();
        !g.completions.is_empty()
    }

    /// Parks the owner thread until a worker posts a completion or `deadline` elapses.
    /// Zero busy polling and zero lost wakeups (`notified` is checked under lock).
    #[cfg(not(target_family = "wasm"))]
    pub(crate) fn wait_until(&self, deadline: Option<Instant>) {
        let mut g = self.inner.lock().unwrap();
        while g.completions.is_empty() && !g.notified {
            match deadline {
                None => {
                    g = self.cv.wait(g).unwrap();
                }
                Some(end) => {
                    let now = Instant::now();
                    if now >= end {
                        break;
                    }
                    let rem = end.saturating_duration_since(now);
                    // Do not break on `res.timed_out()` alone: on Windows, `Condvar::wait_timeout`
                    // can report a timeout slightly before `Instant::now() >= end`.
                    let (next, _) = self.cv.wait_timeout(g, rem).unwrap();
                    g = next;
                }
            }
        }
        g.notified = false;
    }

    #[cfg(target_family = "wasm")]
    pub(crate) fn wait_indefinitely(&self) {
        let mut g = self.inner.lock().unwrap();
        while g.completions.is_empty() && !g.notified {
            g = self.cv.wait(g).unwrap();
        }
        g.notified = false;
    }
}

#[cfg(not(target_family = "wasm"))]
impl WakeSink for OwnerWake {
    fn arm(&self, trigger: Arc<dyn Fn() + Send + Sync>) -> bool {
        let mut g = self.inner.lock().unwrap();
        if !g.completions.is_empty() || g.notified {
            g.notified = false;
            return true;
        }
        g.reactor_wake = Some(trigger);
        false
    }

    fn disarm(&self) {
        let mut g = self.inner.lock().unwrap();
        g.reactor_wake = None;
    }

    fn wait_until(&self, deadline: Option<Instant>) {
        OwnerWake::wait_until(self, deadline);
    }

    fn has_pending(&self) -> bool {
        OwnerWake::has_completions(self)
    }
}

/// A unit of executable work queued on a persistent worker.
enum WorkFn {
    Compiled {
        func: extern "C" fn(*mut i64, i64) -> i64,
        frame_addr: usize,
    },
    #[cfg(test)]
    Closure(Box<dyn FnOnce() -> i64 + Send>),
}

impl WorkFn {
    fn run(self) -> i64 {
        match self {
            WorkFn::Compiled { func, frame_addr } => {
                // SAFETY (provenance): frame_addr was exposed by `trout_rt_executor_submit` from an
                // exclusively owned TaskGroup frame slot whose lifetime is guarded by
                // `ExecGroupBridge::cancel_and_wait_all` (completion-before-reclaim).
                func(std::ptr::with_exposed_provenance_mut(frame_addr), 0)
            }
            #[cfg(test)]
            WorkFn::Closure(f) => f(),
        }
    }
}

struct ExecJob {
    slot_id: i64,
    token: Arc<JobToken>,
    owner_wake: Arc<OwnerWake>,
    work: WorkFn,
}

struct WorkerQueueState {
    queue: RingBuf<ExecJob>,
    shutdown: bool,
}

struct WorkerSlot {
    state: Mutex<WorkerQueueState>,
    cv: Condvar,
}

impl WorkerSlot {
    fn new(cap: usize) -> Self {
        Self {
            state: Mutex::new(WorkerQueueState {
                queue: RingBuf::try_with_capacity(cap).expect("validated bounded queue capacity"),
                shutdown: false,
            }),
            cv: Condvar::new(),
        }
    }
}

/// Telemetry counters snapshotted from a persistent executor.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ExecutorStats {
    pub workers_spawned: u64,
    pub jobs_submitted: u64,
    pub jobs_completed: u64,
    pub queue_full: u64,
    pub wakeups: u64,
}

/// Persistent bounded multithreaded executor with lazy worker initialization and clean shutdown.
pub struct PersistentExecutor {
    id: i64,
    config: ExecutorConfig,
    sim: bool,
    registry: Arc<Registry>,
    queues: Vec<Arc<WorkerSlot>>,
    #[cfg(not(target_family = "wasm"))]
    workers: Mutex<Vec<JoinHandle<()>>>,
    started: AtomicBool,
    closed: AtomicBool,
    active_workers: AtomicUsize,
    queued_total: AtomicUsize,
    inflight_total: AtomicUsize,
    rr_cursor: AtomicUsize,
    jobs_submitted: AtomicU64,
    jobs_completed: AtomicU64,
    queue_full_count: AtomicU64,
    wakeups: AtomicU64,
    #[cfg(test)]
    fail_spawn_at: Option<usize>,
}

impl std::fmt::Debug for PersistentExecutor {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PersistentExecutor")
            .field("id", &self.id)
            .field("config", &self.config)
            .field("sim", &self.sim)
            .field(
                "active_workers",
                &self.active_workers.load(Ordering::Relaxed),
            )
            .field("queued_total", &self.queued_total.load(Ordering::Relaxed))
            .field(
                "inflight_total",
                &self.inflight_total.load(Ordering::Relaxed),
            )
            .field("closed", &self.closed.load(Ordering::Relaxed))
            .finish()
    }
}

impl PersistentExecutor {
    pub(crate) fn new(id: i64, config: ExecutorConfig, sim: bool, registry: Arc<Registry>) -> Self {
        let per_worker_cap = config.queue_capacity.div_ceil(config.workers).max(1);
        let queues = (0..config.workers)
            .map(|_| Arc::new(WorkerSlot::new(per_worker_cap)))
            .collect();
        Self {
            id,
            config,
            sim,
            registry,
            queues,
            #[cfg(not(target_family = "wasm"))]
            workers: Mutex::new(Vec::new()),
            started: AtomicBool::new(false),
            closed: AtomicBool::new(false),
            active_workers: AtomicUsize::new(0),
            queued_total: AtomicUsize::new(0),
            inflight_total: AtomicUsize::new(0),
            rr_cursor: AtomicUsize::new(0),
            jobs_submitted: AtomicU64::new(0),
            jobs_completed: AtomicU64::new(0),
            queue_full_count: AtomicU64::new(0),
            wakeups: AtomicU64::new(0),
            #[cfg(test)]
            fail_spawn_at: None,
        }
    }

    #[cfg(test)]
    pub(crate) fn with_fail_spawn_at(mut self, fail_at: usize) -> Self {
        self.fail_spawn_at = Some(fail_at);
        self
    }

    pub fn config(&self) -> ExecutorConfig {
        self.config
    }

    pub fn active_workers(&self) -> usize {
        self.active_workers.load(Ordering::Acquire)
    }

    pub fn queued(&self) -> usize {
        self.queued_total.load(Ordering::Acquire)
    }

    pub fn inflight(&self) -> usize {
        self.inflight_total.load(Ordering::Acquire)
    }

    pub fn is_closed(&self) -> bool {
        self.closed.load(Ordering::Acquire)
    }

    pub fn query(&self, selector: i64) -> i64 {
        match selector {
            EXEC_QUERY_WORKERS => self.config.workers as i64,
            EXEC_QUERY_ACTIVE_WORKERS => self.active_workers() as i64,
            EXEC_QUERY_QUEUE_CAP => self.config.queue_capacity as i64,
            EXEC_QUERY_QUEUED => self.queued() as i64,
            EXEC_QUERY_INFLIGHT => self.inflight() as i64,
            EXEC_QUERY_IS_CLOSED => i64::from(self.is_closed()),
            EXEC_QUERY_COMPLETED => self.jobs_completed.load(Ordering::Acquire) as i64,
            EXEC_QUERY_QUEUE_FULL_COUNT => self.queue_full_count.load(Ordering::Acquire) as i64,
            _ => EXEC_ERR_INVALID,
        }
    }

    pub fn stats_snapshot(&self) -> ExecutorStats {
        ExecutorStats {
            workers_spawned: if self.sim || !self.started.load(Ordering::Acquire) {
                0
            } else {
                self.config.workers as u64
            },
            jobs_submitted: self.jobs_submitted.load(Ordering::Relaxed),
            jobs_completed: self.jobs_completed.load(Ordering::Relaxed),
            queue_full: self.queue_full_count.load(Ordering::Relaxed),
            wakeups: self.wakeups.load(Ordering::Relaxed),
        }
    }

    /// Lazily spawns all configured native worker threads on first use (or `warm_up`).
    /// If spawning worker `k` fails, rolls back and joins workers `0..k` cleanly before returning
    /// `Err(EXEC_ERR_SPAWN_FAILED)`. Returns `Ok(newly_spawned_threads)`.
    pub fn ensure_started(self: &Arc<Self>) -> Result<u64, i64> {
        if self.closed.load(Ordering::Acquire) {
            return Err(EXEC_ERR_CLOSED);
        }
        if self.started.load(Ordering::Acquire) {
            return Ok(0);
        }
        if cfg!(target_family = "wasm") {
            return Err(EXEC_ERR_UNSUPPORTED);
        }
        if self.sim {
            self.started.store(true, Ordering::Release);
            return Ok(0);
        }
        #[cfg(not(target_family = "wasm"))]
        {
            let mut guard = self.workers.lock().unwrap();
            if self.closed.load(Ordering::Acquire) {
                return Err(EXEC_ERR_CLOSED);
            }
            if self.started.load(Ordering::Acquire) {
                return Ok(0);
            }
            // Reset any prior failed-startup shutdown flags on worker queues.
            for q in &self.queues {
                q.state.lock().unwrap().shutdown = false;
            }
            let mut handles = Vec::with_capacity(self.config.workers);
            for idx in 0..self.config.workers {
                #[cfg(test)]
                let inject_fail = self.fail_spawn_at == Some(idx);
                #[cfg(not(test))]
                let inject_fail = false;

                let exec = Arc::clone(self);
                let queue = Arc::clone(&self.queues[idx]);
                let registry = Arc::clone(&self.registry);
                let spawned = if inject_fail {
                    Err(std::io::Error::other("injected worker spawn failure"))
                } else {
                    std::thread::Builder::new()
                        .name(format!("trout-exec-{}-{idx}", self.id))
                        .stack_size(EXECUTOR_WORKER_STACK_BYTES)
                        .spawn(move || {
                            run_with_worker_registry(idx, &registry, || {
                                exec.worker_loop(queue);
                            });
                        })
                };
                match spawned {
                    Ok(h) => {
                        self.active_workers.fetch_add(1, Ordering::AcqRel);
                        handles.push(h);
                    }
                    Err(_) => {
                        // Partial initialization rollback: stop and join all already-started workers.
                        for q in &self.queues[..idx] {
                            q.state.lock().unwrap().shutdown = true;
                            q.cv.notify_all();
                        }
                        for h in handles {
                            let _ = h.join();
                        }
                        self.active_workers.store(0, Ordering::Release);
                        return Err(EXEC_ERR_SPAWN_FAILED);
                    }
                }
            }
            *guard = handles;
            self.started.store(true, Ordering::Release);
            Ok(self.config.workers as u64)
        }
        #[cfg(target_family = "wasm")]
        {
            Err(EXEC_ERR_UNSUPPORTED)
        }
    }

    #[cfg(not(target_family = "wasm"))]
    fn worker_loop(&self, slot: Arc<WorkerSlot>) {
        loop {
            let job = {
                let mut g = slot.state.lock().unwrap();
                loop {
                    if let Some(j) = g.queue.pop_front() {
                        break Some(j);
                    }
                    if g.shutdown {
                        break None;
                    }
                    g = slot.cv.wait(g).unwrap();
                }
            };
            let Some(job) = job else {
                break;
            };
            self.queued_total.fetch_sub(1, Ordering::AcqRel);
            if !job.token.try_start() {
                // Cancelled before execution started: notify owner in case it is waiting.
                job.owner_wake.notify_only();
                continue;
            }
            self.inflight_total.fetch_add(1, Ordering::AcqRel);
            let outcome = job.work.run();
            self.inflight_total.fetch_sub(1, Ordering::AcqRel);
            self.jobs_completed.fetch_add(1, Ordering::Relaxed);
            job.token.mark_completed();
            self.wakeups.fetch_add(1, Ordering::Relaxed);
            job.owner_wake.push_completion(job.slot_id, outcome);
        }
        self.active_workers.fetch_sub(1, Ordering::AcqRel);
    }

    fn reserve_queue_capacity(&self) -> bool {
        let mut cur = self.queued_total.load(Ordering::Acquire);
        loop {
            if cur >= self.config.queue_capacity {
                return false;
            }
            match self.queued_total.compare_exchange_weak(
                cur,
                cur + 1,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => return true,
                Err(next) => cur = next,
            }
        }
    }

    /// Submits one compiled TaskGroup slot frame to the persistent executor.
    /// Returns `Ok(newly_spawned_threads)` on admission, or `Err(EXEC_ERR_*)` on refusal
    /// without mutating queue depth or consuming the caller's frame.
    pub(crate) fn submit_compiled(
        self: &Arc<Self>,
        bridge: &ExecGroupBridge,
        slot_id: i64,
        func: extern "C" fn(*mut i64, i64) -> i64,
        frame_addr: usize,
    ) -> Result<u64, i64> {
        self.submit_work(bridge, slot_id, WorkFn::Compiled { func, frame_addr })
    }

    /// Runs one interpreted job inline through the same executor lifecycle and completion bridge
    /// (used by the MIR reference interpreter where workers are interpreted rather than native).
    pub(crate) fn submit_inline(
        self: &Arc<Self>,
        bridge: &ExecGroupBridge,
        slot_id: i64,
        run: impl FnOnce() -> i64,
    ) -> Result<(), i64> {
        if self.closed.load(Ordering::Acquire) {
            return Err(EXEC_ERR_CLOSED);
        }
        self.jobs_submitted.fetch_add(1, Ordering::Relaxed);
        let outcome = run();
        self.jobs_completed.fetch_add(1, Ordering::Relaxed);
        self.wakeups.fetch_add(1, Ordering::Relaxed);
        bridge.owner_wake.push_completion(slot_id, outcome);
        Ok(())
    }

    #[cfg(test)]
    pub(crate) fn submit_closure(
        self: &Arc<Self>,
        bridge: &ExecGroupBridge,
        slot_id: i64,
        f: impl FnOnce() -> i64 + Send + 'static,
    ) -> Result<u64, i64> {
        self.submit_work(bridge, slot_id, WorkFn::Closure(Box::new(f)))
    }

    fn submit_work(
        self: &Arc<Self>,
        bridge: &ExecGroupBridge,
        slot_id: i64,
        work: WorkFn,
    ) -> Result<u64, i64> {
        if self.closed.load(Ordering::Acquire) {
            return Err(EXEC_ERR_CLOSED);
        }
        let newly_spawned = self.ensure_started()?;
        if self.sim {
            // Deterministic simulation: run inline on the simulated scheduler with 0 OS threads.
            self.jobs_submitted.fetch_add(1, Ordering::Relaxed);
            let outcome = work.run();
            self.jobs_completed.fetch_add(1, Ordering::Relaxed);
            self.wakeups.fetch_add(1, Ordering::Relaxed);
            bridge.owner_wake.push_completion(slot_id, outcome);
            return Ok(0);
        }

        if !self.reserve_queue_capacity() {
            self.queue_full_count.fetch_add(1, Ordering::Relaxed);
            return Err(EXEC_ERR_QUEUE_FULL);
        }

        let token = Arc::new(JobToken::new());
        bridge.register_job(slot_id, Arc::clone(&token));

        let mut job_opt = Some(ExecJob {
            slot_id,
            token: Arc::clone(&token),
            owner_wake: Arc::clone(&bridge.owner_wake),
            work,
        });

        let w = self.config.workers;
        let start = self.rr_cursor.fetch_add(1, Ordering::Relaxed) % w;
        let mut saw_closed = false;
        for off in 0..w {
            let idx = (start + off) % w;
            let q = &self.queues[idx];
            let mut g = q.state.lock().unwrap();
            if g.shutdown || self.closed.load(Ordering::Acquire) {
                saw_closed = true;
                break;
            }
            if g.queue.len() < g.queue.capacity() {
                let job = job_opt.take().expect("job still pending");
                assert!(g.queue.push_back(job));
                drop(g);
                q.cv.notify_one();
                self.jobs_submitted.fetch_add(1, Ordering::Relaxed);
                return Ok(newly_spawned);
            }
        }

        // Rollback admission cleanly: never leak queued_total or live_jobs entry.
        self.queued_total.fetch_sub(1, Ordering::AcqRel);
        bridge.remove_job(slot_id);
        if saw_closed {
            Err(EXEC_ERR_CLOSED)
        } else {
            self.queue_full_count.fetch_add(1, Ordering::Relaxed);
            Err(EXEC_ERR_QUEUE_FULL)
        }
    }

    /// Stops admission, cancels any unstarted queued jobs, wakes parked workers, and joins
    /// every worker thread before returning. Returns the number of joined threads.
    pub fn shutdown(&self) -> u64 {
        self.closed.store(true, Ordering::Release);
        for q in &self.queues {
            let mut g = q.state.lock().unwrap();
            g.shutdown = true;
            while let Some(job) = g.queue.pop_front() {
                self.queued_total.fetch_sub(1, Ordering::AcqRel);
                let _ = job.token.try_cancel_before_run();
                job.owner_wake.notify_only();
            }
            drop(g);
            q.cv.notify_all();
        }
        #[cfg(not(target_family = "wasm"))]
        {
            let handles: Vec<JoinHandle<()>> = {
                let mut g = self.workers.lock().unwrap();
                std::mem::take(&mut *g)
            };
            let joined = handles.len() as u64;
            for h in handles {
                let _ = h.join();
            }
            self.active_workers.store(0, Ordering::Release);
            joined
        }
        #[cfg(target_family = "wasm")]
        {
            0
        }
    }
}

impl Drop for PersistentExecutor {
    fn drop(&mut self) {
        let _ = self.shutdown();
    }
}

/// Bridges a single active `TaskGroup` to a `PersistentExecutor` with strict completion-before-reclaim.
#[derive(Debug)]
pub(crate) struct ExecGroupBridge {
    pub(crate) exec: Arc<PersistentExecutor>,
    pub(crate) owner_wake: Arc<OwnerWake>,
    live_jobs: Mutex<BTreeMap<i64, Arc<JobToken>>>,
}

impl ExecGroupBridge {
    pub(crate) fn new(exec: Arc<PersistentExecutor>) -> Self {
        Self {
            exec,
            owner_wake: Arc::new(OwnerWake::new()),
            live_jobs: Mutex::new(BTreeMap::new()),
        }
    }

    pub(crate) fn register_job(&self, slot_id: i64, token: Arc<JobToken>) {
        self.live_jobs.lock().unwrap().insert(slot_id, token);
    }

    pub(crate) fn remove_job(&self, slot_id: i64) {
        self.live_jobs.lock().unwrap().remove(&slot_id);
    }

    pub(crate) fn has_live_jobs(&self) -> bool {
        !self.live_jobs.lock().unwrap().is_empty()
    }

    /// Drains all completed `(slot_id, outcome)` pairs and removes their tracking tokens.
    pub(crate) fn drain_completions(&self, out: &mut Vec<(i64, i64)>) {
        self.owner_wake.drain_completions(out);
        if !out.is_empty() {
            let mut map = self.live_jobs.lock().unwrap();
            for &(slot_id, _) in out.iter() {
                map.remove(&slot_id);
            }
        }
    }

    /// Cancels all unstarted queued jobs immediately and waits for any currently `RUNNING`
    /// worker jobs to finish before allowing the caller to reclaim `frames` memory.
    pub(crate) fn cancel_and_wait_all(&self) {
        let tokens: Vec<(i64, Arc<JobToken>)> = {
            let map = self.live_jobs.lock().unwrap();
            map.iter().map(|(&id, t)| (id, Arc::clone(t))).collect()
        };
        let mut waiting = Vec::new();
        for (id, tok) in tokens {
            if tok.try_cancel_before_run() {
                self.live_jobs.lock().unwrap().remove(&id);
            } else if tok.state() != STATE_COMPLETED {
                waiting.push((id, tok));
            } else {
                self.live_jobs.lock().unwrap().remove(&id);
            }
        }
        while !waiting.is_empty() {
            waiting.retain(|(id, tok)| {
                let done = matches!(tok.state(), STATE_COMPLETED | STATE_CANCELLED);
                if done {
                    self.live_jobs.lock().unwrap().remove(id);
                }
                !done
            });
            if waiting.is_empty() {
                break;
            }
            #[cfg(not(target_family = "wasm"))]
            self.owner_wake.wait_until(None);
            #[cfg(target_family = "wasm")]
            self.owner_wake.wait_indefinitely();
        }
        let mut discard = Vec::new();
        self.owner_wake.drain_completions(&mut discard);
        self.live_jobs.lock().unwrap().clear();
    }
}

impl ExecBridge for ExecGroupBridge {
    fn has_live_jobs(&self) -> bool {
        ExecGroupBridge::has_live_jobs(self)
    }

    fn has_completions(&self) -> bool {
        self.owner_wake.has_completions()
    }

    fn drain_completions(&self, out: &mut Vec<(i64, i64)>) {
        ExecGroupBridge::drain_completions(self, out)
    }

    fn cancel_and_wait_all(&self) {
        ExecGroupBridge::cancel_and_wait_all(self)
    }

    #[cfg(not(target_family = "wasm"))]
    fn wake_sink(&self) -> Arc<dyn WakeSink> {
        Arc::clone(&self.owner_wake) as Arc<dyn WakeSink>
    }

    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

#[cfg(all(test, not(target_family = "wasm")))]
mod tests {
    use super::*;
    use std::sync::Barrier;
    use std::time::Duration;

    #[test]
    fn lazy_startup_validates_config_and_rolls_back_partial_spawn_failure() {
        assert_eq!(ExecutorConfig::validate(0, 8), Err(EXEC_ERR_INVALID));
        assert_eq!(
            ExecutorConfig::validate((MAX_EXECUTOR_WORKERS + 1) as i64, 8),
            Err(EXEC_ERR_INVALID)
        );
        assert_eq!(ExecutorConfig::validate(2, 0), Err(EXEC_ERR_INVALID));
        assert_eq!(
            ExecutorConfig::validate(2, (MAX_EXECUTOR_QUEUE + 1) as i64),
            Err(EXEC_ERR_INVALID)
        );

        let reg = Arc::new(Registry::default());
        let cfg = ExecutorConfig::validate(4, 16).unwrap();
        let exec = Arc::new(PersistentExecutor::new(1, cfg, false, reg).with_fail_spawn_at(2));
        // Lazy: 0 workers before warm_up/submit.
        assert_eq!(exec.active_workers(), 0);
        // Failing at worker 2 must cleanly stop and join workers 0 and 1!
        assert_eq!(exec.ensure_started(), Err(EXEC_ERR_SPAWN_FAILED));
        assert_eq!(exec.active_workers(), 0);
        assert!(!exec.started.load(Ordering::Acquire));
    }

    #[test]
    fn two_workers_overlap_on_distinct_threads_with_bounded_queue_and_clean_shutdown() {
        let reg = Arc::new(Registry::default());
        let cfg = ExecutorConfig::validate(2, 2).unwrap();
        let exec = Arc::new(PersistentExecutor::new(2, cfg, false, reg));
        assert_eq!(exec.active_workers(), 0);

        let bridge = Arc::new(ExecGroupBridge::new(Arc::clone(&exec)));
        let barrier = Arc::new(Barrier::new(2));
        let tids = Arc::new(Mutex::new(Vec::new()));

        for slot in [1i64, 2i64] {
            let b = Arc::clone(&barrier);
            let t = Arc::clone(&tids);
            exec.submit_closure(&bridge, slot, move || {
                t.lock().unwrap().push(std::thread::current().id());
                // Both workers MUST arrive concurrently (proves multicore overlap!).
                b.wait();
                EXEC_OUTCOME_OK
            })
            .unwrap();
        }
        assert_eq!(exec.active_workers(), 2);

        // Wait with watchdog for both completions.
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut done = Vec::new();
        while done.len() < 2 {
            assert!(
                Instant::now() < deadline,
                "watchdog expired waiting for parallel workers"
            );
            bridge.drain_completions(&mut done);
            if done.len() < 2 {
                bridge.owner_wake.wait_until(Some(deadline));
            }
        }
        assert_eq!(done.len(), 2);
        let recorded = tids.lock().unwrap();
        assert_eq!(recorded.len(), 2);
        assert_ne!(
            recorded[0], recorded[1],
            "jobs must execute on two distinct OS threads"
        );

        assert_eq!(exec.shutdown(), 2);
        assert_eq!(exec.active_workers(), 0);
        assert!(exec.is_closed());
        // Submitting after shutdown returns EXEC_ERR_CLOSED.
        assert_eq!(
            exec.submit_closure(&bridge, 3, || EXEC_OUTCOME_OK),
            Err(EXEC_ERR_CLOSED)
        );
    }

    #[test]
    fn queue_full_backpressure_and_cancel_before_run_with_watchdog() {
        let reg = Arc::new(Registry::default());
        let cfg = ExecutorConfig::validate(1, 2).unwrap();
        let exec = Arc::new(PersistentExecutor::new(3, cfg, false, reg));
        let bridge = Arc::new(ExecGroupBridge::new(Arc::clone(&exec)));

        let started_gate = Arc::new(Barrier::new(2));
        let release_gate = Arc::new(Barrier::new(2));
        let s1 = Arc::clone(&started_gate);
        let r1 = Arc::clone(&release_gate);
        exec.submit_closure(&bridge, 10, move || {
            s1.wait();
            r1.wait();
            EXEC_OUTCOME_OK
        })
        .unwrap();
        // Wait until slot 10 is RUNNING on the single worker (no longer queued).
        started_gate.wait();

        // Fill the 2 bounded queue slots.
        let ran_cancelled = Arc::new(AtomicBool::new(false));
        let rc = Arc::clone(&ran_cancelled);
        exec.submit_closure(&bridge, 11, move || {
            rc.store(true, Ordering::SeqCst);
            EXEC_OUTCOME_OK
        })
        .unwrap();
        exec.submit_closure(&bridge, 12, || EXEC_OUTCOME_OK)
            .unwrap();
        // 3rd queued job MUST fail immediately with EXEC_ERR_QUEUE_FULL without spawning a 2nd thread!
        assert_eq!(
            exec.submit_closure(&bridge, 13, || EXEC_OUTCOME_OK),
            Err(EXEC_ERR_QUEUE_FULL)
        );
        assert_eq!(exec.active_workers(), 1);
        assert_eq!(exec.query(EXEC_QUERY_QUEUE_FULL_COUNT), 1);

        // Cancel in background while releasing slot 10 so cancel_and_wait_all finishes cleanly.
        let r_rel = Arc::clone(&release_gate);
        let rel_thread = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(15));
            r_rel.wait();
        });
        bridge.cancel_and_wait_all();
        rel_thread.join().unwrap();

        assert!(
            !ran_cancelled.load(Ordering::SeqCst),
            "queued job 11 should have been cancelled before execution"
        );
        assert!(!bridge.has_live_jobs());
        assert_eq!(exec.shutdown(), 1);
        assert_eq!(exec.active_workers(), 0);
    }

    #[test]
    fn owner_wake_interrupts_mio_reactor_immediately() {
        let mut reactor = crate::reactor::Reactor::new().unwrap();
        let waker = Arc::new(reactor.waker().unwrap());
        let owner_wake = Arc::new(OwnerWake::new());
        assert!(!owner_wake.arm(Arc::new(move || {
            let _ = waker.wake();
        })));
        let ow = Arc::clone(&owner_wake);
        let t = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(15));
            ow.push_completion(42, EXEC_OUTCOME_OK);
        });
        let start = Instant::now();
        reactor
            .poll_until(Some(start + Duration::from_secs(5)))
            .unwrap();
        owner_wake.disarm();
        let elapsed = start.elapsed();
        t.join().unwrap();
        assert!(
            elapsed < Duration::from_secs(1),
            "reactor should wake immediately on worker completion, took {elapsed:?}"
        );
        let mut out = Vec::new();
        owner_wake.drain_completions(&mut out);
        assert_eq!(out, vec![(42, EXEC_OUTCOME_OK)]);
    }

    #[test]
    fn stress_concurrent_wake_cancel_complete_and_repeated_lifecycle_with_watchdog() {
        let reg = Arc::new(Registry::default());
        for round in 0..8 {
            let cfg = ExecutorConfig::validate(4, 64).unwrap();
            let exec = Arc::new(PersistentExecutor::new(
                100 + round,
                cfg,
                false,
                Arc::clone(&reg),
            ));
            let bridge = Arc::new(ExecGroupBridge::new(Arc::clone(&exec)));
            let mut submitted = 0usize;
            for i in 0..200i64 {
                if exec
                    .submit_closure(&bridge, i + 1, move || {
                        if i % 5 == 0 {
                            std::thread::yield_now();
                        }
                        EXEC_OUTCOME_OK
                    })
                    .is_ok()
                {
                    submitted += 1;
                }
                if i % 16 == 0 {
                    let mut tmp = Vec::new();
                    bridge.drain_completions(&mut tmp);
                }
            }
            assert!(submitted > 0);
            bridge.cancel_and_wait_all();
            assert!(!bridge.has_live_jobs());
            assert_eq!(exec.shutdown(), 4);
            assert_eq!(exec.active_workers(), 0);
        }
    }
}
