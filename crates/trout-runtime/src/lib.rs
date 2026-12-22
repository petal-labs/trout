//! Trout Core Zero-GC Runtime (`trout-runtime`): pools, TaskGraph, stackless Async + DST, and FFI guard.

pub mod async_sim;
pub mod ffi;
pub mod pools;
pub mod task_graph;

pub use async_sim::{
    ContextResult, FetchErr, SIM_SCHEDULER_VERSION, SimEndpointRule, SimRng, SimRuntime, SimTrace,
    TaskPool, run_canonical_planner_sim,
};
pub use ffi::{FfiBoundaryViolation, call_quarantined_ffi};
pub use pools::{
    ArenaPool, DetachedHandle, DetachedIdx, DetachedSpan, PoolFull, PoolIdGen, SlicePool,
    SlicePoolMark, SlotPool, StackPool, SubPool,
};
pub use task_graph::{TaskGraph, TaskNode};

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
}
