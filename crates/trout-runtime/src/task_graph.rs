//! Executable Benchmark 3 (`TaskGraph`) validating per-instance `pool_id` safety,
//! overflow-checked reservation (`cap <= usize::MAX / 4`), and atomic multi-pool rollback.

use crate::pools::{DetachedHandle, DetachedSpan, PoolFull, PoolIdGen, SlicePool, SlotPool};

#[derive(Debug, Clone)]
pub struct TaskNode {
    pub id: u64,
    pub deps: DetachedSpan<DetachedHandle<TaskNode>>,
    pub done: bool,
}

#[derive(Debug)]
pub struct TaskGraph {
    nodes: SlotPool<TaskNode>,
    dep_edges: SlicePool<DetachedHandle<TaskNode>>,
}

impl TaskGraph {
    pub fn try_new(ids: &mut PoolIdGen, cap: usize) -> Result<Self, PoolFull> {
        if cap > usize::MAX / 4 {
            return Err(PoolFull);
        }
        let nodes = SlotPool::try_reserve(ids, cap)?;
        let dep_edges = SlicePool::try_reserve(ids, cap * 4)?;
        Ok(Self { nodes, dep_edges })
    }

    pub fn nodes_len(&self) -> usize {
        self.nodes.len()
    }

    pub fn dep_edges_len(&self) -> usize {
        self.dep_edges.len()
    }

    /// Atomic two-pool insertion: on `Err(PoolFull)`, BOTH `nodes_len()` and `dep_edges_len()`
    /// remain strictly equal to their pre-call values.
    pub fn add_task(
        &mut self,
        id: u64,
        deps: &[DetachedHandle<TaskNode>],
    ) -> Result<DetachedHandle<TaskNode>, PoolFull> {
        if !self.nodes.has_free_slot() || self.dep_edges.remaining() < deps.len() {
            return Err(PoolFull);
        }
        let mark = self.dep_edges.mark();
        let span = self.dep_edges.try_push_slice(deps)?;
        match self.nodes.try_insert(TaskNode {
            id,
            deps: span,
            done: false,
        }) {
            Ok(h) => Ok(h),
            Err(e) => {
                self.dep_edges.rollback_to(mark);
                Err(e)
            }
        }
    }

    pub fn is_ready(&self, h: DetachedHandle<TaskNode>) -> bool {
        let Some(node) = self.nodes.get_detached(h) else {
            return false;
        };
        if node.done {
            return false;
        }
        let Some(deps) = self.dep_edges.get_detached(node.deps) else {
            return false;
        };
        for &dep_h in deps {
            match self.nodes.get_detached(dep_h) {
                Some(d) => {
                    if !d.done {
                        return false;
                    }
                }
                None => return false,
            }
        }
        true
    }
}
