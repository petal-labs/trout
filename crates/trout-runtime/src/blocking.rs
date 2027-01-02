//! Bounded, lazy native blocking worker pool (#236).
//!
//! Isolates potentially blocking host operations (such as OS hostname resolution via
//! `getaddrinfo` and async blocking filesystem reads) off both the single-threaded async
//! scheduler and `#234`'s persistent CPU executor.
//!
//! Design invariants:
//! - **Lazy startup:** Constructing a `BlockingPool` spawns **0 OS threads**. Workers start
//!   lazily up to `config.max_workers` only when native blocking work is submitted.
//! - **Bounded resources:** Enforces hard caps on running OS threads (`max_workers`), queued
//!   jobs (`max_queue`), and total job-owned input/output buffer bytes (`max_owned_bytes`).
//!   Never spawns an overflow thread per request.
//! - **Job-owned data only:** Workers receive exclusively heap-owned inputs (`String`,
//!   `PathBuf`, etc.) and return heap-owned results (`BlockingPayload`). Workers never borrow
//!   caller `StackPool` memory, `&mut [u8]` output slices, or thread-local `FileTable` state.
//! - **Generation-checked tokens & safe uninterruptible cancellation:** Every admission mints a
//!   packed generation-checked token (`(generation << 32) | index`, always `> 0`). Cancelling a
//!   `QUEUED` job prevents execution and reclaims its slot and byte budget immediately. Cancelling
//!   a `RUNNING` uninterruptible OS call marks it `DETACHED_CANCELLED`: the caller is woken/acked
//!   immediately, the worker and owned storage remain accounted for until the OS call actually
//!   returns, and the late result is silently discarded without ever waking or writing into a
//!   reused slot.
//! - **Owner-directed wakeups:** Uses `BlockingWake` implementing `WakeSink` (`Condvar` +
//!   optional `mio::Waker` / self-pipe trigger) so completions interrupt an idle OS reactor
//!   immediately with zero polling loops and zero lost wakeups.
//! - **Idle teardown & bounded shutdown:** Idle workers exit cleanly after `idle_timeout_ms`
//!   and are lazily recreated if subsequent work arrives. `shutdown(timeout)` stops admission,
//!   cancels all queued work, wakes idle workers, and joins running workers up to `timeout`
//!   (documenting the OS limit if an uninterruptible blocking call outlives the shutdown window).
//! - **Simulation & Wasm32 isolation:** Never spawned or dispatched in `SimRuntime` (`@sim_test`)
//!   or WebAssembly targets.

#![cfg_attr(target_family = "wasm", allow(dead_code))]

#[cfg(not(target_family = "wasm"))]
use crate::services::WakeSink;
use crate::telemetry::SchedulerTelemetry;
use std::collections::{BTreeMap, VecDeque};
use std::io;
use std::net::SocketAddr;
#[cfg(not(target_family = "wasm"))]
use std::net::ToSocketAddrs;
#[cfg(not(target_family = "wasm"))]
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
#[cfg(not(target_family = "wasm"))]
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

/// Default maximum concurrent blocking OS worker threads.
pub const DEFAULT_BLOCKING_WORKERS: i64 = 4;
/// Platform upper bound on blocking OS worker threads.
pub const MAX_BLOCKING_WORKERS: i64 = 64;
/// Default maximum queued blocking jobs waiting for a worker.
pub const DEFAULT_BLOCKING_QUEUE: i64 = 64;
/// Platform upper bound on queued blocking jobs.
pub const MAX_BLOCKING_QUEUE: i64 = 4_096;
/// Default maximum total job-owned buffer bytes across queued/running/completed jobs (16 MiB).
pub const DEFAULT_BLOCKING_MAX_BYTES: i64 = 16 * 1024 * 1024;
/// Platform minimum configurable owned-byte budget (1 KiB).
pub const MIN_BLOCKING_MAX_BYTES: i64 = 1_024;
/// Platform upper bound on total job-owned buffer bytes (256 MiB).
pub const MAX_BLOCKING_MAX_BYTES: i64 = 256 * 1024 * 1024;
/// Default idle worker teardown timeout in milliseconds (30 seconds).
pub const DEFAULT_BLOCKING_IDLE_MS: i64 = 30_000;
/// Minimum idle worker teardown timeout in milliseconds.
pub const MIN_BLOCKING_IDLE_MS: i64 = 10;
/// Maximum idle worker teardown timeout in milliseconds (10 minutes).
pub const MAX_BLOCKING_IDLE_MS: i64 = 600_000;
/// Explicit native OS stack size per blocking worker thread (2 MiB).
pub const BLOCKING_WORKER_STACK_BYTES: usize = 2 * 1024 * 1024;

/// Shared error codes for blocking pool operations and `std::task::BlockingError`.
pub const BLOCKING_ERR_INVALID: i64 = -1;
pub const BLOCKING_ERR_TIMED_OUT: i64 = -3;
pub const BLOCKING_ERR_UNSUPPORTED: i64 = -4;
pub const BLOCKING_ERR_QUEUE_FULL: i64 = -5;
pub const BLOCKING_ERR_CLOSED: i64 = -6;
pub const BLOCKING_ERR_SPAWN_FAILED: i64 = -7;
pub const BLOCKING_ERR_BUDGET: i64 = -8;

/// Query selectors for `Op::BlockingQuery`.
pub const BLOCKING_QUERY_ACTIVE_WORKERS: i64 = 0;
pub const BLOCKING_QUERY_QUEUED: i64 = 1;
pub const BLOCKING_QUERY_INFLIGHT: i64 = 2;
pub const BLOCKING_QUERY_OUTSTANDING_BYTES: i64 = 3;
pub const BLOCKING_QUERY_PEAK_WORKERS: i64 = 4;
pub const BLOCKING_QUERY_LATE_DISCARDS: i64 = 5;
pub const BLOCKING_QUERY_GATE_CREATE: i64 = 10;
pub const BLOCKING_QUERY_GATE_RELEASE: i64 = 11;
pub const BLOCKING_QUERY_GATE_WAITERS: i64 = 12;

/// Controlled `Op::BlockingRun` modes.
pub const BLOCKING_MODE_SLEEP_MS: i64 = 0;
pub const BLOCKING_MODE_WAIT_GATE: i64 = 1;
pub const BLOCKING_MODE_ECHO: i64 = 2;
/// Modes `BLOCKING_MODE_FFI_BASE + id` run the C function registered under `id` on a worker,
/// with `param` as its only argument and its return value as the result.
pub const BLOCKING_MODE_FFI_BASE: i64 = 1024;
/// Highest registrable blocking FFI id.
pub const BLOCKING_FFI_MAX_ID: i64 = 255;

/// A host-registered blocking C function: one `int64_t` in, one `int64_t` out.
pub type BlockingFfiFn = extern "C" fn(i64) -> i64;

static FFI_REGISTRY: Mutex<BTreeMap<i64, BlockingFfiFn>> = Mutex::new(BTreeMap::new());

/// Registers `f` for blocking offload under `id`; returns 0, or `BLOCKING_ERR_INVALID` for an
/// id outside `0..=BLOCKING_FFI_MAX_ID`. Re-registering an id replaces the function for
/// later submissions; jobs already admitted keep the function they captured.
pub fn register_blocking_ffi(id: i64, f: BlockingFfiFn) -> i64 {
    if !(0..=BLOCKING_FFI_MAX_ID).contains(&id) {
        return BLOCKING_ERR_INVALID;
    }
    FFI_REGISTRY.lock().unwrap().insert(id, f);
    0
}

/// The function registered for a blocking mode, if `mode` names one.
pub(crate) fn blocking_ffi_for_mode(mode: i64) -> Option<BlockingFfiFn> {
    let id = mode.checked_sub(BLOCKING_MODE_FFI_BASE)?;
    FFI_REGISTRY.lock().unwrap().get(&id).copied()
}

/// Validated configuration for the bounded native blocking worker pool.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BlockingConfig {
    pub max_workers: usize,
    pub max_queue: usize,
    pub max_owned_bytes: usize,
    pub idle_timeout_ms: u64,
}

impl Default for BlockingConfig {
    fn default() -> Self {
        Self {
            max_workers: DEFAULT_BLOCKING_WORKERS as usize,
            max_queue: DEFAULT_BLOCKING_QUEUE as usize,
            max_owned_bytes: DEFAULT_BLOCKING_MAX_BYTES as usize,
            idle_timeout_ms: DEFAULT_BLOCKING_IDLE_MS as u64,
        }
    }
}

impl BlockingConfig {
    /// Validates every bound strictly; rejects `<= 0` or out-of-range values.
    pub fn validate(
        max_workers: i64,
        max_queue: i64,
        max_owned_bytes: i64,
        idle_timeout_ms: i64,
    ) -> Option<Self> {
        if !(1..=MAX_BLOCKING_WORKERS).contains(&max_workers) {
            return None;
        }
        if !(1..=MAX_BLOCKING_QUEUE).contains(&max_queue) {
            return None;
        }
        if !(MIN_BLOCKING_MAX_BYTES..=MAX_BLOCKING_MAX_BYTES).contains(&max_owned_bytes) {
            return None;
        }
        if !(MIN_BLOCKING_IDLE_MS..=MAX_BLOCKING_IDLE_MS).contains(&idle_timeout_ms) {
            return None;
        }
        Some(Self {
            max_workers: max_workers as usize,
            max_queue: max_queue as usize,
            max_owned_bytes: max_owned_bytes as usize,
            idle_timeout_ms: idle_timeout_ms as u64,
        })
    }

    #[cfg(not(target_family = "wasm"))]
    pub(crate) fn from_env() -> (Self, bool) {
        let mut cfg = Self::default();
        let mut enabled = true;
        if let Ok(raw) = std::env::var("TROUT_BLOCKING_POOL") {
            let trimmed = raw.trim();
            if trimmed.eq_ignore_ascii_case("off")
                || trimmed.eq_ignore_ascii_case("false")
                || trimmed == "0"
            {
                enabled = false;
            }
        }
        if let Ok(v) = std::env::var("TROUT_BLOCKING_WORKERS")
            && let Ok(n) = v.trim().parse::<i64>()
            && (1..=MAX_BLOCKING_WORKERS).contains(&n)
        {
            cfg.max_workers = n as usize;
        }
        if let Ok(v) = std::env::var("TROUT_BLOCKING_QUEUE")
            && let Ok(n) = v.trim().parse::<i64>()
            && (1..=MAX_BLOCKING_QUEUE).contains(&n)
        {
            cfg.max_queue = n as usize;
        }
        if let Ok(v) = std::env::var("TROUT_BLOCKING_MAX_BYTES")
            && let Ok(n) = v.trim().parse::<i64>()
            && (MIN_BLOCKING_MAX_BYTES..=MAX_BLOCKING_MAX_BYTES).contains(&n)
        {
            cfg.max_owned_bytes = n as usize;
        }
        (cfg, enabled)
    }
}

/// Owned completion result transferred back from a blocking worker to the owning scheduler.
#[derive(Debug)]
pub enum BlockingPayload {
    Dns(io::Result<Vec<SocketAddr>>),
    Bytes(io::Result<Vec<u8>>),
    Int(io::Result<i64>),
}

/// Outcome of cancelling a blocking job token.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CancelOutcome {
    /// Job was still queued and cancelled before execution.
    QueuedCancelled,
    /// Job was already running an uninterruptible host call; detached to discard late result.
    DetachedRunning,
    /// Job was already completed, cancelled, or token generation was stale.
    AlreadyDoneOrStale,
}

/// Summary returned by `BlockingPool::shutdown`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ShutdownReport {
    pub cancelled_queued: usize,
    pub joined_workers: usize,
    pub detached_workers: usize,
}

/// Generation-checked token packed into a strictly positive `i64`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct BlockingToken {
    index: u32,
    generation: u32,
}

impl BlockingToken {
    const INDEX_BITS: u32 = 32;
    const INDEX_MASK: u64 = 0xFFFF_FFFF;

    #[inline]
    fn pack(self) -> i64 {
        // generation is 1..=0x7FFF_FFFF so the packed i64 is always strictly positive.
        (((self.generation as u64) << Self::INDEX_BITS) | (self.index as u64)) as i64
    }

    #[inline]
    fn unpack(raw: i64) -> Option<Self> {
        if raw <= 0 {
            return None;
        }
        let bits = raw as u64;
        let generation = (bits >> Self::INDEX_BITS) as u32;
        if generation == 0 {
            return None;
        }
        Some(Self {
            index: (bits & Self::INDEX_MASK) as u32,
            generation,
        })
    }

    #[inline]
    fn next_generation(generation: u32) -> u32 {
        let next = generation.wrapping_add(1) & 0x7FFF_FFFF;
        if next == 0 { 1 } else { next }
    }
}

/// Owner-directed wake channel implementing `WakeSink` (`Condvar` + optional `mio::Waker`).
#[cfg(not(target_family = "wasm"))]
#[derive(Default)]
struct BlockingWake {
    mu: Mutex<WakeState>,
    cv: Condvar,
}

#[cfg(not(target_family = "wasm"))]
impl std::fmt::Debug for BlockingWake {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BlockingWake").finish()
    }
}

#[cfg(not(target_family = "wasm"))]
#[derive(Default)]
struct WakeState {
    pending: bool,
    trigger: Option<Arc<dyn Fn() + Send + Sync>>,
}

#[cfg(not(target_family = "wasm"))]
impl BlockingWake {
    fn notify(&self) {
        let trigger = {
            let mut st = self.mu.lock().unwrap();
            st.pending = true;
            st.trigger.clone()
        };
        self.cv.notify_all();
        if let Some(t) = trigger {
            t();
        }
    }

    fn clear_pending(&self) {
        let mut st = self.mu.lock().unwrap();
        st.pending = false;
    }
}

#[cfg(not(target_family = "wasm"))]
impl WakeSink for BlockingWake {
    fn arm(&self, trigger: Arc<dyn Fn() + Send + Sync>) -> bool {
        let mut st = self.mu.lock().unwrap();
        if st.pending {
            true
        } else {
            st.trigger = Some(trigger);
            false
        }
    }

    fn disarm(&self) {
        let mut st = self.mu.lock().unwrap();
        st.trigger = None;
    }

    fn has_pending(&self) -> bool {
        self.mu.lock().unwrap().pending
    }

    fn wait_until(&self, deadline: Option<Instant>) {
        let mut st = self.mu.lock().unwrap();
        while !st.pending {
            match deadline {
                None => {
                    st = self.cv.wait(st).unwrap();
                }
                Some(end) => {
                    let now = Instant::now();
                    if now >= end {
                        break;
                    }
                    // Do not break on `res.timed_out()` alone: on Windows, `Condvar::wait_timeout`
                    // uses tick-based millisecond deadlines and can report a timeout slightly
                    // before `Instant::now() >= end`. Re-checking `now >= end` at the top of the
                    // loop guarantees the requested monotonic deadline has actually elapsed.
                    let (next, _) = self
                        .cv
                        .wait_timeout(st, end.saturating_duration_since(now))
                        .unwrap();
                    st = next;
                }
            }
        }
    }
}

/// Reusable deterministic barrier gate for tests and benchmarks (works identically across
/// Linux, macOS, and Windows without relying on Unix FIFOs or public DNS timing).
#[derive(Default)]
struct GateInner {
    mu: Mutex<GateState>,
    cv: Condvar,
}

#[derive(Default)]
struct GateState {
    waiters: usize,
    released: bool,
}

#[derive(Default)]
struct GateRegistry {
    next_id: i64,
    gates: BTreeMap<i64, Arc<GateInner>>,
}

impl GateRegistry {
    fn create(&mut self) -> i64 {
        self.next_id = self.next_id.saturating_add(1);
        let id = self.next_id;
        self.gates.insert(id, Arc::new(GateInner::default()));
        id
    }

    fn get(&self, id: i64) -> Option<Arc<GateInner>> {
        self.gates.get(&id).cloned()
    }

    fn release(&mut self, id: i64) -> i64 {
        let Some(gate) = self.gates.get(&id) else {
            return -1;
        };
        let waiters = {
            let mut st = gate.mu.lock().unwrap();
            st.released = true;
            st.waiters
        };
        gate.cv.notify_all();
        waiters as i64
    }

    fn waiters(&self, id: i64) -> i64 {
        let Some(gate) = self.gates.get(&id) else {
            return -1;
        };
        gate.mu.lock().unwrap().waiters as i64
    }

    fn release_all(&mut self) {
        for gate in self.gates.values() {
            {
                let mut st = gate.mu.lock().unwrap();
                st.released = true;
            }
            gate.cv.notify_all();
        }
        self.gates.clear();
    }
}

#[cfg(not(target_family = "wasm"))]
fn wait_on_gate(gate: &GateInner) -> i64 {
    let mut st = gate.mu.lock().unwrap();
    st.waiters = st.waiters.saturating_add(1);
    while !st.released {
        st = gate.cv.wait(st).unwrap();
    }
    st.waiters = st.waiters.saturating_sub(1);
    1
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SlotState {
    Free,
    Queued,
    Running,
    Completed,
    DetachedCancelled,
}

type JobFn = Box<dyn FnOnce() -> BlockingPayload + Send + 'static>;
pub type DnsHook = Arc<dyn Fn(&str, u16) -> io::Result<Vec<SocketAddr>> + Send + Sync>;

#[cfg_attr(target_family = "wasm", allow(dead_code))]
struct Slot {
    generation: u32,
    state: SlotState,
    owned_bytes: usize,
    result: Option<BlockingPayload>,
}

impl Slot {
    fn new() -> Self {
        Self {
            generation: 1,
            state: SlotState::Free,
            owned_bytes: 0,
            result: None,
        }
    }
}

#[cfg_attr(target_family = "wasm", allow(dead_code))]
struct QueuedJob {
    token: BlockingToken,
    work: JobFn,
}

#[cfg_attr(target_family = "wasm", allow(dead_code))]
struct PoolInner {
    config: BlockingConfig,
    slots: Vec<Slot>,
    free_slots: VecDeque<usize>,
    queue: VecDeque<QueuedJob>,
    active_workers: usize,
    idle_workers: usize,
    running_jobs: usize,
    detached_running: usize,
    outstanding_bytes: usize,
    closed: bool,
    #[cfg(not(target_family = "wasm"))]
    handles: Vec<JoinHandle<()>>,
    #[cfg(not(target_family = "wasm"))]
    exited_workers: usize,
}

#[cfg_attr(target_family = "wasm", allow(dead_code))]
struct SharedPool {
    mu: Mutex<PoolInner>,
    cv: Condvar,
    shutdown_cv: Condvar,
    #[cfg(not(target_family = "wasm"))]
    wake: Arc<BlockingWake>,
    peak_workers: AtomicUsize,
    late_discards: AtomicU64,
    peak_outstanding_bytes: AtomicUsize,
    fail_spawn_for_test: AtomicBool,
    dns_hook: Mutex<Option<DnsHook>>,
}

impl SharedPool {
    fn new(config: BlockingConfig) -> Self {
        let total_slots = config.max_workers.saturating_add(config.max_queue);
        let mut slots = Vec::with_capacity(total_slots);
        let mut free_slots = VecDeque::with_capacity(total_slots);
        for i in 0..total_slots {
            slots.push(Slot::new());
            free_slots.push_back(i);
        }
        Self {
            mu: Mutex::new(PoolInner {
                config,
                slots,
                free_slots,
                queue: VecDeque::with_capacity(config.max_queue),
                active_workers: 0,
                idle_workers: 0,
                running_jobs: 0,
                detached_running: 0,
                outstanding_bytes: 0,
                closed: false,
                #[cfg(not(target_family = "wasm"))]
                handles: Vec::new(),
                #[cfg(not(target_family = "wasm"))]
                exited_workers: 0,
            }),
            cv: Condvar::new(),
            shutdown_cv: Condvar::new(),
            #[cfg(not(target_family = "wasm"))]
            wake: Arc::new(BlockingWake::default()),
            peak_workers: AtomicUsize::new(0),
            late_discards: AtomicU64::new(0),
            peak_outstanding_bytes: AtomicUsize::new(0),
            fail_spawn_for_test: AtomicBool::new(false),
            dns_hook: Mutex::new(None),
        }
    }

    fn record_peak_workers(&self, active: usize) {
        let mut cur = self.peak_workers.load(Ordering::Relaxed);
        while active > cur {
            match self.peak_workers.compare_exchange_weak(
                cur,
                active,
                Ordering::Relaxed,
                Ordering::Relaxed,
            ) {
                Ok(_) => break,
                Err(v) => cur = v,
            }
        }
    }

    fn record_peak_bytes(&self, bytes: usize) {
        let mut cur = self.peak_outstanding_bytes.load(Ordering::Relaxed);
        while bytes > cur {
            match self.peak_outstanding_bytes.compare_exchange_weak(
                cur,
                bytes,
                Ordering::Relaxed,
                Ordering::Relaxed,
            ) {
                Ok(_) => break,
                Err(v) => cur = v,
            }
        }
    }
}

/// Bounded lazy native blocking worker pool owned by `Services`.
pub struct BlockingPool {
    shared: Arc<SharedPool>,
    gates: GateRegistry,
    last_synced_discards: u64,
}

impl std::fmt::Debug for BlockingPool {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BlockingPool")
            .field("active_workers", &self.active_workers())
            .field("queued", &self.queued())
            .field("inflight", &self.inflight())
            .field("outstanding_bytes", &self.outstanding_bytes())
            .finish()
    }
}

impl BlockingPool {
    /// Creates a new blocking pool without spawning any OS threads.
    pub fn new(config: BlockingConfig) -> Self {
        Self {
            shared: Arc::new(SharedPool::new(config)),
            gates: GateRegistry::default(),
            last_synced_discards: 0,
        }
    }

    pub fn config(&self) -> BlockingConfig {
        self.shared.mu.lock().unwrap().config
    }

    /// Replaces the controlled DNS hook (used in deterministic tests & benchmarks).
    pub fn set_dns_hook(&self, hook: Option<DnsHook>) {
        *self.shared.dns_hook.lock().unwrap() = hook;
    }

    /// Test helper: forces OS worker thread creation to fail to exercise startup rollback.
    pub fn set_fail_spawn_for_test(&self, fail: bool) {
        self.shared
            .fail_spawn_for_test
            .store(fail, Ordering::Relaxed);
    }

    #[cfg(not(target_family = "wasm"))]
    pub(crate) fn wake_sink(&self) -> Arc<dyn WakeSink> {
        Arc::clone(&self.shared.wake) as Arc<dyn WakeSink>
    }

    pub fn active_workers(&self) -> usize {
        self.shared.mu.lock().unwrap().active_workers
    }

    pub fn queued(&self) -> usize {
        self.shared.mu.lock().unwrap().queue.len()
    }

    pub fn inflight(&self) -> usize {
        self.shared.mu.lock().unwrap().running_jobs
    }

    pub fn detached_running(&self) -> usize {
        self.shared.mu.lock().unwrap().detached_running
    }

    pub fn outstanding_bytes(&self) -> usize {
        self.shared.mu.lock().unwrap().outstanding_bytes
    }

    pub fn peak_workers(&self) -> usize {
        self.shared.peak_workers.load(Ordering::Relaxed)
    }

    pub fn peak_outstanding_bytes(&self) -> usize {
        self.shared.peak_outstanding_bytes.load(Ordering::Relaxed)
    }

    pub fn late_discards(&self) -> u64 {
        self.shared.late_discards.load(Ordering::Relaxed)
    }

    /// Returns true if any non-detached blocking job is queued, running, or completed-unclaimed.
    pub fn has_pending_jobs(&self) -> bool {
        let inner = self.shared.mu.lock().unwrap();
        inner.slots.iter().any(|s| {
            matches!(
                s.state,
                SlotState::Queued | SlotState::Running | SlotState::Completed
            )
        })
    }

    pub(crate) fn sync_telemetry(&mut self, tel: &mut SchedulerTelemetry) {
        if !tel.enabled {
            return;
        }
        let discards = self.shared.late_discards.load(Ordering::Relaxed);
        if discards > self.last_synced_discards {
            tel.on_blocking_late_discards(discards - self.last_synced_discards);
            self.last_synced_discards = discards;
        }
        let live_bytes = self.outstanding_bytes() as u64;
        let peak_bytes = self.shared.peak_outstanding_bytes.load(Ordering::Relaxed) as u64;
        let peak_workers = self.peak_workers() as u64;
        tel.on_blocking_gauge(peak_workers, live_bytes, peak_bytes);
    }

    /// Creates a controlled barrier gate for deterministic concurrency tests/benchmarks.
    pub fn create_gate(&mut self) -> i64 {
        self.gates.create()
    }

    /// Releases all workers currently waiting on `gate_id`, returning how many were held.
    pub fn release_gate(&mut self, gate_id: i64) -> i64 {
        self.gates.release(gate_id)
    }

    /// Returns how many workers are currently held at `gate_id`.
    pub fn gate_waiters(&self, gate_id: i64) -> i64 {
        self.gates.waiters(gate_id)
    }

    /// Submits a native hostname DNS lookup job owning `host` (`String`) and `port`.
    #[cfg(not(target_family = "wasm"))]
    pub(crate) fn submit_dns(
        &mut self,
        host: String,
        port: u16,
        output_cap: usize,
        deadline: Option<Instant>,
        tel: &mut SchedulerTelemetry,
    ) -> Result<i64, i64> {
        let owned_bytes = host.len().saturating_add(output_cap).max(64);
        let hook = self.shared.dns_hook.lock().unwrap().clone();
        self.submit_fn(
            owned_bytes,
            deadline,
            Box::new(move || {
                let res = if let Some(h) = hook {
                    h(&host, port)
                } else {
                    (host.as_str(), port)
                        .to_socket_addrs()
                        .map(|it| it.collect::<Vec<_>>())
                };
                BlockingPayload::Dns(res)
            }),
            tel,
        )
    }

    /// Submits a native blocking file read job owning `path` (`PathBuf`) and bounded `max_bytes`.
    #[cfg(not(target_family = "wasm"))]
    pub(crate) fn submit_file_read(
        &mut self,
        path: PathBuf,
        max_bytes: usize,
        deadline: Option<Instant>,
        tel: &mut SchedulerTelemetry,
    ) -> Result<i64, i64> {
        let owned_bytes = path.as_os_str().len().saturating_add(max_bytes).max(64);
        self.submit_fn(
            owned_bytes,
            deadline,
            Box::new(move || {
                use std::io::Read;
                let res = (|| -> io::Result<Vec<u8>> {
                    let mut file = std::fs::File::open(&path)?;
                    let mut out = Vec::with_capacity(max_bytes.min(64 * 1024));
                    file.by_ref().take(max_bytes as u64).read_to_end(&mut out)?;
                    Ok(out)
                })();
                BlockingPayload::Bytes(res)
            }),
            tel,
        )
    }

    /// Submits a controlled blocking job (sleep, barrier gate wait, or echo) for tests/benchmarks.
    #[cfg(not(target_family = "wasm"))]
    pub(crate) fn submit_controlled(
        &mut self,
        mode: i64,
        param: i64,
        deadline: Option<Instant>,
        tel: &mut SchedulerTelemetry,
    ) -> Result<i64, i64> {
        match mode {
            BLOCKING_MODE_SLEEP_MS => {
                let Ok(ms) = u64::try_from(param) else {
                    return Err(BLOCKING_ERR_INVALID);
                };
                self.submit_fn(
                    64,
                    deadline,
                    Box::new(move || {
                        if ms > 0 {
                            std::thread::sleep(Duration::from_millis(ms));
                        }
                        BlockingPayload::Int(Ok(param))
                    }),
                    tel,
                )
            }
            BLOCKING_MODE_WAIT_GATE => {
                let Some(gate) = self.gates.get(param) else {
                    return Err(BLOCKING_ERR_INVALID);
                };
                self.submit_fn(
                    64,
                    deadline,
                    Box::new(move || BlockingPayload::Int(Ok(wait_on_gate(&gate)))),
                    tel,
                )
            }
            BLOCKING_MODE_ECHO => {
                let byte_size = usize::try_from(param.max(0)).unwrap_or(0);
                let owned_bytes = byte_size.max(64);
                self.submit_fn(
                    owned_bytes,
                    deadline,
                    Box::new(move || BlockingPayload::Int(Ok(param))),
                    tel,
                )
            }
            m if m >= BLOCKING_MODE_FFI_BASE => {
                let Some(f) = blocking_ffi_for_mode(m) else {
                    return Err(BLOCKING_ERR_INVALID);
                };
                self.submit_fn(
                    64,
                    deadline,
                    Box::new(move || BlockingPayload::Int(Ok(f(param)))),
                    tel,
                )
            }
            _ => Err(BLOCKING_ERR_INVALID),
        }
    }

    /// Core bounded submission accepting any `Send + 'static` job owning its inputs and outputs.
    pub(crate) fn submit_fn(
        &mut self,
        owned_bytes: usize,
        deadline: Option<Instant>,
        work: JobFn,
        tel: &mut SchedulerTelemetry,
    ) -> Result<i64, i64> {
        #[cfg(target_family = "wasm")]
        {
            let _ = (owned_bytes, deadline, work, tel);
            Err(BLOCKING_ERR_UNSUPPORTED)
        }
        #[cfg(not(target_family = "wasm"))]
        {
            if let Some(end) = deadline
                && Instant::now() >= end
            {
                return Err(BLOCKING_ERR_TIMED_OUT);
            }
            self.sync_telemetry(tel);

            let (token, need_spawn, peak_workers, live_bytes, peak_bytes) = {
                let mut inner = self.shared.mu.lock().unwrap();
                if inner.closed {
                    return Err(BLOCKING_ERR_CLOSED);
                }
                if owned_bytes > inner.config.max_owned_bytes
                    || inner.outstanding_bytes.saturating_add(owned_bytes)
                        > inner.config.max_owned_bytes
                {
                    drop(inner);
                    tel.on_blocking_budget_rejected();
                    return Err(BLOCKING_ERR_BUDGET);
                }
                // Hard admission cap: running + detached + queued must never exceed W + Q,
                // and waiting queue length must never exceed Q.
                let busy_workers = inner.running_jobs.saturating_add(inner.detached_running);
                let queue_full = inner.queue.len() >= inner.config.max_queue
                    && busy_workers >= inner.config.max_workers;
                let total_cap = inner
                    .config
                    .max_workers
                    .saturating_add(inner.config.max_queue);
                let live_total = busy_workers.saturating_add(inner.queue.len());
                if queue_full || live_total >= total_cap {
                    drop(inner);
                    tel.on_blocking_queue_full();
                    return Err(BLOCKING_ERR_QUEUE_FULL);
                }
                let Some(idx) = inner.free_slots.pop_front() else {
                    drop(inner);
                    tel.on_blocking_queue_full();
                    return Err(BLOCKING_ERR_QUEUE_FULL);
                };
                let generation = inner.slots[idx].generation;
                inner.slots[idx].state = SlotState::Queued;
                inner.slots[idx].owned_bytes = owned_bytes;
                inner.slots[idx].result = None;
                inner.outstanding_bytes = inner.outstanding_bytes.saturating_add(owned_bytes);
                let live_bytes = inner.outstanding_bytes;
                self.shared.record_peak_bytes(live_bytes);

                let token = BlockingToken {
                    index: idx as u32,
                    generation,
                };
                inner.queue.push_back(QueuedJob { token, work });

                // Spawn lazily whenever queued work exceeds idle workers and we are below max_workers.
                let need_spawn = inner.queue.len() > inner.idle_workers
                    && inner.active_workers < inner.config.max_workers;
                let spawned_now = if need_spawn {
                    inner.active_workers += 1;
                    self.shared.record_peak_workers(inner.active_workers);
                    true
                } else {
                    false
                };
                (
                    token,
                    spawned_now,
                    self.shared.peak_workers.load(Ordering::Relaxed),
                    live_bytes,
                    self.shared.peak_outstanding_bytes.load(Ordering::Relaxed),
                )
            };

            if need_spawn {
                let spawn_res = if self.shared.fail_spawn_for_test.load(Ordering::Relaxed) {
                    Err(io::Error::new(
                        io::ErrorKind::WouldBlock,
                        "injected blocking worker spawn failure",
                    ))
                } else {
                    let shared = Arc::clone(&self.shared);
                    std::thread::Builder::new()
                        .name("trout-blocking".into())
                        .stack_size(BLOCKING_WORKER_STACK_BYTES)
                        .spawn(move || worker_loop(shared))
                };
                match spawn_res {
                    Ok(handle) => {
                        let mut inner = self.shared.mu.lock().unwrap();
                        inner.handles.push(handle);
                        tel.on_thread_spawned();
                    }
                    Err(_) => {
                        let mut inner = self.shared.mu.lock().unwrap();
                        inner.active_workers = inner.active_workers.saturating_sub(1);
                        if inner.active_workers == 0 {
                            // No live workers exist to run the job; roll back admission cleanly.
                            inner.queue.retain(|j| j.token != token);
                            let idx = token.index as usize;
                            if inner.slots[idx].generation == token.generation
                                && inner.slots[idx].state == SlotState::Queued
                            {
                                let b = inner.slots[idx].owned_bytes;
                                inner.outstanding_bytes = inner.outstanding_bytes.saturating_sub(b);
                                inner.slots[idx].owned_bytes = 0;
                                inner.slots[idx].state = SlotState::Free;
                                inner.slots[idx].generation =
                                    BlockingToken::next_generation(inner.slots[idx].generation);
                                inner.free_slots.push_back(idx);
                            }
                            return Err(BLOCKING_ERR_SPAWN_FAILED);
                        }
                        // Existing live workers will drain the queued job.
                    }
                }
            }

            self.shared.cv.notify_one();
            tel.on_blocking_submitted(peak_workers as u64, live_bytes as u64, peak_bytes as u64);
            Ok(token.pack())
        }
    }

    /// Returns true if `raw_token` matches a live `Completed` slot (O(1), non-blocking).
    pub fn is_complete(&self, raw_token: i64) -> bool {
        let Some(token) = BlockingToken::unpack(raw_token) else {
            return false;
        };
        let inner = self.shared.mu.lock().unwrap();
        let idx = token.index as usize;
        idx < inner.slots.len()
            && inner.slots[idx].generation == token.generation
            && inner.slots[idx].state == SlotState::Completed
    }

    /// Claims a completed job's owned payload once, releasing its slot and byte budget.
    pub(crate) fn take_ready(
        &mut self,
        raw_token: i64,
        tel: &mut SchedulerTelemetry,
    ) -> Option<BlockingPayload> {
        let token = BlockingToken::unpack(raw_token)?;
        let (payload, live_bytes, peak_bytes, peak_workers) = {
            let mut inner = self.shared.mu.lock().unwrap();
            let idx = token.index as usize;
            if idx >= inner.slots.len()
                || inner.slots[idx].generation != token.generation
                || inner.slots[idx].state != SlotState::Completed
            {
                return None;
            }
            let payload = inner.slots[idx].result.take()?;
            let b = inner.slots[idx].owned_bytes;
            inner.outstanding_bytes = inner.outstanding_bytes.saturating_sub(b);
            inner.slots[idx].owned_bytes = 0;
            inner.slots[idx].state = SlotState::Free;
            inner.slots[idx].generation =
                BlockingToken::next_generation(inner.slots[idx].generation);
            inner.free_slots.push_back(idx);
            #[cfg(not(target_family = "wasm"))]
            if !inner.slots.iter().any(|s| s.state == SlotState::Completed) {
                self.shared.wake.clear_pending();
            }
            (
                payload,
                inner.outstanding_bytes,
                self.shared.peak_outstanding_bytes.load(Ordering::Relaxed),
                self.shared.peak_workers.load(Ordering::Relaxed),
            )
        };
        self.sync_telemetry(tel);
        tel.on_blocking_completed(peak_workers as u64, live_bytes as u64, peak_bytes as u64);
        Some(payload)
    }

    /// Cancels `raw_token`.
    ///
    /// - If `Queued`: prevents execution and reclaims slot + owned bytes immediately.
    /// - If `Running`: detaches the uninterruptible call so its late result will be discarded
    ///   when the worker finishes, keeping the worker & owned storage accounted for until exit.
    /// - If `Completed`: discards the unclaimed completed payload and frees slot + bytes.
    pub(crate) fn cancel(&mut self, raw_token: i64, tel: &mut SchedulerTelemetry) -> CancelOutcome {
        let Some(token) = BlockingToken::unpack(raw_token) else {
            return CancelOutcome::AlreadyDoneOrStale;
        };
        let (outcome, live_bytes, peak_bytes, peak_workers) = {
            let mut inner = self.shared.mu.lock().unwrap();
            let idx = token.index as usize;
            if idx >= inner.slots.len() || inner.slots[idx].generation != token.generation {
                return CancelOutcome::AlreadyDoneOrStale;
            }
            let outcome = match inner.slots[idx].state {
                SlotState::Queued => {
                    inner.queue.retain(|j| j.token != token);
                    let b = inner.slots[idx].owned_bytes;
                    inner.outstanding_bytes = inner.outstanding_bytes.saturating_sub(b);
                    inner.slots[idx].owned_bytes = 0;
                    inner.slots[idx].state = SlotState::Free;
                    inner.slots[idx].generation =
                        BlockingToken::next_generation(inner.slots[idx].generation);
                    inner.free_slots.push_back(idx);
                    CancelOutcome::QueuedCancelled
                }
                SlotState::Running => {
                    inner.slots[idx].state = SlotState::DetachedCancelled;
                    inner.running_jobs = inner.running_jobs.saturating_sub(1);
                    inner.detached_running = inner.detached_running.saturating_add(1);
                    CancelOutcome::DetachedRunning
                }
                SlotState::Completed => {
                    let _ = inner.slots[idx].result.take();
                    let b = inner.slots[idx].owned_bytes;
                    inner.outstanding_bytes = inner.outstanding_bytes.saturating_sub(b);
                    inner.slots[idx].owned_bytes = 0;
                    inner.slots[idx].state = SlotState::Free;
                    inner.slots[idx].generation =
                        BlockingToken::next_generation(inner.slots[idx].generation);
                    inner.free_slots.push_back(idx);
                    self.shared.late_discards.fetch_add(1, Ordering::Relaxed);
                    #[cfg(not(target_family = "wasm"))]
                    if !inner.slots.iter().any(|s| s.state == SlotState::Completed) {
                        self.shared.wake.clear_pending();
                    }
                    CancelOutcome::AlreadyDoneOrStale
                }
                SlotState::Free | SlotState::DetachedCancelled => CancelOutcome::AlreadyDoneOrStale,
            };
            (
                outcome,
                inner.outstanding_bytes,
                self.shared.peak_outstanding_bytes.load(Ordering::Relaxed),
                self.shared.peak_workers.load(Ordering::Relaxed),
            )
        };
        match outcome {
            CancelOutcome::QueuedCancelled => tel.on_blocking_cancelled_queued(),
            CancelOutcome::DetachedRunning => tel.on_blocking_cancelled_running(),
            CancelOutcome::AlreadyDoneOrStale => {}
        }
        tel.on_blocking_gauge(peak_workers as u64, live_bytes as u64, peak_bytes as u64);
        self.sync_telemetry(tel);
        outcome
    }

    /// Stops new admissions, cancels all queued work, wakes idle workers, and joins running
    /// workers up to `timeout` (or indefinitely if `timeout` is `None`).
    ///
    /// **Shutdown latency limit:** Because native OS calls like `getaddrinfo` cannot be
    /// forcibly interrupted portably without risking memory corruption, a bounded `timeout`
    /// waits until all active workers exit or the deadline expires, then detaches any still-stuck
    /// OS worker threads and reports them in `ShutdownReport::detached_workers`.
    pub(crate) fn shutdown(
        &mut self,
        timeout: Option<Duration>,
        tel: &mut SchedulerTelemetry,
    ) -> ShutdownReport {
        self.gates.release_all();
        #[cfg(target_family = "wasm")]
        {
            let mut inner = self.shared.mu.lock().unwrap();
            inner.closed = true;
            let _ = (timeout, tel);
            ShutdownReport {
                cancelled_queued: 0,
                joined_workers: 0,
                detached_workers: 0,
            }
        }
        #[cfg(not(target_family = "wasm"))]
        {
            let (cancelled_queued, handles_to_join, detached_workers) = {
                let mut inner = self.shared.mu.lock().unwrap();
                inner.closed = true;
                let mut cancelled = 0usize;
                while let Some(job) = inner.queue.pop_front() {
                    let idx = job.token.index as usize;
                    if inner.slots[idx].generation == job.token.generation
                        && inner.slots[idx].state == SlotState::Queued
                    {
                        let b = inner.slots[idx].owned_bytes;
                        inner.outstanding_bytes = inner.outstanding_bytes.saturating_sub(b);
                        inner.slots[idx].owned_bytes = 0;
                        inner.slots[idx].state = SlotState::Free;
                        inner.slots[idx].generation =
                            BlockingToken::next_generation(inner.slots[idx].generation);
                        inner.free_slots.push_back(idx);
                        cancelled += 1;
                    }
                }
                // Discard any unclaimed completed payloads.
                for idx in 0..inner.slots.len() {
                    if inner.slots[idx].state == SlotState::Completed {
                        let _ = inner.slots[idx].result.take();
                        let b = inner.slots[idx].owned_bytes;
                        inner.outstanding_bytes = inner.outstanding_bytes.saturating_sub(b);
                        inner.slots[idx].owned_bytes = 0;
                        inner.slots[idx].state = SlotState::Free;
                        inner.slots[idx].generation =
                            BlockingToken::next_generation(inner.slots[idx].generation);
                        inner.free_slots.push_back(idx);
                    }
                }
                self.shared.cv.notify_all();
                let deadline = timeout.and_then(|d| Instant::now().checked_add(d));
                while inner.active_workers > 0 {
                    match deadline {
                        None => {
                            inner = self.shared.shutdown_cv.wait(inner).unwrap();
                        }
                        Some(end) => {
                            let now = Instant::now();
                            if now >= end {
                                break;
                            }
                            // Do not break on `res.timed_out()` alone: on Windows,
                            // `Condvar::wait_timeout` can report a timeout slightly before
                            // `Instant::now() >= end`.
                            let (next, _) = self
                                .shared
                                .shutdown_cv
                                .wait_timeout(inner, end.saturating_duration_since(now))
                                .unwrap();
                            inner = next;
                        }
                    }
                }
                let remaining = inner.active_workers;
                let handles = if remaining == 0 {
                    std::mem::take(&mut inner.handles)
                } else {
                    // At least one uninterruptible worker is still stuck inside an OS call;
                    // detach handles so shutdown respects its bounded latency contract.
                    Vec::new()
                };
                (cancelled, handles, remaining)
            };

            let mut joined = 0usize;
            for h in handles_to_join {
                let _ = h.join();
                joined += 1;
                tel.on_thread_exited();
            }
            for _ in 0..cancelled_queued {
                tel.on_blocking_cancelled_queued();
            }
            self.sync_telemetry(tel);
            ShutdownReport {
                cancelled_queued,
                joined_workers: joined,
                detached_workers,
            }
        }
    }
}

impl Drop for BlockingPool {
    fn drop(&mut self) {
        let mut dummy = SchedulerTelemetry::disabled();
        // Best-effort bounded shutdown on process/service drop so stuck OS calls cannot hang drop.
        let _ = self.shutdown(Some(Duration::from_secs(2)), &mut dummy);
    }
}

#[cfg(not(target_family = "wasm"))]
fn worker_loop(shared: Arc<SharedPool>) {
    loop {
        let job = {
            let mut inner = shared.mu.lock().unwrap();
            let idle_dur = Duration::from_millis(inner.config.idle_timeout_ms);
            loop {
                if let Some(j) = inner.queue.pop_front() {
                    let idx = j.token.index as usize;
                    if idx < inner.slots.len()
                        && inner.slots[idx].generation == j.token.generation
                        && inner.slots[idx].state == SlotState::Queued
                    {
                        inner.slots[idx].state = SlotState::Running;
                        inner.running_jobs = inner.running_jobs.saturating_add(1);
                        break Some(j);
                    }
                    // Stale/cancelled entry: continue scanning queue.
                    continue;
                }
                if inner.closed {
                    break None;
                }
                inner.idle_workers = inner.idle_workers.saturating_add(1);
                let (next, res) = shared.cv.wait_timeout(inner, idle_dur).unwrap();
                inner = next;
                inner.idle_workers = inner.idle_workers.saturating_sub(1);
                if res.timed_out() && inner.queue.is_empty() {
                    // Idle teardown: exit worker thread cleanly; next submission will respawn lazily.
                    break None;
                }
            }
        };

        let Some(job) = job else {
            let mut inner = shared.mu.lock().unwrap();
            inner.active_workers = inner.active_workers.saturating_sub(1);
            inner.exited_workers = inner.exited_workers.saturating_add(1);
            if inner.active_workers == 0 {
                shared.shutdown_cv.notify_all();
            }
            return;
        };

        // Execute owned blocking work completely outside the pool mutex!
        let payload = (job.work)();

        let notify_owner = {
            let mut inner = shared.mu.lock().unwrap();
            let idx = job.token.index as usize;
            if idx < inner.slots.len() && inner.slots[idx].generation == job.token.generation {
                match inner.slots[idx].state {
                    SlotState::Running => {
                        inner.running_jobs = inner.running_jobs.saturating_sub(1);
                        if inner.closed {
                            // Pool closed while job was running; discard result and free slot.
                            let b = inner.slots[idx].owned_bytes;
                            inner.outstanding_bytes = inner.outstanding_bytes.saturating_sub(b);
                            inner.slots[idx].owned_bytes = 0;
                            inner.slots[idx].state = SlotState::Free;
                            inner.slots[idx].generation =
                                BlockingToken::next_generation(inner.slots[idx].generation);
                            inner.free_slots.push_back(idx);
                            shared.late_discards.fetch_add(1, Ordering::Relaxed);
                            false
                        } else {
                            inner.slots[idx].result = Some(payload);
                            inner.slots[idx].state = SlotState::Completed;
                            true
                        }
                    }
                    SlotState::DetachedCancelled => {
                        // Caller already cancelled and moved on; discard late result and reclaim.
                        inner.detached_running = inner.detached_running.saturating_sub(1);
                        let b = inner.slots[idx].owned_bytes;
                        inner.outstanding_bytes = inner.outstanding_bytes.saturating_sub(b);
                        inner.slots[idx].owned_bytes = 0;
                        inner.slots[idx].result = None;
                        inner.slots[idx].state = SlotState::Free;
                        inner.slots[idx].generation =
                            BlockingToken::next_generation(inner.slots[idx].generation);
                        inner.free_slots.push_back(idx);
                        shared.late_discards.fetch_add(1, Ordering::Relaxed);
                        false
                    }
                    _ => false,
                }
            } else {
                false
            }
        };

        if notify_owner {
            shared.wake.notify();
        }
    }
}

#[cfg(all(test, not(target_family = "wasm")))]
mod tests {
    use super::*;
    use std::sync::Barrier;

    #[test]
    fn lazy_startup_bounds_saturation_and_no_overflow_threads() {
        let cfg = BlockingConfig::validate(2, 2, 4096, 5_000).unwrap();
        let mut pool = BlockingPool::new(cfg);
        let mut tel = {
            let mut t = SchedulerTelemetry::disabled();
            t.set_enabled(true);
            t
        };

        // Strictly lazy: 0 OS threads before first submission.
        assert_eq!(pool.active_workers(), 0);
        assert_eq!(pool.peak_workers(), 0);

        // Reject invalid configs cleanly.
        assert!(BlockingConfig::validate(0, 2, 4096, 1000).is_none());
        assert!(BlockingConfig::validate(MAX_BLOCKING_WORKERS + 1, 2, 4096, 1000).is_none());
        assert!(BlockingConfig::validate(2, 0, 4096, 1000).is_none());
        assert!(BlockingConfig::validate(2, MAX_BLOCKING_QUEUE + 1, 4096, 1000).is_none());
        assert!(BlockingConfig::validate(2, 2, 100, 1000).is_none());
        assert!(BlockingConfig::validate(2, 2, 4096, 5).is_none());

        // Hold both workers (W=2) behind a gate, queue Q=2 more, and verify W+Q+1 returns QueueFull!
        let gate = pool.create_gate();
        let t1 = pool
            .submit_controlled(BLOCKING_MODE_WAIT_GATE, gate, None, &mut tel)
            .unwrap();
        let t2 = pool
            .submit_controlled(BLOCKING_MODE_WAIT_GATE, gate, None, &mut tel)
            .unwrap();
        // Wait until both workers are actually parked inside the gate.
        let wait_start = Instant::now();
        while pool.gate_waiters(gate) < 2 {
            assert!(wait_start.elapsed() < Duration::from_secs(5));
            std::thread::sleep(Duration::from_millis(1));
        }
        assert_eq!(pool.active_workers(), 2);
        assert_eq!(pool.peak_workers(), 2);

        // Submit Q=2 queued jobs -> succeed!
        let t3 = pool
            .submit_controlled(BLOCKING_MODE_ECHO, 33, None, &mut tel)
            .unwrap();
        let t4 = pool
            .submit_controlled(BLOCKING_MODE_ECHO, 44, None, &mut tel)
            .unwrap();
        assert_eq!(pool.queued(), 2);

        // W+Q+1 submission MUST fail immediately with QueueFull without spawning overflow thread!
        assert_eq!(
            pool.submit_controlled(BLOCKING_MODE_ECHO, 55, None, &mut tel),
            Err(BLOCKING_ERR_QUEUE_FULL)
        );
        assert_eq!(pool.peak_workers(), 2);

        // Cancel one queued job (t4) before execution -> frees slot & allows a new submission.
        assert_eq!(pool.cancel(t4, &mut tel), CancelOutcome::QueuedCancelled);
        let t5 = pool
            .submit_controlled(BLOCKING_MODE_ECHO, 55, None, &mut tel)
            .unwrap();

        // Release gate -> all remaining jobs complete cleanly via WakeSink.
        assert_eq!(pool.release_gate(gate), 2);
        let wake = pool.wake_sink();
        for (tok, expected) in [(t1, 1), (t2, 1), (t3, 33), (t5, 55)] {
            while !pool.is_complete(tok) {
                wake.wait_until(Some(Instant::now() + Duration::from_millis(50)));
            }
            match pool.take_ready(tok, &mut tel) {
                Some(BlockingPayload::Int(Ok(v))) => assert_eq!(v, expected),
                other => panic!("unexpected payload for {tok}: {other:?}"),
            }
        }
        // Claiming a token twice returns None (no double resume).
        assert!(pool.take_ready(t5, &mut tel).is_none());
        assert_eq!(pool.outstanding_bytes(), 0);

        let report = pool.shutdown(Some(Duration::from_secs(5)), &mut tel);
        assert_eq!(report.detached_workers, 0);
        assert_eq!(report.joined_workers, 2);
        assert_eq!(pool.active_workers(), 0);
    }

    static FFI_GATE: AtomicBool = AtomicBool::new(false);
    static FFI_STARTED: AtomicUsize = AtomicUsize::new(0);

    extern "C" fn ffi_block_until_released(x: i64) -> i64 {
        FFI_STARTED.fetch_add(1, Ordering::SeqCst);
        let start = Instant::now();
        while !FFI_GATE.load(Ordering::SeqCst) && start.elapsed() < Duration::from_secs(10) {
            std::thread::sleep(Duration::from_millis(1));
        }
        x * 2
    }

    #[test]
    fn blocking_ffi_does_not_starve_siblings_and_cancel_keeps_accounting() {
        assert_eq!(register_blocking_ffi(7, ffi_block_until_released), 0);
        assert_eq!(
            register_blocking_ffi(BLOCKING_FFI_MAX_ID + 1, ffi_block_until_released),
            BLOCKING_ERR_INVALID
        );
        let cfg = BlockingConfig::validate(2, 4, 4096, 5_000).unwrap();
        let mut pool = BlockingPool::new(cfg);
        let mut tel = SchedulerTelemetry::disabled();

        // Unregistered ids are refused rather than guessed.
        assert_eq!(
            pool.submit_controlled(BLOCKING_MODE_FFI_BASE + 200, 1, None, &mut tel),
            Err(BLOCKING_ERR_INVALID)
        );

        let blocked = pool
            .submit_controlled(BLOCKING_MODE_FFI_BASE + 7, 21, None, &mut tel)
            .unwrap();
        let start = Instant::now();
        while FFI_STARTED.load(Ordering::SeqCst) < 1 {
            assert!(start.elapsed() < Duration::from_secs(5));
            std::thread::sleep(Duration::from_millis(1));
        }
        // A sibling completes while the foreign call still blocks its worker.
        let sibling = pool
            .submit_controlled(BLOCKING_MODE_ECHO, 5, None, &mut tel)
            .unwrap();
        let wake = pool.wake_sink();
        let start = Instant::now();
        while !pool.is_complete(sibling) {
            assert!(start.elapsed() < Duration::from_secs(5));
            wake.wait_until(Some(Instant::now() + Duration::from_millis(20)));
        }
        assert!(!pool.is_complete(blocked));
        assert!(matches!(
            pool.take_ready(sibling, &mut tel),
            Some(BlockingPayload::Int(Ok(5)))
        ));

        // Cancelling the running foreign call detaches it; its storage stays accounted for.
        assert_eq!(
            pool.cancel(blocked, &mut tel),
            CancelOutcome::DetachedRunning
        );
        assert_eq!(pool.detached_running(), 1);
        assert_eq!(pool.outstanding_bytes(), 64);
        FFI_GATE.store(true, Ordering::SeqCst);
        let start = Instant::now();
        while pool.late_discards() < 1 {
            assert!(start.elapsed() < Duration::from_secs(5));
            std::thread::sleep(Duration::from_millis(1));
        }
        assert!(pool.take_ready(blocked, &mut tel).is_none());
        assert_eq!(pool.detached_running(), 0);
        assert_eq!(pool.outstanding_bytes(), 0);

        // A finished foreign call returns its value through the owned payload.
        let done = pool
            .submit_controlled(BLOCKING_MODE_FFI_BASE + 7, 4, None, &mut tel)
            .unwrap();
        let start = Instant::now();
        while !pool.is_complete(done) {
            assert!(start.elapsed() < Duration::from_secs(5));
            wake.wait_until(Some(Instant::now() + Duration::from_millis(20)));
        }
        assert!(matches!(
            pool.take_ready(done, &mut tel),
            Some(BlockingPayload::Int(Ok(8)))
        ));
        pool.shutdown(Some(Duration::from_secs(5)), &mut tel);
    }

    #[test]
    fn cancel_running_discards_late_result_across_slot_reuse_and_enforces_byte_budget() {
        let cfg = BlockingConfig::validate(2, 1, 1024, 5_000).unwrap();
        let mut pool = BlockingPool::new(cfg);
        let mut tel = {
            let mut t = SchedulerTelemetry::disabled();
            t.set_enabled(true);
            t
        };

        // Budget exceeded rejected before admission.
        assert_eq!(
            pool.submit_controlled(BLOCKING_MODE_ECHO, 2048, None, &mut tel),
            Err(BLOCKING_ERR_BUDGET)
        );
        // Expired deadline rejected immediately.
        assert_eq!(
            pool.submit_controlled(
                BLOCKING_MODE_ECHO,
                1,
                Some(Instant::now() - Duration::from_millis(1)),
                &mut tel
            ),
            Err(BLOCKING_ERR_TIMED_OUT)
        );

        let gate = pool.create_gate();
        let t_held = pool
            .submit_controlled(BLOCKING_MODE_WAIT_GATE, gate, None, &mut tel)
            .unwrap();
        let start = Instant::now();
        while pool.gate_waiters(gate) < 1 {
            assert!(start.elapsed() < Duration::from_secs(5));
            std::thread::sleep(Duration::from_millis(1));
        }

        // Cancel the running job -> detached immediately, bytes remain accounted for until finish!
        assert_eq!(
            pool.cancel(t_held, &mut tel),
            CancelOutcome::DetachedRunning
        );
        assert_eq!(pool.detached_running(), 1);
        assert_eq!(pool.outstanding_bytes(), 64);

        // Submit and complete another job on the 2nd worker while 1st worker is detached.
        let t_other = pool
            .submit_controlled(BLOCKING_MODE_ECHO, 99, None, &mut tel)
            .unwrap();
        let wake = pool.wake_sink();
        while !pool.is_complete(t_other) {
            wake.wait_until(Some(Instant::now() + Duration::from_millis(50)));
        }
        match pool.take_ready(t_other, &mut tel) {
            Some(BlockingPayload::Int(Ok(99))) => {}
            other => panic!("unexpected payload: {other:?}"),
        }

        // Release the detached job -> its late completion is discarded without touching t_held or new slots!
        assert_eq!(pool.release_gate(gate), 1);
        let start = Instant::now();
        while pool.late_discards() < 1 {
            assert!(start.elapsed() < Duration::from_secs(5));
            std::thread::sleep(Duration::from_millis(1));
        }
        assert!(!pool.is_complete(t_held));
        assert!(pool.take_ready(t_held, &mut tel).is_none());
        assert_eq!(pool.detached_running(), 0);
        assert_eq!(pool.outstanding_bytes(), 0);

        // Reuse every slot cleanly across multiple rounds (generation increments prevent ABA).
        for round in 0..8i64 {
            let tok = pool
                .submit_controlled(BLOCKING_MODE_ECHO, 100 + round, None, &mut tel)
                .unwrap();
            assert_ne!(tok, t_held, "reused slot must carry a fresh generation");
            while !pool.is_complete(tok) {
                wake.wait_until(Some(Instant::now() + Duration::from_millis(50)));
            }
            match pool.take_ready(tok, &mut tel) {
                Some(BlockingPayload::Int(Ok(v))) => assert_eq!(v, 100 + round),
                other => panic!("unexpected payload: {other:?}"),
            }
        }

        let report = pool.shutdown(Some(Duration::from_secs(5)), &mut tel);
        assert_eq!(report.detached_workers, 0);
        assert_eq!(pool.outstanding_bytes(), 0);
    }

    #[test]
    fn spawn_failure_rolls_back_and_idle_teardown_exits_and_recreates() {
        // 1. Spawn failure rolls back slot and bytes cleanly.
        let cfg = BlockingConfig::validate(2, 2, 4096, 30).unwrap();
        let mut pool = BlockingPool::new(cfg);
        let mut tel = {
            let mut t = SchedulerTelemetry::disabled();
            t.set_enabled(true);
            t
        };
        pool.set_fail_spawn_for_test(true);
        assert_eq!(
            pool.submit_controlled(BLOCKING_MODE_ECHO, 7, None, &mut tel),
            Err(BLOCKING_ERR_SPAWN_FAILED)
        );
        assert_eq!(pool.active_workers(), 0);
        assert_eq!(pool.outstanding_bytes(), 0);
        assert_eq!(pool.queued(), 0);

        // 2. Clearing failure allows lazy spawn, idle teardown exits cleanly, and subsequent work respawns!
        pool.set_fail_spawn_for_test(false);
        let wake = pool.wake_sink();
        let t1 = pool
            .submit_controlled(BLOCKING_MODE_ECHO, 7, None, &mut tel)
            .unwrap();
        while !pool.is_complete(t1) {
            wake.wait_until(Some(Instant::now() + Duration::from_millis(50)));
        }
        assert!(matches!(
            pool.take_ready(t1, &mut tel),
            Some(BlockingPayload::Int(Ok(7)))
        ));
        assert_eq!(pool.active_workers(), 1);

        // Wait for 30ms idle timeout to tear down the idle worker.
        let start = Instant::now();
        while pool.active_workers() > 0 {
            assert!(start.elapsed() < Duration::from_secs(5));
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(pool.active_workers(), 0);

        // Subsequent job lazily recreates a worker and completes!
        let t2 = pool
            .submit_controlled(BLOCKING_MODE_ECHO, 8, None, &mut tel)
            .unwrap();
        while !pool.is_complete(t2) {
            wake.wait_until(Some(Instant::now() + Duration::from_millis(50)));
        }
        assert!(matches!(
            pool.take_ready(t2, &mut tel),
            Some(BlockingPayload::Int(Ok(8)))
        ));
        assert_eq!(pool.active_workers(), 1);

        // 3. Repeated create/destroy cycles with controlled DNS hook + barrier-held shutdown.
        let report = pool.shutdown(Some(Duration::from_secs(5)), &mut tel);
        assert_eq!(report.detached_workers, 0);

        for _ in 0..4 {
            let mut p2 = BlockingPool::new(BlockingConfig::validate(2, 4, 4096, 5_000).unwrap());
            let entered = Arc::new(Barrier::new(2));
            let release = Arc::new(Barrier::new(2));
            let e2 = Arc::clone(&entered);
            let r2 = Arc::clone(&release);
            p2.set_dns_hook(Some(Arc::new(move |_host, port| {
                e2.wait();
                r2.wait();
                Ok(vec![SocketAddr::from(([127, 0, 0, 1], port))])
            })));
            let tok = p2
                .submit_dns("controlled.test".into(), 8080, 128, None, &mut tel)
                .unwrap();
            entered.wait();
            release.wait();
            let w2 = p2.wake_sink();
            while !p2.is_complete(tok) {
                w2.wait_until(Some(Instant::now() + Duration::from_millis(50)));
            }
            match p2.take_ready(tok, &mut tel) {
                Some(BlockingPayload::Dns(Ok(addrs))) => {
                    assert_eq!(addrs, vec![SocketAddr::from(([127, 0, 0, 1], 8080))]);
                }
                other => panic!("unexpected DNS payload: {other:?}"),
            }
            let r = p2.shutdown(Some(Duration::from_secs(5)), &mut tel);
            assert_eq!(r.detached_workers, 0);
        }
    }
}
