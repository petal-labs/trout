//! Scoped, value-only workers and pool-owned synchronization objects.
use crate::executor::{
    EXEC_ERR_CLOSED, EXEC_ERR_INVALID, EXEC_ERR_QUEUE_FULL, EXEC_ERR_UNSUPPORTED, EXEC_OUTCOME_OK,
    EXEC_QUERY_IS_CLOSED, ExecGroupBridge, ExecutorConfig, PersistentExecutor,
};
use crate::services::ExecBridge;
use crate::standard_io::{CoreCtx, FileTable, Op, Subsystem, SubsystemState, process};
use crate::telemetry::ThreadDispatchStats;
use std::cell::RefCell;
use std::collections::{BTreeMap, HashSet};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::ThreadId;

const INVALID: i64 = -1;
const UNSUPPORTED: i64 = -4;
const WOULD_BLOCK: i64 = -5;
const DEADLOCK: i64 = -6;
const SPAWN_FAILED: i64 = -7;
const OPS: &[(Op, &str)] = &[
    (Op::ThreadSupported, "thread_supported"),
    (Op::ThreadAtomicNew, "thread_atomic_new"),
    (Op::ThreadAtomicLoad, "thread_atomic_load"),
    (Op::ThreadAtomicStore, "thread_atomic_store"),
    (Op::ThreadAtomicSwap, "thread_atomic_swap"),
    (Op::ThreadAtomicAdd, "thread_atomic_add"),
    (Op::ThreadAtomicCas, "thread_atomic_cas"),
    (Op::ThreadMutexNew, "thread_mutex_new"),
    (Op::ThreadRwNew, "thread_rw_new"),
    (Op::ThreadLockRead, "thread_lock_read"),
    (Op::ThreadLockWrite, "thread_lock_write"),
    (Op::ThreadUnlock, "thread_unlock"),
    (Op::ThreadValueGet, "thread_value_get"),
    (Op::ThreadValueSet, "thread_value_set"),
    (Op::ThreadSemaphoreNew, "thread_semaphore_new"),
    (Op::ThreadAcquire, "thread_acquire"),
    (Op::ThreadTryAcquire, "thread_try_acquire"),
    (Op::ThreadRelease, "thread_release"),
    (Op::ThreadBarrierNew, "thread_barrier_new"),
    (Op::ThreadWait, "thread_wait"),
    (Op::ThreadYield, "thread_yield"),
    (Op::ExecutorNew, "executor_new"),
    (Op::ExecutorWarmUp, "executor_warm_up"),
    (Op::ExecutorShutdown, "executor_shutdown"),
    (Op::ExecutorQuery, "executor_query"),
    (Op::ExecutorGroupAttach, "executor_group_attach"),
    (Op::ExecutorGroupPoll, "executor_group_poll"),
    (Op::ExecutorGroupCancel, "executor_group_cancel"),
];
pub fn named(s: &str) -> Option<Op> {
    let suffix = s.strip_prefix("core::")?;
    OPS.iter().find(|(_, n)| *n == suffix).map(|(op, _)| *op)
}
pub fn operation(n: i64) -> Option<Op> {
    let i = n.checked_sub(Op::ThreadSupported as i64)?;
    OPS.get(usize::try_from(i).ok()?).map(|(op, _)| *op)
}
pub(crate) fn is_executor_op(op: Op) -> bool {
    matches!(
        op,
        Op::ExecutorNew
            | Op::ExecutorWarmUp
            | Op::ExecutorShutdown
            | Op::ExecutorQuery
            | Op::ExecutorGroupAttach
            | Op::ExecutorGroupPoll
            | Op::ExecutorGroupCancel
    )
}
pub fn output_op(op: Op) -> bool {
    matches!(
        op,
        Op::ThreadAtomicLoad
            | Op::ThreadAtomicSwap
            | Op::ThreadAtomicAdd
            | Op::ThreadAtomicCas
            | Op::ThreadValueGet
    )
}
pub fn creates(op: Op) -> bool {
    matches!(
        op,
        Op::ThreadAtomicNew
            | Op::ThreadMutexNew
            | Op::ThreadRwNew
            | Op::ThreadSemaphoreNew
            | Op::ThreadBarrierNew
            | Op::ExecutorNew
    )
}
#[derive(Debug)]
enum Object {
    Atomic(i64),
    Value {
        bytes: Vec<u8>,
        shared_readers: bool,
        readers: HashSet<ThreadId>,
        writer: Option<ThreadId>,
    },
    Semaphore(i64),
    Barrier {
        parties: i64,
        arrived: i64,
        generation: u64,
    },
}
#[derive(Debug, Default)]
struct Store {
    next: i64,
    objects: BTreeMap<i64, Object>,
}
#[derive(Debug, Default)]
pub(crate) struct Registry {
    store: Mutex<Store>,
    changed: Condvar,
}
#[derive(Debug, Default)]
pub(crate) struct Resources {
    registry: Arc<Registry>,
    owned: BTreeMap<i64, usize>,
    next_executor: i64,
    executors: BTreeMap<i64, (usize, Arc<PersistentExecutor>)>,
}
#[derive(Default)]
struct DispatchMetrics {
    yields: AtomicU64,
    parks: AtomicU64,
}
#[derive(Clone)]
struct Worker {
    registry: Arc<Registry>,
    schedule: Option<Arc<Schedule>>,
    metrics: Option<Arc<DispatchMetrics>>,
    index: usize,
}
thread_local! {static WORKER: RefCell<Option<Worker>> = const { RefCell::new(None) };}
#[derive(Default)]
struct Schedule {
    state: Mutex<Turn>,
    changed: Condvar,
}
#[derive(Default)]
// Only the selected worker may execute user code. A parked peer retries
// after the registry has progressed, without depending on host wakeup order.
struct Turn {
    running: usize,
    done: [bool; 2],
    blocked: [bool; 2],
    progress: u64,
    blocked_at: [u64; 2],
    events: Vec<String>,
}

impl Schedule {
    fn switch(&self, i: usize, blocked: bool) -> bool {
        let mut s = self.state.lock().unwrap();
        let other = 1 - i;
        if s.done[other] || (s.blocked[other] && s.blocked_at[other] == s.progress) {
            return !blocked;
        }
        s.blocked[i] = blocked;
        s.blocked_at[i] = s.progress;
        s.running = other;
        s.events.push(format!(
            "thread.{} {i} {other}",
            if blocked { "park" } else { "yield" }
        ));
        self.changed.notify_all();
        let mut s = self.changed.wait_while(s, |s| s.running != i).unwrap();
        s.blocked[i] = false;
        true
    }
    fn progress(&self) {
        let mut s = self.state.lock().unwrap();
        s.progress = s.progress.wrapping_add(1);
    }
    fn run(&self, i: usize, body: impl FnOnce()) {
        let s = self.state.lock().unwrap();
        drop(self.changed.wait_while(s, |s| s.running != i).unwrap());
        body();
        let mut s = self.state.lock().unwrap();
        s.done[i] = true;
        s.events.push(format!("thread.finish {i}"));
        s.running = 1 - i;
        self.changed.notify_all();
    }
}

// Thread objects draw ids from their own registry, so they never take part in the
// highest-id-first release loop: pool exit drops them first, before any other handle.
impl SubsystemState for Resources {
    fn subsystem(&self) -> Subsystem {
        Subsystem::Thread
    }
    fn last_owned(&self, _start: usize, _extent: usize) -> Option<i64> {
        None
    }
    fn close(&mut self, _core: &mut CoreCtx<'_>, _id: i64) -> bool {
        false
    }
    fn active(&self) -> usize {
        Resources::active(self)
    }
    fn release_first(&mut self, start: usize, extent: usize) {
        self.release(start, extent);
    }
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
    fn as_any_mut(&mut self) -> &mut dyn std::any::Any {
        self
    }
}
fn worker() -> Option<Worker> {
    WORKER.with_borrow(Clone::clone)
}
impl Resources {
    fn registry(&self) -> Arc<Registry> {
        worker().map_or_else(|| self.registry.clone(), |w| w.registry)
    }
    pub(crate) fn active(&self) -> usize {
        self.owned.len() + self.executors.len()
    }
    pub(crate) fn release(&mut self, start: usize, extent: usize) {
        if !self.executors.is_empty() {
            let mut to_stop = Vec::new();
            self.executors.retain(|_, (o, exec)| {
                if o.checked_sub(start).is_some_and(|n| n < extent) {
                    to_stop.push(Arc::clone(exec));
                    false
                } else {
                    true
                }
            });
            for exec in to_stop {
                let _ = exec.shutdown();
            }
        }
        if self.owned.is_empty() {
            return;
        }
        let registry = self.registry();
        let mut store = registry.store.lock().unwrap();
        self.owned.retain(|id, o| {
            if o.checked_sub(start).is_some_and(|n| n < extent) {
                store.objects.remove(id);
                false
            } else {
                true
            }
        });
        registry.changed.notify_all();
    }
    pub(crate) fn input(&mut self, op: Op, bytes: &[u8], id: i64, owner: usize) -> i64 {
        if cfg!(target_family = "wasm") {
            return UNSUPPORTED;
        }
        if op == Op::ThreadSupported {
            return 1;
        }
        let w = worker();
        if op == Op::ThreadYield {
            if let Some(w) = &w {
                if let Some(m) = &w.metrics {
                    m.yields.fetch_add(1, Ordering::Relaxed);
                }
                if let Some(s) = &w.schedule {
                    s.switch(w.index, false);
                } else {
                    std::thread::yield_now();
                }
            } else {
                std::thread::yield_now();
            }
            return 0;
        }
        let registry = self.registry();
        let mut store = registry.store.lock().unwrap();
        if creates(op) {
            let object = match op {
                Op::ThreadMutexNew | Op::ThreadRwNew if !bytes.is_empty() => Object::Value {
                    bytes: bytes.to_vec(),
                    shared_readers: op == Op::ThreadRwNew,
                    readers: HashSet::new(),
                    writer: None,
                },
                Op::ThreadAtomicNew => match word(bytes) {
                    Some(n) => Object::Atomic(n),
                    None => return INVALID,
                },
                Op::ThreadSemaphoreNew => match word(bytes) {
                    Some(n) if n >= 0 => Object::Semaphore(n),
                    _ => return INVALID,
                },
                Op::ThreadBarrierNew => match word(bytes) {
                    Some(n) if n > 0 => Object::Barrier {
                        parties: n,
                        arrived: 0,
                        generation: 0,
                    },
                    _ => return INVALID,
                },
                _ => return INVALID,
            };
            let Some(id) = store.next.checked_add(1) else {
                return INVALID;
            };
            store.next = id;
            store.objects.insert(id, object);
            self.owned.insert(id, owner);
            return id;
        }
        let tid = std::thread::current().id();
        let mut waiting_generation = None;
        loop {
            let Some(obj) = store.objects.get_mut(&id) else {
                return INVALID;
            };
            let result = match (op, obj) {
                (Op::ThreadAtomicStore, Object::Atomic(v)) => word(bytes)
                    .map(|n| {
                        *v = n;
                        0
                    })
                    .unwrap_or(INVALID),
                (Op::ThreadAcquire | Op::ThreadTryAcquire, Object::Semaphore(n)) if *n > 0 => {
                    *n -= 1;
                    0
                }
                (Op::ThreadTryAcquire, Object::Semaphore(_)) => return WOULD_BLOCK,
                (Op::ThreadAcquire, Object::Semaphore(_)) => WOULD_BLOCK,
                (Op::ThreadRelease, Object::Semaphore(n)) => match n.checked_add(1) {
                    Some(v) => {
                        *n = v;
                        0
                    }
                    None => return INVALID,
                },
                (
                    Op::ThreadWait,
                    Object::Barrier {
                        parties,
                        arrived,
                        generation,
                    },
                ) => {
                    if let Some(prior) = waiting_generation {
                        if *generation == prior { WOULD_BLOCK } else { 0 }
                    } else {
                        *arrived += 1;
                        if *arrived == *parties {
                            *arrived = 0;
                            *generation = generation.wrapping_add(1);
                            1
                        } else {
                            waiting_generation = Some(*generation);
                            WOULD_BLOCK
                        }
                    }
                }
                (
                    Op::ThreadLockRead | Op::ThreadLockWrite,
                    Object::Value {
                        shared_readers,
                        readers,
                        writer,
                        ..
                    },
                ) => {
                    if *writer == Some(tid) || readers.contains(&tid) {
                        return DEADLOCK;
                    }
                    if writer.is_some()
                        || (!readers.is_empty() && (op == Op::ThreadLockWrite || !*shared_readers))
                    {
                        WOULD_BLOCK
                    } else if op == Op::ThreadLockRead {
                        readers.insert(tid);
                        0
                    } else {
                        *writer = Some(tid);
                        0
                    }
                }
                (
                    Op::ThreadUnlock,
                    Object::Value {
                        readers, writer, ..
                    },
                ) => {
                    if *writer == Some(tid) {
                        *writer = None;
                        0
                    } else if readers.remove(&tid) {
                        0
                    } else {
                        return INVALID;
                    }
                }
                (
                    Op::ThreadValueSet,
                    Object::Value {
                        bytes: stored,
                        writer,
                        ..
                    },
                ) if *writer == Some(tid) && stored.len() == bytes.len() => {
                    stored.copy_from_slice(bytes);
                    0
                }
                _ => return INVALID,
            };
            if result != WOULD_BLOCK {
                registry.changed.notify_all();
                if let Some(w) = &w
                    && let Some(s) = &w.schedule
                {
                    s.progress();
                }
                return result;
            }
            if w.is_none() {
                if waiting_generation.is_some()
                    && let Some(Object::Barrier { arrived, .. }) = store.objects.get_mut(&id)
                {
                    *arrived -= 1;
                }
                return DEADLOCK;
            }
            if let Some(w) = &w
                && let Some(m) = &w.metrics
            {
                m.parks.fetch_add(1, Ordering::Relaxed);
            }
            if let Some(w) = &w
                && let Some(s) = &w.schedule
            {
                drop(store);
                let runnable = s.switch(w.index, true);
                store = registry.store.lock().unwrap();
                if !runnable {
                    if waiting_generation.is_some()
                        && let Some(Object::Barrier { arrived, .. }) = store.objects.get_mut(&id)
                    {
                        *arrived -= 1;
                    }
                    return DEADLOCK;
                }
            } else {
                store = registry.changed.wait(store).unwrap();
            }
        }
    }
    pub(crate) fn output(&self, op: Op, bytes: &mut [u8], id: i64) -> i64 {
        if cfg!(target_family = "wasm") {
            return UNSUPPORTED;
        }
        let r = self.registry();
        let mut s = r.store.lock().unwrap();
        match s.objects.get_mut(&id) {
            Some(Object::Atomic(value)) => {
                let original = *value;
                let Some(input) = bytes.get(..8).and_then(word) else {
                    return INVALID;
                };
                match op {
                    Op::ThreadAtomicLoad if bytes.len() == 8 => {}
                    Op::ThreadAtomicAdd if bytes.len() == 8 => *value = value.wrapping_add(input),
                    Op::ThreadAtomicSwap if bytes.len() == 8 => *value = input,
                    Op::ThreadAtomicCas if bytes.len() == 16 => {
                        if *value == input {
                            *value = word(&bytes[8..]).unwrap();
                        }
                    }
                    _ => return INVALID,
                }
                bytes[..8].copy_from_slice(&original.to_ne_bytes());
                0
            }
            Some(Object::Value {
                bytes: stored,
                readers,
                writer,
                ..
            }) if op == Op::ThreadValueGet && stored.len() == bytes.len() => {
                let who = std::thread::current().id();
                if *writer != Some(who) && !readers.contains(&who) {
                    return INVALID;
                }
                bytes.copy_from_slice(stored);
                0
            }
            _ => INVALID,
        }
    }
}
fn word(b: &[u8]) -> Option<i64> {
    Some(i64::from_ne_bytes(b.try_into().ok()?))
}

fn run_worker(
    index: usize,
    registry: &Arc<Registry>,
    schedule: &Option<Arc<Schedule>>,
    metrics: &Option<Arc<DispatchMetrics>>,
    f: impl FnOnce(),
) {
    WORKER.set(Some(Worker {
        registry: registry.clone(),
        schedule: schedule.clone(),
        metrics: metrics.clone(),
        index,
    }));
    if let Some(s) = schedule {
        s.run(index, f);
    } else {
        f();
    }
    WORKER.set(None);
}
fn dispatch(
    registry: Arc<Registry>,
    sim: bool,
    telemetry_enabled: bool,
    left: impl FnOnce() + Send,
    right: impl FnOnce(),
) -> (i64, Vec<String>, ThreadDispatchStats) {
    if worker().is_some() {
        return (DEADLOCK, Vec::new(), ThreadDispatchStats::default());
    }
    let schedule = sim.then(|| Arc::new(Schedule::default()));
    let metrics = telemetry_enabled.then(|| Arc::new(DispatchMetrics::default()));
    let mut spawned = false;
    let code = std::thread::scope(|scope| {
        let Ok(first) = std::thread::Builder::new().spawn_scoped(scope, || {
            run_worker(0, &registry, &schedule, &metrics, left)
        }) else {
            return SPAWN_FAILED;
        };
        spawned = true;
        run_worker(1, &registry, &schedule, &metrics, right);
        if first.join().is_ok() { 0 } else { INVALID }
    });
    let mut events = Vec::new();
    if let Some(s) = schedule {
        events.push("thread.scope.begin".into());
        events.append(&mut s.state.lock().unwrap().events);
        events.push("thread.scope.join".into());
    }
    let stats = if let Some(m) = metrics {
        ThreadDispatchStats {
            threads_spawned: u64::from(spawned),
            peak_threads: if spawned { 2 } else { 1 },
            yields: m.yields.load(Ordering::Relaxed),
            parks: m.parks.load(Ordering::Relaxed),
        }
    } else {
        ThreadDispatchStats::default()
    };
    (code, events, stats)
}
/// Execute two interpreted workers under the same deterministic synchronization scheduler.
pub fn simulate(
    files: &mut crate::standard_io::FileTable,
    left: impl FnOnce() + Send,
    right: impl FnOnce(),
) -> i64 {
    if cfg!(target_family = "wasm") {
        return UNSUPPORTED;
    }
    let registry = files.slot_mut::<Resources>().registry();
    let telemetry_enabled = files.services.telemetry.enabled;
    let (code, events, stats) = dispatch(registry, true, telemetry_enabled, left, right);
    files.services.trace.extend(events);
    if telemetry_enabled {
        files.services.telemetry.on_thread_dispatch(stats);
    }
    code
}

/// Both workers borrow disjoint compiler-created frames until this call joins them.
pub fn pair(
    a: Option<extern "C" fn(*mut i64)>,
    x: usize,
    b: Option<extern "C" fn(*mut i64)>,
    y: usize,
) -> i64 {
    if cfg!(target_family = "wasm") {
        return UNSUPPORTED;
    }
    let (Some(a), Some(b)) = (a, b) else {
        return INVALID;
    };
    if x == 0
        || y == 0
        || x == y
        || !x.is_multiple_of(std::mem::align_of::<i64>())
        || !y.is_multiple_of(std::mem::align_of::<i64>())
    {
        return INVALID;
    }
    let (registry, sim, telemetry_enabled) = process(|p| {
        (
            p.slot_mut::<Resources>().registry(),
            p.services.is_sim(),
            p.services.telemetry.enabled,
        )
    });
    // The ABI exposed each frame address. Recreate its pointer only for its
    // synchronous callback, while the allocating frame is still live.
    let (code, events, stats) = dispatch(
        registry,
        sim,
        telemetry_enabled,
        || a(std::ptr::with_exposed_provenance_mut(x)),
        || b(std::ptr::with_exposed_provenance_mut(y)),
    );
    if sim || telemetry_enabled {
        process(|p| {
            if sim {
                p.services.trace.extend(events);
            }
            if telemetry_enabled {
                p.services.telemetry.on_thread_dispatch(stats);
            }
        });
    }
    code
}

#[cfg(not(target_family = "wasm"))]
pub(crate) fn run_with_worker_registry(index: usize, registry: &Arc<Registry>, f: impl FnOnce()) {
    struct ResetGuard;
    impl Drop for ResetGuard {
        fn drop(&mut self) {
            WORKER.set(None);
        }
    }
    WORKER.set(Some(Worker {
        registry: Arc::clone(registry),
        schedule: None,
        metrics: None,
        index,
    }));
    let _guard = ResetGuard;
    f();
}

pub(crate) fn executor_input(
    files: &mut FileTable,
    op: Op,
    buf: &[u8],
    arg: i64,
    owner: usize,
) -> i64 {
    if cfg!(target_family = "wasm") {
        return EXEC_ERR_UNSUPPORTED;
    }
    match op {
        Op::ExecutorNew => {
            let Some(queue_cap) = word(buf) else {
                return EXEC_ERR_INVALID;
            };
            let cfg = match ExecutorConfig::validate(arg, queue_cap) {
                Ok(c) => c,
                Err(e) => return e,
            };
            let is_sim = files.services.is_sim();
            let res = files.slot_mut::<Resources>();
            let Some(id) = res.next_executor.checked_add(1) else {
                return EXEC_ERR_INVALID;
            };
            res.next_executor = id;
            let registry = res.registry();
            let exec = Arc::new(PersistentExecutor::new(id, cfg, is_sim, registry));
            res.executors.insert(id, (owner, exec));
            files.services.telemetry.on_handle_acquired();
            id
        }
        Op::ExecutorWarmUp => {
            let Some(exec) = files
                .slot_mut::<Resources>()
                .executors
                .get(&arg)
                .map(|(_, e)| Arc::clone(e))
            else {
                return EXEC_ERR_INVALID;
            };
            match exec.ensure_started() {
                Ok(spawned) => {
                    files.services.telemetry.on_executor_started(spawned);
                    0
                }
                Err(code) => code,
            }
        }
        Op::ExecutorShutdown => {
            let Some((_, exec)) = files.slot_mut::<Resources>().executors.remove(&arg) else {
                return EXEC_ERR_CLOSED;
            };
            let joined = exec.shutdown();
            files.services.telemetry.on_executor_shutdown(joined);
            files.services.telemetry.on_handles_released(1);
            0
        }
        Op::ExecutorQuery => {
            let Some(selector) = word(buf) else {
                return EXEC_ERR_INVALID;
            };
            let exec = files
                .slot_mut::<Resources>()
                .executors
                .get(&arg)
                .map(|(_, e)| Arc::clone(e));
            match exec {
                Some(e) => e.query(selector),
                None if selector == EXEC_QUERY_IS_CLOSED => 1,
                None => EXEC_ERR_INVALID,
            }
        }
        Op::ExecutorGroupAttach => {
            let Some(exec) = files
                .slot_mut::<Resources>()
                .executors
                .get(&arg)
                .map(|(_, e)| Arc::clone(e))
            else {
                return EXEC_ERR_INVALID;
            };
            if exec.is_closed() {
                return EXEC_ERR_CLOSED;
            }
            let bridge: Arc<dyn ExecBridge> = Arc::new(ExecGroupBridge::new(exec));
            if files.services.attach_exec_bridge(bridge) {
                0
            } else {
                EXEC_ERR_INVALID
            }
        }
        Op::ExecutorGroupPoll => {
            let Some(bridge) = files.services.active_exec_bridge() else {
                return 0;
            };
            let mut done = Vec::new();
            bridge.drain_completions(&mut done);
            let mut delivered = 0i64;
            for (slot_id, outcome) in done {
                files.services.telemetry.on_executor_job_completed();
                let code = if outcome == EXEC_OUTCOME_OK {
                    Op::GroupCompleteOk as i64
                } else {
                    Op::GroupCompleteErr as i64
                };
                let _ = files.group_operation(code, &[], slot_id, 0);
                delivered += 1;
                if files.services.active_group_failed_or_cancelled() {
                    break;
                }
            }
            delivered
        }
        Op::ExecutorGroupCancel => {
            if let Some(bridge) = files.services.active_exec_bridge() {
                bridge.cancel_and_wait_all();
            }
            0
        }
        _ => EXEC_ERR_INVALID,
    }
}

fn lookup_exec_and_bridge(
    files: &mut FileTable,
    exec_id: i64,
) -> Result<(Arc<PersistentExecutor>, Arc<dyn ExecBridge>), i64> {
    let Some(exec) = files
        .slot_mut::<Resources>()
        .executors
        .get(&exec_id)
        .map(|(_, e)| Arc::clone(e))
    else {
        return Err(EXEC_ERR_CLOSED);
    };
    let Some(bridge_dyn) = files.services.active_exec_bridge() else {
        return Err(EXEC_ERR_INVALID);
    };
    let Some(bridge) = bridge_dyn.as_any().downcast_ref::<ExecGroupBridge>() else {
        return Err(EXEC_ERR_INVALID);
    };
    if !Arc::ptr_eq(&bridge.exec, &exec) {
        return Err(EXEC_ERR_INVALID);
    }
    Ok((exec, bridge_dyn))
}

fn record_executor_submit_result(files: &mut FileTable, result: Result<u64, i64>) -> i64 {
    match result {
        Ok(spawned) => {
            files.services.telemetry.on_executor_started(spawned);
            files.services.telemetry.on_executor_job_submitted();
            0
        }
        Err(code) => {
            if code == EXEC_ERR_QUEUE_FULL {
                files.services.telemetry.on_executor_queue_full();
            }
            code
        }
    }
}

/// Submits one compiled `TaskGroup` slot frame to a persistent executor against an explicit `FileTable`.
pub fn executor_submit_table(
    files: &mut FileTable,
    exec_id: i64,
    slot_id: i64,
    func: Option<extern "C" fn(*mut i64, i64) -> i64>,
    frame_addr: usize,
) -> i64 {
    if cfg!(target_family = "wasm") {
        return EXEC_ERR_UNSUPPORTED;
    }
    let Some(func) = func else {
        return EXEC_ERR_INVALID;
    };
    if frame_addr == 0 || !frame_addr.is_multiple_of(std::mem::align_of::<i64>()) {
        return EXEC_ERR_INVALID;
    }
    let (exec, bridge_dyn) = match lookup_exec_and_bridge(files, exec_id) {
        Ok(pair) => pair,
        Err(code) => return code,
    };
    let Some(bridge) = bridge_dyn.as_any().downcast_ref::<ExecGroupBridge>() else {
        return EXEC_ERR_INVALID;
    };
    let result = exec.submit_compiled(bridge, slot_id, func, frame_addr);
    record_executor_submit_result(files, result)
}

/// ABI entry point for `trout_rt_executor_submit`: submits one TaskGroup slot frame to a persistent executor.
pub fn executor_submit(
    exec_id: i64,
    slot_id: i64,
    func: Option<extern "C" fn(*mut i64, i64) -> i64>,
    frame_addr: usize,
) -> i64 {
    if cfg!(target_family = "wasm") {
        return EXEC_ERR_UNSUPPORTED;
    }
    let Some(func) = func else {
        return EXEC_ERR_INVALID;
    };
    if frame_addr == 0 || !frame_addr.is_multiple_of(std::mem::align_of::<i64>()) {
        return EXEC_ERR_INVALID;
    }
    let (exec, bridge_dyn) = match process(|p| lookup_exec_and_bridge(p, exec_id)) {
        Ok(pair) => pair,
        Err(code) => return code,
    };
    let Some(bridge) = bridge_dyn.as_any().downcast_ref::<ExecGroupBridge>() else {
        return EXEC_ERR_INVALID;
    };
    // Invoke outside `process(...)` so simulated inline workers that call back into the
    // runtime (e.g. `StackPool::virtual` or thread-sync primitives) never re-enter `PROCESS`.
    let result = exec.submit_compiled(bridge, slot_id, func, frame_addr);
    process(|p| record_executor_submit_result(p, result))
}

/// Runs one interpreted TaskGroup slot inline against `files`'s attached executor bridge.
pub fn executor_submit_inline(
    files: &mut FileTable,
    exec_id: i64,
    slot_id: i64,
    run: impl FnOnce() -> i64,
) -> i64 {
    if cfg!(target_family = "wasm") {
        return EXEC_ERR_UNSUPPORTED;
    }
    let Some(exec) = files
        .slot_mut::<Resources>()
        .executors
        .get(&exec_id)
        .map(|(_, e)| Arc::clone(e))
    else {
        return EXEC_ERR_CLOSED;
    };
    let Some(bridge_dyn) = files.services.active_exec_bridge() else {
        return EXEC_ERR_INVALID;
    };
    let Some(bridge) = bridge_dyn.as_any().downcast_ref::<ExecGroupBridge>() else {
        return EXEC_ERR_INVALID;
    };
    if !Arc::ptr_eq(&bridge.exec, &exec) {
        return EXEC_ERR_INVALID;
    }
    match exec.submit_inline(bridge, slot_id, run) {
        Ok(()) => {
            files.services.telemetry.on_executor_job_submitted();
            0
        }
        Err(code) => code,
    }
}

#[cfg(all(test, not(target_family = "wasm")))]
mod tests {
    use super::*;
    use std::sync::mpsc;
    use std::time::Duration;

    #[test]
    fn native_workers_have_distinct_threads_and_can_hold_concurrent_read_locks() {
        let mut resources = Resources::default();
        let id = resources.input(Op::ThreadRwNew, &123_i64.to_ne_bytes(), 0, 64);
        let (entered, reader) = mpsc::channel();
        let (release, received) = mpsc::channel();
        let (code, events, _) = dispatch(
            resources.registry(),
            false,
            false,
            move || {
                let mut resource = Resources::default();
                assert_eq!(resource.input(Op::ThreadLockRead, &[], id, 0), 0);
                entered.send(std::thread::current().id()).unwrap();
                let overlap = received.recv_timeout(Duration::from_secs(10));
                assert_eq!(resource.input(Op::ThreadUnlock, &[], id, 0), 0);
                assert!(
                    overlap.is_ok(),
                    "the second reader did not enter while the first reader held the lock"
                );
            },
            || {
                assert_ne!(
                    std::thread::current().id(),
                    reader.recv_timeout(Duration::from_secs(10)).unwrap()
                );
                let mut resource = Resources::default();
                assert_eq!(resource.input(Op::ThreadLockRead, &[], id, 0), 0);
                let _ = release.send(());
                assert_eq!(resource.input(Op::ThreadUnlock, &[], id, 0), 0);
            },
        );
        assert_eq!(code, 0);
        assert!(events.is_empty());
        resources.release(64, 1);
        assert_eq!(resources.active(), 0);
        assert_eq!(resources.input(Op::ThreadLockRead, &[], id, 0), INVALID);
    }
    #[test]
    fn repeated_native_barrier_semaphore_atomic_and_mutex_scopes_join_before_release() {
        let mut owner = Resources::default();
        for _ in 0..32 {
            let mut create = |op, n: i64| owner.input(op, &n.to_ne_bytes(), 0, 80);
            let barrier = create(Op::ThreadBarrierNew, 2);
            let permits = create(Op::ThreadSemaphoreNew, 0);
            let count = create(Op::ThreadAtomicNew, 0);
            let lock = create(Op::ThreadMutexNew, 0);
            let worker = |producer| {
                let mut r = Resources::default();
                assert!(matches!(r.input(Op::ThreadWait, &[], barrier, 0), 0 | 1));
                let op = if producer {
                    Op::ThreadRelease
                } else {
                    Op::ThreadAcquire
                };
                assert_eq!(r.input(op, &[], permits, 0), 0);
                for _ in 0..16 {
                    assert_eq!(
                        r.output(Op::ThreadAtomicAdd, &mut 1i64.to_ne_bytes(), count),
                        0
                    );
                    assert_eq!(r.input(Op::ThreadLockWrite, &[], lock, 0), 0);
                    let mut value = [0; 8];
                    assert_eq!(r.output(Op::ThreadValueGet, &mut value, lock), 0);
                    let next = i64::from_ne_bytes(value) + 1;
                    assert_eq!(r.input(Op::ThreadValueSet, &next.to_ne_bytes(), lock, 0), 0);
                    assert_eq!(r.input(Op::ThreadUnlock, &[], lock, 0), 0);
                }
            };
            let (code, events, stats) = dispatch(
                owner.registry(),
                false,
                true,
                || worker(true),
                || worker(false),
            );
            assert_eq!(code, 0);
            assert!(events.is_empty());
            assert_eq!(stats.threads_spawned, 1);
            let mut result = [0; 8];
            assert_eq!(owner.output(Op::ThreadAtomicLoad, &mut result, count), 0);
            assert_eq!(i64::from_ne_bytes(result), 32);
            assert_eq!(owner.input(Op::ThreadLockRead, &[], lock, 0), 0);
            assert_eq!(owner.output(Op::ThreadValueGet, &mut result, lock), 0);
            assert_eq!(i64::from_ne_bytes(result), 32);
            assert_eq!(owner.input(Op::ThreadUnlock, &[], lock, 0), 0);
            owner.release(80, 1);
            assert_eq!(owner.active(), 0);
            assert_eq!(Arc::strong_count(&owner.registry), 1);
        }
    }

    #[test]
    fn invalid_frames_and_overflowing_semaphores_return_errors() {
        static CALLED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
        extern "C" fn run(_: *mut i64) {
            CALLED.store(true, std::sync::atomic::Ordering::SeqCst);
        }

        for (f, x, y) in [
            (None, 8, 16),
            (Some(run as extern "C" fn(*mut i64)), 0, 16),
            (Some(run), 1, 16),
            (Some(run), 16, 16),
        ] {
            assert_eq!(pair(f, x, Some(run), y), INVALID);
        }
        assert!(!CALLED.load(std::sync::atomic::Ordering::SeqCst));
        let mut resources = Resources::default();
        let id = resources.input(Op::ThreadSemaphoreNew, &i64::MAX.to_ne_bytes(), 0, 78);
        assert_eq!(resources.input(Op::ThreadRelease, &[], id, 0), INVALID);
        assert_eq!(resources.input(Op::ThreadTryAcquire, &[], id, 0), 0);
        assert_eq!(resources.input(Op::ThreadRelease, &[], id, 0), 0);
    }
}
