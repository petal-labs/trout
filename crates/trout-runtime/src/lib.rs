//! Trout Core Zero-GC Runtime (`trout-runtime`): pools, TaskGraph, stackless Async + DST, and FFI guard.

pub mod async_sim;
pub mod blocking;
pub mod compiled_abi;
mod crypto;
pub mod decimal_f32;
mod environment;
pub mod executor;
pub mod ffi;
mod network;
#[cfg(not(target_family = "wasm"))]
pub mod os_runtime;
pub mod pool_table;
pub mod pools;
#[cfg(not(target_family = "wasm"))]
mod reactor;
pub mod release_hook;
mod scheduler;
mod services;
mod shared_pool;
#[cfg(unix)]
mod signals;
#[cfg(unix)]
mod sigpipe;
pub mod standard;
pub use shared_pool::{SharedChunk, SharedPool};
pub mod task_graph;
pub mod task_pool;
pub mod telemetry;
pub mod threads;

pub use async_sim::{
    COOP_TRACE_VERSION, CompiledScopeOutcome, ContextResult, FetchErr, SIM_SCHEDULER_VERSION,
    SimEndpointRule, SimRng, SimRuntime, SimTrace, TaskPool, run_canonical_planner_sim,
};
pub use blocking::{
    BLOCKING_ERR_BUDGET, BLOCKING_ERR_CLOSED, BLOCKING_ERR_INVALID, BLOCKING_ERR_QUEUE_FULL,
    BLOCKING_ERR_SPAWN_FAILED, BLOCKING_ERR_TIMED_OUT, BLOCKING_ERR_UNSUPPORTED,
    BLOCKING_MODE_ECHO, BLOCKING_MODE_SLEEP_MS, BLOCKING_MODE_WAIT_GATE,
    BLOCKING_QUERY_ACTIVE_WORKERS, BLOCKING_QUERY_GATE_CREATE, BLOCKING_QUERY_GATE_RELEASE,
    BLOCKING_QUERY_GATE_WAITERS, BLOCKING_QUERY_INFLIGHT, BLOCKING_QUERY_LATE_DISCARDS,
    BLOCKING_QUERY_OUTSTANDING_BYTES, BLOCKING_QUERY_PEAK_WORKERS, BLOCKING_QUERY_QUEUED,
    BLOCKING_WORKER_STACK_BYTES, BlockingConfig, BlockingPayload, BlockingPool, CancelOutcome,
    DEFAULT_BLOCKING_IDLE_MS, DEFAULT_BLOCKING_MAX_BYTES, DEFAULT_BLOCKING_QUEUE,
    DEFAULT_BLOCKING_WORKERS, MAX_BLOCKING_IDLE_MS, MAX_BLOCKING_MAX_BYTES, MAX_BLOCKING_QUEUE,
    MAX_BLOCKING_WORKERS, MIN_BLOCKING_IDLE_MS, MIN_BLOCKING_MAX_BYTES, ShutdownReport,
};
pub use executor::{
    EXEC_ERR_CLOSED, EXEC_ERR_INVALID, EXEC_ERR_QUEUE_FULL, EXEC_ERR_SPAWN_FAILED,
    EXEC_ERR_UNSUPPORTED, EXEC_OUTCOME_ERR, EXEC_OUTCOME_OK, EXEC_QUERY_ACTIVE_WORKERS,
    EXEC_QUERY_COMPLETED, EXEC_QUERY_INFLIGHT, EXEC_QUERY_IS_CLOSED, EXEC_QUERY_QUEUE_CAP,
    EXEC_QUERY_QUEUE_FULL_COUNT, EXEC_QUERY_QUEUED, EXEC_QUERY_WORKERS,
    EXECUTOR_WORKER_STACK_BYTES, ExecutorConfig, ExecutorStats, MAX_EXECUTOR_QUEUE,
    MAX_EXECUTOR_WORKERS, PersistentExecutor,
};
pub use ffi::{FfiBoundaryViolation, call_quarantined_ffi};
#[cfg(not(target_family = "wasm"))]
pub use os_runtime::{OsRuntime, OsTrace};
pub use pools::{
    ArenaPool, DetachedHandle, DetachedIdx, DetachedSpan, PoolFull, PoolIdGen, SlicePool,
    SlicePoolMark, SlotPool, StackPool, SubPool,
};
pub use scheduler::{runtime_slot_bookkeeping_bytes, shared_group_bookkeeping_bytes};
pub use services::{
    CoopConfig, DEFAULT_COOP_BUDGET, DEFAULT_MAX_CONSECUTIVE_POLLS, DEFAULT_REACTOR_CADENCE,
    MAX_CONSECUTIVE_POLLS, MAX_COOP_BUDGET, MAX_REACTOR_CADENCE,
};
pub use task_graph::{TaskGraph, TaskNode};
pub use task_pool::{
    MAX_GROUP_CAPACITY, ReserveError, RingBuf, SlotId, SlotState, TaskGroupBudgetSpec,
    TaskPoolTelemetry,
};
pub use telemetry::{
    LatencySummary, ReactorWaitStats, TelemetrySnapshot, ThreadDispatchStats, TimeDomainMetrics,
};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stack_pool_runs_lifo_linear_cleanup_before_o1_rollback() {
        let mut p = StackPool::new(1024);
        p.try_alloc(128).unwrap();
        p.register_linear_cleanup("socket_1");
        p.register_linear_cleanup("file_2");
        assert_eq!(p.remaining(), 1024 - 128);

        let log = p.exit_scope();
        assert_eq!(
            log,
            vec!["cleanup:file_2", "cleanup:socket_1", "arena:rollback_o1"]
        );
        assert_eq!(p.remaining(), 1024);
    }

    #[test]
    fn slot_pool_retires_slot_at_u32_max_preventing_aba_wraparound() {
        let mut ids = PoolIdGen::new();
        let mut pool = SlotPool::try_reserve(&mut ids, 1).unwrap();
        let h = pool.try_insert(99u64).unwrap();
        let h_max = pool.set_slot_generation_for_test(h, u32::MAX).unwrap();
        assert_eq!(pool.get_detached(h_max), Some(&99));

        assert_eq!(pool.remove(h_max), Some(99));
        assert_eq!(pool.retired_count(), 1);
        assert!(!pool.has_free_slot());
        // Cannot reuse the retired slot — ABA wraparound is impossible!
        assert_eq!(pool.try_insert(100), Err(PoolFull));
        assert_eq!(pool.get_detached(h_max), None);
    }

    /// Codex review exact TaskGraph test:
    /// 1 node slot + 4 edge slots; fill node slot; 4 failing additions with 1 dep each must
    /// preserve `dep_edges.len() == 0`; cross-graph handle from A rejected by B!
    #[test]
    fn task_graph_atomic_rollback_and_cross_instance_pool_id_isolation() {
        let mut ids = PoolIdGen::new();
        let mut graph_a = TaskGraph::try_new(&mut ids, 1).unwrap();
        let mut graph_b = TaskGraph::try_new(&mut ids, 1).unwrap();

        let h_a = graph_a.add_task(1, &[]).unwrap();
        assert_eq!(graph_a.nodes_len(), 1);
        assert_eq!(graph_a.dep_edges_len(), 0);

        // 4 failed additions with 1 dependency each must NOT leak any of the 4 edge slots!
        for k in 2..=5 {
            assert_eq!(graph_a.add_task(k, &[h_a]), Err(PoolFull));
            assert_eq!(graph_a.nodes_len(), 1);
            assert_eq!(graph_a.dep_edges_len(), 0);
        }

        // Cross-instance isolation: handle from graph_a MUST NOT resolve in graph_b!
        let _h_b = graph_b.add_task(10, &[]).unwrap();
        assert!(graph_a.is_ready(h_a));
        assert!(!graph_b.is_ready(h_a));

        // Overflow guard: cap > usize::MAX / 4 rejected cleanly
        assert!(TaskGraph::try_new(&mut ids, (usize::MAX / 4) + 1).is_err());
    }

    #[test]
    fn task_pool_enforces_completion_before_reclaim_invariant() {
        let mut tasks = TaskPool::fixed(4);
        tasks.try_spawn_slot().unwrap();
        tasks.begin_io();
        assert!(tasks.try_reclaim_scope().is_err());
        tasks.ack_io_complete();
        assert!(tasks.try_reclaim_scope().is_ok());
        assert_eq!(tasks.remaining(), 4);
    }

    #[test]
    fn sim_runtime_exercises_retry_eager_cancel_ack_and_bit_identical_traces() {
        let (res_a, trace_a) = run_canonical_planner_sim(0xA1B2_C3D4);
        let (res_b, trace_b) = run_canonical_planner_sim(0xA1B2_C3D4);

        assert_eq!(res_a, res_b);
        assert_eq!(
            trace_a, trace_b,
            "identical seed MUST produce bit-identical trace"
        );
        assert_eq!(trace_a.retried_count, 1, "must exercise retry backoff");
        assert_eq!(
            trace_a.cancelled_acked, 1,
            "must exercise eager sibling cancellation + OS I/O cancel ack"
        );
        assert!(trace_a.reclaim_after_ack);
        assert_eq!(trace_a.leaked_handles, 0);
    }

    #[test]
    fn sim_runtime_virtual_deadline_and_success_path() {
        let mut sim = SimRuntime::seeded(42);
        sim.configure_endpoint(
            "/users/7",
            SimEndpointRule {
                latency_ms: 100,
                transient_failures: 1,
                permanent_error: None,
                payload: "profile_7".into(),
                cancel_ack_delay_ms: 5,
            },
        );
        sim.configure_endpoint(
            "/memory/7",
            SimEndpointRule {
                latency_ms: 150,
                transient_failures: 0,
                permanent_error: None,
                payload: "memory_7".into(),
                cancel_ack_delay_ms: 5,
            },
        );
        let mut p = StackPool::new(2048);
        let mut tasks = TaskPool::fixed(4);
        let (res, trace) = sim.run_fetch_context_sim(7, 2, 1_000, &mut tasks, &mut p);
        let ctx = res.expect("both requests should succeed after 1 retry");
        assert_eq!(ctx.profile, "profile_7");
        assert_eq!(ctx.memory, "memory_7");
        assert_eq!(trace.retried_count, 1);
        assert_eq!(trace.leaked_handles, 0);
        assert!(trace.reclaim_after_ack);
    }

    #[test]
    fn ffi_boundary_guard_enforces_executable_pre_and_postconditions() {
        let bad_req = call_quarantined_ffi(
            "c_read_buf",
            0usize,
            |len| {
                if *len > 0 {
                    Ok(())
                } else {
                    Err("len must be > 0".into())
                }
            },
            |_, _| Ok(()),
            |len| *len,
        );
        assert_eq!(bad_req.unwrap_err().clause, "req");

        let bad_ens = call_quarantined_ffi(
            "c_read_buf",
            16usize,
            |len| {
                if *len > 0 {
                    Ok(())
                } else {
                    Err("len must be > 0".into())
                }
            },
            |len, ret| {
                if *ret <= *len {
                    Ok(())
                } else {
                    Err("returned byte count exceeded buffer len".into())
                }
            },
            |len| len + 5,
        );
        assert_eq!(bad_ens.unwrap_err().clause, "ens");
    }

    #[cfg(not(target_family = "wasm"))]
    #[test]
    fn os_runtime_real_loopback_tcp_retry_and_success() {
        use std::io::{Read, Write};
        use std::net::TcpListener;
        use std::sync::Arc;
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::thread;
        use std::time::Duration;

        let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
        let addr = listener.local_addr().unwrap();
        let prof_hits = Arc::new(AtomicUsize::new(0));
        let hits_clone = Arc::clone(&prof_hits);

        let srv = thread::spawn(move || {
            // Serve 3 requests: /users/42 (503), /memory/42 (200), /users/42 retry (200)
            for _ in 0..3 {
                let Ok((mut conn, _)) = listener.accept() else {
                    break;
                };
                let hits = Arc::clone(&hits_clone);
                thread::spawn(move || {
                    let mut req = [0u8; 256];
                    let n = conn.read(&mut req).unwrap_or(0);
                    let line = String::from_utf8_lossy(&req[..n]);
                    let resp = if line.contains("/users/42") {
                        if hits.fetch_add(1, Ordering::SeqCst) == 0 {
                            "HTTP/1.1 503 Service Unavailable\r\nContent-Length: 4\r\n\r\nbusy"
                        } else {
                            "HTTP/1.1 200 OK\r\nContent-Length: 9\r\n\r\nprofile42"
                        }
                    } else {
                        "HTTP/1.1 200 OK\r\nContent-Length: 8\r\n\r\nmemory42"
                    };
                    let _ = conn.write_all(resp.as_bytes());
                });
            }
        });

        let mut rt = OsRuntime::new(addr);
        let mut pool = StackPool::new(4096);
        let mut tasks = TaskPool::fixed(4);
        let (res, trace) =
            rt.run_fetch_context_os(42, 2, Duration::from_secs(2), &mut tasks, &mut pool);
        let ctx = res.expect("OS loopback retry should succeed");
        assert_eq!(ctx.profile, "profile42");
        assert_eq!(ctx.memory, "memory42");
        assert_eq!(trace.retried_count, 1);
        assert!(trace.reclaim_after_ack);
        assert_eq!(trace.leaked_handles, 0);
        let _ = srv.join();
    }

    #[cfg(not(target_family = "wasm"))]
    #[test]
    fn os_runtime_real_loopback_tcp_eager_cancel_and_completion_before_reclaim() {
        use std::io::{Read, Write};
        use std::net::TcpListener;
        use std::thread;
        use std::time::Duration;

        let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
        let addr = listener.local_addr().unwrap();

        let srv = thread::spawn(move || {
            for _ in 0..2 {
                let Ok((mut conn, _)) = listener.accept() else {
                    break;
                };
                thread::spawn(move || {
                    let mut req = [0u8; 256];
                    let n = conn.read(&mut req).unwrap_or(0);
                    let line = String::from_utf8_lossy(&req[..n]);
                    if line.contains("/memory/42") {
                        let _ = conn.write_all(
                            b"HTTP/1.1 500 Internal Server Error\r\nContent-Length: 4\r\n\r\nfail",
                        );
                    } else {
                        // Hold /users/42 open until client cancels socket!
                        thread::sleep(Duration::from_millis(300));
                    }
                });
            }
        });

        let mut rt = OsRuntime::new(addr);
        let mut pool = StackPool::new(4096);
        let mut tasks = TaskPool::fixed(4);
        let (res, trace) =
            rt.run_fetch_context_os(42, 1, Duration::from_secs(2), &mut tasks, &mut pool);
        assert!(matches!(res, Err(FetchErr::NetFault(_))));
        assert!(
            trace.premature_reclaim_rejected,
            "TaskPool MUST reject scope reclaim while OS socket is still in flight"
        );
        assert_eq!(trace.cancelled_requested, 1);
        assert_eq!(trace.cancelled_acked, 1);
        assert!(trace.reclaim_after_ack);
        assert_eq!(trace.leaked_handles, 0);
        let _ = srv.join();
    }

    #[cfg(not(target_family = "wasm"))]
    #[test]
    fn os_runtime_real_loopback_tcp_deadline_exceeded_cancels_and_reclaims() {
        use std::io::Read;
        use std::net::TcpListener;
        use std::thread;
        use std::time::Duration;

        let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
        let addr = listener.local_addr().unwrap();

        let srv = thread::spawn(move || {
            for _ in 0..2 {
                let Ok((mut conn, _)) = listener.accept() else {
                    break;
                };
                thread::spawn(move || {
                    let mut req = [0u8; 256];
                    let _ = conn.read(&mut req);
                    thread::sleep(Duration::from_millis(400));
                });
            }
        });

        let mut rt = OsRuntime::new(addr);
        let mut pool = StackPool::new(4096);
        let mut tasks = TaskPool::fixed(4);
        let (res, trace) =
            rt.run_fetch_context_os(99, 1, Duration::from_millis(45), &mut tasks, &mut pool);
        assert_eq!(res, Err(FetchErr::DeadlineExceeded));
        assert!(trace.reclaim_after_ack);
        assert_eq!(trace.leaked_handles, 0);
        let _ = srv.join();
    }

    #[cfg(not(target_family = "wasm"))]
    #[test]
    fn os_runtime_drives_compiled_scope_state_machine_over_real_tcp() {
        use std::io::{Read, Write};
        use std::net::TcpListener;
        use std::thread;
        use std::time::Duration;

        let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
        let addr = listener.local_addr().unwrap();

        let srv = thread::spawn(move || {
            for _ in 0..2 {
                let Ok((mut conn, _)) = listener.accept() else {
                    break;
                };
                thread::spawn(move || {
                    let mut req = [0u8; 256];
                    let n = conn.read(&mut req).unwrap_or(0);
                    let line = String::from_utf8_lossy(&req[..n]);
                    let body = if line.contains("/item/41") { "7" } else { "5" };
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n{}",
                        body.len(),
                        body
                    );
                    let _ = conn.write_all(resp.as_bytes());
                });
            }
        });

        let mut rt = OsRuntime::new(addr);
        let mut pool = StackPool::new(2048);
        let mut tasks = TaskPool::fixed(4);
        let mut vals = [0i64; 2];
        let mut done = [false; 2];
        let outcome = rt.drive_compiled_scope_os(
            Duration::from_secs(2),
            &mut tasks,
            &mut pool,
            |ev_k, ev_c, ev_v| match ev_k {
                0 => [3, 41, 42, 1024, 1024], // POLL_SPAWN_PAIR
                1 => {
                    vals[ev_c as usize] = ev_v;
                    done[ev_c as usize] = true;
                    if done[0] && done[1] {
                        [1, vals[0] * 10 + vals[1], 0, 0, 0] // POLL_READY_OK
                    } else {
                        [0, 0, 0, 0, 0]
                    }
                }
                _ => [2, ev_v, 0, 0, 0],
            },
        );
        assert_eq!(outcome.value, Ok(75));
        assert_eq!(outcome.subpool_budgets, (1024, 1024));
        assert!(outcome.reclaim_after_ack);
        assert_eq!(tasks.remaining(), 4);
        let _ = srv.join();
    }
}
pub mod standard_io;
