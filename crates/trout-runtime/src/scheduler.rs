//! Readiness, cancellation and completion guards for structured task scopes.
#[cfg(not(target_family = "wasm"))]
use crate::services::WakeSink;
use crate::{
    TaskPool,
    services::{ExecBridge, NetSlot, Services},
    standard_io::Op,
    task_pool::{
        GROUP_ERR_BUDGET_EXCEEDED, GROUP_ERR_CANCELLED, GROUP_ERR_CLOSED, GROUP_ERR_DRAIN_REQUIRED,
        GROUP_ERR_EMPTY, GROUP_ERR_FAILED, GROUP_ERR_FULL, GROUP_ERR_INVALID_CAPACITY,
        GROUP_ERR_PREMATURE_RECLAIM, GROUP_ERR_STALE, GROUP_QUERY_BUDGET_BYTES,
        GROUP_QUERY_CAPACITY, GROUP_QUERY_COMPLETED, GROUP_QUERY_FRAME_BYTES,
        GROUP_QUERY_HAS_ERROR, GROUP_QUERY_IS_CANCELLED, GROUP_QUERY_IS_CLOSED,
        GROUP_QUERY_IS_FAILED, GROUP_QUERY_LIVE, GROUP_QUERY_RESERVE_STATUS,
        GROUP_QUERY_RESERVED_BYTES, GROUP_QUERY_SHARED_BYTES, GROUP_QUERY_SLOT_BYTES, ReserveError,
        RingBuf, SlotId, SlotState, TaskGroupBudgetSpec,
    },
};
use std::{collections::BTreeSet, io, sync::Arc, time::Duration};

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
            Op::TlsConnect | Op::TlsHandshake | Op::TlsSend | Op::TlsRecv | Op::TlsClose => {
                Some(self.id)
            }
            Op::NetResolve | Op::FileReadAsync | Op::BlockingRun => None,
            _ => self.pending_socket,
        }
    }

    pub(crate) fn blocking_token(self) -> Option<i64> {
        match self.op {
            Op::NetResolve | Op::FileReadAsync | Op::BlockingRun => self.pending_socket,
            _ => None,
        }
    }

    fn source(self) -> Option<(i64, bool)> {
        match self.op {
            Op::ClockSleep
            | Op::ClockSleepNs
            | Op::NetResolve
            | Op::FileReadAsync
            | Op::BlockingRun
            | Op::SignalWait
            | Op::ScopePark
            | Op::ChannelWaitSend
            | Op::ChannelWaitRecv
            | Op::CoopYield => None,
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
struct GroupSlot {
    generation: u32,
    state: SlotState,
    task: Task,
    in_ready_queue: bool,
    in_cancel_queue: bool,
}

/// Exact target-native runtime bookkeeping bytes per slot (`GroupSlot` + 4 bounded ring entries).
pub fn runtime_slot_bookkeeping_bytes() -> u64 {
    (std::mem::size_of::<GroupSlot>()
        + std::mem::size_of::<Option<u32>>()
        + 3 * std::mem::size_of::<Option<SlotId>>()) as u64
}

/// Exact target-native shared runtime overhead per `TaskGroupRuntime` (independent of capacity).
pub fn shared_group_bookkeeping_bytes() -> u64 {
    std::mem::size_of::<TaskGroupRuntime>() as u64
}

#[derive(Debug)]
pub(crate) struct TaskGroupRuntime {
    capacity: usize,
    active_slot: Option<usize>,
    producer: Task,
    slots: Vec<GroupSlot>,
    free_queue: RingBuf<u32>,
    ready_queue: RingBuf<SlotId>,
    completion_queue: RingBuf<SlotId>,
    cancel_queue: RingBuf<SlotId>,
    pool: TaskPool,
    budget: TaskGroupBudgetSpec,
    exec_bridge: Option<Arc<dyn ExecBridge>>,
    closed: bool,
    cancelled: bool,
    failed: bool,
    first_error_slot: Option<SlotId>,
    error_delivered: bool,
    reserved_count: usize,
    running_count: usize,
    cancelling_count: usize,
    completed_count: usize,
}

impl TaskGroupRuntime {
    fn new(
        capacity: usize,
        frame_bytes: usize,
        explicit_budget: Option<u64>,
    ) -> Result<Self, ReserveError> {
        let budget = TaskGroupBudgetSpec::compute(
            capacity,
            frame_bytes,
            runtime_slot_bookkeeping_bytes(),
            shared_group_bookkeeping_bytes(),
            explicit_budget,
        )?;
        let mut slots = Vec::new();
        slots
            .try_reserve_exact(capacity)
            .map_err(|_| ReserveError::Overflow)?;
        let mut free_queue = RingBuf::try_with_capacity(capacity).ok_or(ReserveError::Overflow)?;
        let ready_queue = RingBuf::try_with_capacity(capacity).ok_or(ReserveError::Overflow)?;
        let completion_queue =
            RingBuf::try_with_capacity(capacity).ok_or(ReserveError::Overflow)?;
        let cancel_queue = RingBuf::try_with_capacity(capacity).ok_or(ReserveError::Overflow)?;
        for i in 0..capacity {
            slots.push(GroupSlot {
                generation: 1,
                state: SlotState::Free,
                task: Task::default(),
                in_ready_queue: false,
                in_cancel_queue: false,
            });
            free_queue.push_back(i as u32);
        }
        let slot_budget_cap =
            explicit_budget.map(|limit| limit.saturating_sub(budget.shared_group_bytes));
        Ok(Self {
            capacity,
            active_slot: None,
            producer: Task {
                ready: true,
                ..Task::default()
            },
            slots,
            free_queue,
            ready_queue,
            completion_queue,
            cancel_queue,
            pool: TaskPool::with_budget(capacity, budget.per_slot_bytes, slot_budget_cap),
            budget,
            exec_bridge: None,
            closed: false,
            cancelled: false,
            failed: false,
            first_error_slot: None,
            error_delivered: false,
            reserved_count: 0,
            running_count: 0,
            cancelling_count: 0,
            completed_count: 0,
        })
    }

    fn live_reserved_bytes(&self) -> u64 {
        self.budget
            .shared_group_bytes
            .saturating_add(self.pool.reserved_bytes_live())
    }

    fn active_task(&self) -> &Task {
        match self.active_slot {
            Some(i) => &self.slots[i].task,
            None => &self.producer,
        }
    }

    fn active_task_mut(&mut self) -> &mut Task {
        match self.active_slot {
            Some(i) => &mut self.slots[i].task,
            None => &mut self.producer,
        }
    }

    fn active_index_label(&self) -> usize {
        self.active_slot.unwrap_or(self.capacity)
    }

    fn validate_slot(&self, raw: i64) -> Option<(usize, SlotId)> {
        let id = SlotId::unpack(raw)?;
        let idx = id.index as usize;
        let slot = self.slots.get(idx)?;
        (slot.generation == id.generation).then_some((idx, id))
    }

    fn enqueue_ready(&mut self, idx: usize, now: Option<Duration>) -> bool {
        let slot = &mut self.slots[idx];
        if slot.state != SlotState::Running {
            return false;
        }
        let became_ready = !slot.task.ready;
        slot.task.ready = true;
        if became_ready {
            slot.task.woken_at = now;
        }
        if !slot.in_ready_queue {
            let id = SlotId {
                index: idx as u32,
                generation: slot.generation,
            };
            if self.ready_queue.push_back(id) {
                slot.in_ready_queue = true;
            }
        }
        became_ready
    }

    fn enqueue_cancel_all_running(&mut self, skip_idx: Option<usize>) {
        for (i, slot) in self.slots.iter_mut().enumerate() {
            if skip_idx == Some(i) {
                continue;
            }
            if slot.state == SlotState::Running {
                slot.state = SlotState::Cancelling;
                self.running_count -= 1;
                self.cancelling_count += 1;
                if !slot.in_cancel_queue {
                    let id = SlotId {
                        index: i as u32,
                        generation: slot.generation,
                    };
                    if self.cancel_queue.push_back(id) {
                        slot.in_cancel_queue = true;
                    }
                }
            }
        }
    }

    fn release_all_reserved(&mut self, drained_handles: &mut Vec<i64>) {
        for (i, slot) in self.slots.iter_mut().enumerate() {
            if slot.state == SlotState::Reserved {
                drained_handles.extend(std::mem::take(&mut slot.task.handles));
                slot.state = SlotState::Free;
                slot.generation = SlotId::next_generation(slot.generation);
                self.reserved_count -= 1;
                let _ = self.pool.release_slot();
                let _ = self.free_queue.push_back(i as u32);
            }
        }
    }

    fn discard_completed(&mut self, keep_first_error: bool, drained_handles: &mut Vec<i64>) -> u64 {
        let mut reclaimed = 0u64;
        self.completion_queue.clear();
        for (i, slot) in self.slots.iter_mut().enumerate() {
            let is_first_err = keep_first_error
                && self
                    .first_error_slot
                    .is_some_and(|e| e.index as usize == i && e.generation == slot.generation);
            if matches!(slot.state, SlotState::CompletedOk | SlotState::CompletedErr)
                && !is_first_err
            {
                drained_handles.extend(std::mem::take(&mut slot.task.handles));
                slot.task = Task::default();
                slot.in_ready_queue = false;
                slot.in_cancel_queue = false;
                slot.state = SlotState::Free;
                slot.generation = SlotId::next_generation(slot.generation);
                self.completed_count -= 1;
                let _ = self.pool.release_slot();
                let _ = self.free_queue.push_back(i as u32);
                reclaimed = reclaimed.saturating_add(1);
            }
        }
        if !keep_first_error {
            self.first_error_slot = None;
        }
        reclaimed
    }

    fn waits(&self, out: &mut Vec<Wait>) {
        if let Some(s) = &self.producer.nested {
            s.waits(out);
        } else if let Some(w) = self.producer.wait {
            out.push(w);
        }
        for slot in &self.slots {
            if slot.state == SlotState::Running {
                if let Some(s) = &slot.task.nested {
                    s.waits(out);
                } else if let Some(w) = slot.task.wait {
                    out.push(w);
                }
            }
        }
    }

    fn collect_exec_bridges(&self, out: &mut Vec<Arc<dyn ExecBridge>>) {
        if let Some(b) = &self.exec_bridge
            && (b.has_live_jobs() || b.has_completions())
        {
            out.push(Arc::clone(b));
        }
        if let Some(s) = &self.producer.nested {
            s.collect_exec_bridges(out);
        }
        for slot in &self.slots {
            if slot.state == SlotState::Running
                && let Some(s) = &slot.task.nested
            {
                s.collect_exec_bridges(out);
            }
        }
    }

    fn has_exec_completions(&self) -> bool {
        if self
            .exec_bridge
            .as_ref()
            .is_some_and(|b| b.has_completions())
        {
            return true;
        }
        if self
            .producer
            .nested
            .as_ref()
            .is_some_and(Scope::has_exec_completions)
        {
            return true;
        }
        self.slots.iter().any(|slot| {
            slot.state == SlotState::Running
                && slot
                    .task
                    .nested
                    .as_ref()
                    .is_some_and(Scope::has_exec_completions)
        })
    }

    fn has_runnable_work(&self) -> bool {
        if !self.ready_queue.is_empty() {
            return true;
        }
        if self.producer.wait.is_some_and(|w| w.op == Op::CoopYield)
            || self
                .producer
                .nested
                .as_ref()
                .is_some_and(Scope::has_runnable_work)
        {
            return true;
        }
        self.slots.iter().any(|s| {
            s.state == SlotState::Running
                && (s.task.wait.is_some_and(|w| w.op == Op::CoopYield)
                    || s.task.nested.as_ref().is_some_and(Scope::has_runnable_work))
        })
    }

    fn first_waiter(&self, id: i64, op: Option<Op>) -> Option<u64> {
        let prod = if let Some(s) = &self.producer.nested {
            s.first_waiter(id, op)
        } else {
            self.producer
                .wait
                .filter(|w| {
                    w.id == id
                        && w.deadline != Duration::ZERO
                        && matches!(w.op, Op::ChannelWaitRecv | Op::ChannelWaitSend)
                        && op.is_none_or(|op| op == w.op)
                })
                .map(|_| self.producer.ticket)
        };
        self.slots
            .iter()
            .filter(|s| s.state == SlotState::Running)
            .filter_map(|slot| {
                if let Some(s) = &slot.task.nested {
                    return s.first_waiter(id, op);
                }
                slot.task
                    .wait
                    .filter(|w| {
                        w.id == id
                            && w.deadline != Duration::ZERO
                            && matches!(w.op, Op::ChannelWaitRecv | Op::ChannelWaitSend)
                            && op.is_none_or(|op| op == w.op)
                    })
                    .map(|_| slot.task.ticket)
            })
            .chain(prod)
            .min()
    }

    fn wake(&mut self, ticket: u64, woken_at: Option<Duration>) -> Option<(usize, bool)> {
        if let Some(s) = &mut self.producer.nested {
            if let Some(found) = s.wake(ticket, woken_at) {
                return Some(found);
            }
        } else if self.producer.ticket == ticket
            && let Some(w) = &mut self.producer.wait
        {
            w.deadline = Duration::ZERO;
            let became_ready = !self.producer.ready;
            self.producer.ready = true;
            self.producer.woken_at = woken_at;
            return Some((self.capacity, became_ready));
        }
        for i in 0..self.slots.len() {
            if self.slots[i].state != SlotState::Running {
                continue;
            }
            if let Some(s) = &mut self.slots[i].task.nested {
                if let Some((t, became_ready)) = s.wake(ticket, woken_at) {
                    let _ = self.enqueue_ready(i, woken_at);
                    return Some((t, became_ready));
                }
            } else if self.slots[i].task.ticket == ticket
                && let Some(w) = &mut self.slots[i].task.wait
            {
                w.deadline = Duration::ZERO;
                let became_ready = self.enqueue_ready(i, woken_at);
                return Some((i, became_ready));
            }
        }
        None
    }

    fn mark_ready_after_wait(
        &mut self,
        now: Option<Duration>,
        is_sim: bool,
        net: Option<&dyn NetSlot>,
        blocking: Option<&crate::blocking::BlockingPool>,
        ready_tokens: &[usize],
    ) -> u64 {
        let wait_is_ready = |w: Wait| -> bool {
            w.deadline == Duration::ZERO
                || now.is_some_and(|n| w.deadline <= n)
                || match w.op {
                    Op::NetResolve | Op::FileReadAsync | Op::BlockingRun => {
                        is_sim
                            || w.blocking_token()
                                .is_some_and(|tok| blocking.is_some_and(|b| b.is_complete(tok)))
                    }
                    Op::SignalWait => ready_tokens.contains(&(usize::MAX - w.id as usize)),
                    Op::ClockSleep
                    | Op::ClockSleepNs
                    | Op::ChannelWaitSend
                    | Op::ChannelWaitRecv => false,
                    _ => match w.source() {
                        Some((id, write)) => {
                            if is_sim {
                                net.is_none_or(|n| n.ready(id, write))
                            } else {
                                ready_tokens.contains(&(id as usize))
                            }
                        }
                        None => false,
                    },
                }
        };
        let mut woken = 0u64;
        if let Some(s) = &mut self.producer.nested {
            let nested_ready = s.has_exec_completions();
            woken = woken.saturating_add(s.mark_ready_after_wait(
                now,
                is_sim,
                net,
                blocking,
                ready_tokens,
            ));
            if nested_ready && !self.producer.ready {
                self.producer.ready = true;
                self.producer.woken_at = now;
                woken = woken.saturating_add(1);
            }
        } else if let Some(w) = self.producer.wait
            && wait_is_ready(w)
            && !self.producer.ready
        {
            self.producer.ready = true;
            self.producer.woken_at = now;
            woken = woken.saturating_add(1);
        }
        for i in 0..self.slots.len() {
            if self.slots[i].state != SlotState::Running {
                continue;
            }
            if let Some(s) = &mut self.slots[i].task.nested {
                let nested_woken =
                    s.mark_ready_after_wait(now, is_sim, net, blocking, ready_tokens);
                woken = woken.saturating_add(nested_woken);
                // Re-enqueue the owning slot so the nested scope resumes.
                if self.enqueue_ready(i, now) {
                    woken = woken.saturating_add(1);
                }
                continue;
            }
            let Some(w) = self.slots[i].task.wait else {
                continue;
            };
            if wait_is_ready(w) && self.enqueue_ready(i, now) {
                woken = woken.saturating_add(1);
            }
        }
        woken
    }
}

#[derive(Debug)]
enum ScopeKind {
    Static {
        task: usize,
        tasks: Vec<Task>,
        pool: TaskPool,
        reserved_bytes: u64,
    },
    Group(Box<TaskGroupRuntime>),
}

#[derive(Debug)]
pub(crate) struct Scope {
    kind: ScopeKind,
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
            kind: ScopeKind::Static {
                task: 0,
                tasks,
                pool,
                reserved_bytes,
            },
        })
    }

    fn new_group(
        capacity: usize,
        frame_bytes: usize,
        explicit_budget: Option<u64>,
    ) -> Result<Self, ReserveError> {
        Ok(Self {
            kind: ScopeKind::Group(Box::new(TaskGroupRuntime::new(
                capacity,
                frame_bytes,
                explicit_budget,
            )?)),
        })
    }

    fn reserved_bytes(&self) -> u64 {
        match &self.kind {
            ScopeKind::Static { reserved_bytes, .. } => *reserved_bytes,
            ScopeKind::Group(g) => g.budget.total_max_bytes,
        }
    }

    fn active_task(&self) -> &Task {
        match &self.kind {
            ScopeKind::Static { task, tasks, .. } => &tasks[*task],
            ScopeKind::Group(g) => g.active_task(),
        }
    }

    fn active_task_mut(&mut self) -> &mut Task {
        match &mut self.kind {
            ScopeKind::Static { task, tasks, .. } => &mut tasks[*task],
            ScopeKind::Group(g) => g.active_task_mut(),
        }
    }

    fn active_index_label(&self) -> usize {
        match &self.kind {
            ScopeKind::Static { task, .. } => *task,
            ScopeKind::Group(g) => g.active_index_label(),
        }
    }

    fn pool_mut(&mut self) -> &mut TaskPool {
        match &mut self.kind {
            ScopeKind::Static { pool, .. } => pool,
            ScopeKind::Group(g) => &mut g.pool,
        }
    }

    fn has_group(&self) -> bool {
        match &self.kind {
            ScopeKind::Group(_) => true,
            ScopeKind::Static { tasks, .. } => tasks
                .iter()
                .any(|t| t.nested.as_ref().is_some_and(Scope::has_group)),
        }
    }

    fn waits(&self, out: &mut Vec<Wait>) {
        match &self.kind {
            ScopeKind::Static { tasks, .. } => {
                for t in tasks {
                    if let Some(s) = &t.nested {
                        s.waits(out);
                        if let Some(w) = t.wait
                            && w.deadline < Duration::MAX
                        {
                            out.push(w);
                        }
                    } else if let Some(w) = t.wait {
                        out.push(w);
                    }
                }
            }
            ScopeKind::Group(g) => g.waits(out),
        }
    }

    fn collect_exec_bridges(&self, out: &mut Vec<Arc<dyn ExecBridge>>) {
        match &self.kind {
            ScopeKind::Static { tasks, .. } => {
                for t in tasks {
                    if let Some(s) = &t.nested {
                        s.collect_exec_bridges(out);
                    }
                }
            }
            ScopeKind::Group(g) => g.collect_exec_bridges(out),
        }
    }

    fn has_exec_completions(&self) -> bool {
        match &self.kind {
            ScopeKind::Static { tasks, .. } => tasks
                .iter()
                .any(|t| t.nested.as_ref().is_some_and(Scope::has_exec_completions)),
            ScopeKind::Group(g) => g.has_exec_completions(),
        }
    }

    fn has_runnable_work(&self) -> bool {
        match &self.kind {
            ScopeKind::Static { tasks, .. } => tasks.iter().any(|t| {
                t.wait.is_some_and(|w| w.op == Op::CoopYield)
                    || t.nested.as_ref().is_some_and(Scope::has_runnable_work)
            }),
            ScopeKind::Group(g) => g.has_runnable_work(),
        }
    }

    fn first_waiter(&self, id: i64, op: Option<Op>) -> Option<u64> {
        match &self.kind {
            ScopeKind::Static { tasks, .. } => tasks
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
                .min(),
            ScopeKind::Group(g) => g.first_waiter(id, op),
        }
    }

    fn wake(&mut self, ticket: u64, woken_at: Option<Duration>) -> Option<(usize, bool)> {
        match &mut self.kind {
            ScopeKind::Static { tasks, .. } => {
                for (i, t) in tasks.iter_mut().enumerate() {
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
            ScopeKind::Group(g) => g.wake(ticket, woken_at),
        }
    }

    fn mark_ready_after_wait(
        &mut self,
        now: Option<Duration>,
        is_sim: bool,
        net: Option<&dyn NetSlot>,
        blocking: Option<&crate::blocking::BlockingPool>,
        ready_tokens: &[usize],
    ) -> u64 {
        match &mut self.kind {
            ScopeKind::Static { tasks, .. } => {
                let mut woken = 0u64;
                for t in tasks {
                    if let Some(s) = &mut t.nested {
                        let nested_exec_ready = s.has_exec_completions();
                        woken = woken.saturating_add(s.mark_ready_after_wait(
                            now,
                            is_sim,
                            net,
                            blocking,
                            ready_tokens,
                        ));
                        if (nested_exec_ready
                            || (t.wait.is_some_and(|w| now.is_some_and(|n| w.deadline <= n))))
                            && !t.ready
                        {
                            t.ready = true;
                            t.woken_at = now;
                            woken = woken.saturating_add(1);
                        }
                    } else if let Some(w) = t.wait
                        && (now.is_some_and(|n| w.deadline <= n)
                            || w.blocking_token()
                                .is_some_and(|tok| blocking.is_some_and(|b| b.is_complete(tok))))
                        && !t.ready
                    {
                        t.ready = true;
                        t.woken_at = now;
                        woken = woken.saturating_add(1);
                    }
                }
                woken
            }
            ScopeKind::Group(g) => {
                g.mark_ready_after_wait(now, is_sim, net, blocking, ready_tokens)
            }
        }
    }

    pub fn acquired(&mut self, id: i64) {
        self.active_task_mut().handles.insert(id);
    }

    pub fn released(&mut self, id: i64) {
        match &mut self.kind {
            ScopeKind::Static { tasks, .. } => {
                for task in tasks {
                    task.handles.remove(&id);
                }
            }
            ScopeKind::Group(g) => {
                g.producer.handles.remove(&id);
                for slot in &mut g.slots {
                    slot.task.handles.remove(&id);
                }
            }
        }
    }

    pub fn cancelled_handles(&mut self) -> BTreeSet<i64> {
        std::mem::take(&mut self.active_task_mut().handles)
    }

    pub fn set_timeout(&mut self, ms: i64) {
        self.active_task_mut().timeout = ms;
    }

    pub fn timeout(&self) -> i64 {
        self.active_task().timeout
    }

    pub fn set_resolve_target(&mut self, host: String, port: u16) {
        self.active_task_mut().resolve = Some((host, port));
    }

    pub fn resolve_target(&self) -> Option<&(String, u16)> {
        self.active_task().resolve.as_ref()
    }

    pub fn take_resolve_target(&mut self) -> Option<(String, u16)> {
        self.active_task_mut().resolve.take()
    }
}

impl Services {
    pub(super) fn current_wait(&self) -> Option<Wait> {
        self.scope.as_ref()?.active_task().wait
    }

    pub(super) fn suspend(&mut self, w: Wait) -> bool {
        let Some(s) = self.scope.as_mut() else {
            return false;
        };
        let task_label = s.active_index_label();
        let first = s.active_task_mut().wait.replace(w).is_none();
        if first {
            self.wait_ticket = self.wait_ticket.saturating_add(1);
            let ticket = self.wait_ticket;
            let was_ready = {
                let active = s.active_task_mut();
                active.ticket = ticket;
                active.woken_at = None;
                std::mem::replace(&mut active.ready, false)
            };
            s.pool_mut().begin_io();
            self.telemetry.on_io_begin(was_ready);
            if matches!(w.op, Op::ChannelWaitSend) {
                self.telemetry.on_admission_stall();
            }
            self.record(|| format!("async.pending {task_label} {:?}", w.op));
        }
        true
    }

    pub(super) fn ack(&mut self) {
        let now = self.telemetry_now();
        let is_sim = self.is_sim();
        if let Some(s) = self.scope.as_mut()
            && s.active_task_mut().wait.take().is_some()
        {
            s.pool_mut().ack_io_complete();
            let task_label = s.active_index_label();
            let (cancelled, woken_at, became_ready) = {
                let active = s.active_task_mut();
                let cancelled = active.cancelled;
                let woken_at = active.woken_at.take();
                let became_ready = if !cancelled && !active.ready {
                    active.ready = true;
                    true
                } else {
                    false
                };
                (cancelled, woken_at, became_ready)
            };
            self.telemetry.on_io_ack(became_ready);
            if !cancelled && let (Some(ts), Some(now)) = (woken_at, now) {
                self.telemetry
                    .on_wake_to_poll(is_sim, now.saturating_sub(ts));
            }
            self.record(|| format!("async.ack {task_label}"));
        }
    }

    pub(crate) fn attach_exec_bridge(&mut self, bridge: Arc<dyn ExecBridge>) -> bool {
        let Some(Scope {
            kind: ScopeKind::Group(g),
        }) = self.scope.as_mut()
        else {
            return false;
        };
        if g.exec_bridge.is_some() {
            return false;
        }
        g.exec_bridge = Some(bridge);
        true
    }

    pub(crate) fn active_exec_bridge(&self) -> Option<Arc<dyn ExecBridge>> {
        let Some(Scope {
            kind: ScopeKind::Group(g),
        }) = self.scope.as_ref()
        else {
            return None;
        };
        g.exec_bridge.clone()
    }

    pub(crate) fn active_group_failed_or_cancelled(&self) -> bool {
        matches!(
            self.scope.as_ref(),
            Some(Scope {
                kind: ScopeKind::Group(g),
            }) if g.failed || g.cancelled
        )
    }

    pub(super) fn wait_for(&mut self, waits: &[Wait]) -> io::Result<()> {
        #[cfg(not(target_family = "wasm"))]
        {
            if waits.iter().any(|w| w.blocking_token().is_some())
                && let Some(sink) = self.blocking_wake_sink()
            {
                let sinks = [sink];
                return self.wait_for_ready_with_wakes(waits, None, &sinks);
            }
            self.wait_for_ready_with_wakes(waits, None, &[])
        }
        #[cfg(target_family = "wasm")]
        {
            self.wait_for_ready_with_wakes(waits, None)
        }
    }

    fn wait_for_ready_with_wakes(
        &mut self,
        waits: &[Wait],
        ready_out: Option<&mut Vec<usize>>,
        #[cfg(not(target_family = "wasm"))] wake_sinks: &[Arc<dyn WakeSink>],
    ) -> io::Result<()> {
        #[cfg(not(target_family = "wasm"))]
        let has_wake_sinks = !wake_sinks.is_empty();
        #[cfg(target_family = "wasm")]
        let has_wake_sinks = false;

        let deadline = match waits.iter().map(|w| w.deadline).min() {
            Some(d) => d,
            None if has_wake_sinks => Duration::MAX,
            None => return Ok(()),
        };
        if !has_wake_sinks
            && waits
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
            #[cfg(not(target_family = "wasm"))]
            if !self.is_sim() && self.coop.enabled {
                let has_io = waits
                    .iter()
                    .any(|w| w.source().is_some() || w.op == Op::SignalWait);
                let due = self.coop.polls_since_reactor >= self.coop.config.reactor_cadence as u64
                    || waits.iter().any(|w| w.op == Op::CoopYield);
                if has_io && due {
                    let _ = self.poll_host_nonblocking(waits, ready_out, wake_sinks);
                    self.coop.polls_since_reactor = 0;
                    self.telemetry.on_coop_reactor_service();
                }
            }
            return Ok(());
        }
        if self.is_sim() {
            if has_wake_sinks {
                // In simulation mode executor jobs run inline during submit; any remaining
                // wait advances virtual time only if there is a real deadline.
                if deadline != Duration::MAX {
                    let before = self.virtual_time;
                    self.virtual_time = self.virtual_time.max(deadline);
                    self.telemetry
                        .on_wait(true, self.virtual_time.saturating_sub(before));
                }
                return Ok(());
            }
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
            let _ = ready_out;
            Err(io::ErrorKind::Unsupported.into())
        }
        #[cfg(not(target_family = "wasm"))]
        {
            let started = self.telemetry.enabled.then(std::time::Instant::now);
            let stats = self.wait_for_host(waits, deadline, ready_out, wake_sinks)?;
            self.coop.polls_since_reactor = 0;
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
    fn poll_host_nonblocking(
        &mut self,
        waits: &[Wait],
        ready_out: Option<&mut Vec<usize>>,
        wake_sinks: &[Arc<dyn WakeSink>],
    ) -> io::Result<()> {
        let now = std::time::Instant::now();
        let sources: Vec<(i64, bool)> = waits.iter().filter_map(|w| w.source()).collect();
        #[cfg(unix)]
        let signals: Vec<i64> = waits
            .iter()
            .filter(|w| w.op == Op::SignalWait)
            .map(|w| w.id)
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect();
        if let Some(net) = self.net.as_deref_mut()
            && !sources.is_empty()
        {
            #[cfg(unix)]
            let sig_fds: Vec<_> = signals
                .iter()
                .map(|&id| (usize::MAX - id as usize, self.signals.fd(id)))
                .collect();
            let stats = net.wait(
                &sources,
                #[cfg(unix)]
                &sig_fds,
                Some(now),
                ready_out,
                wake_sinks,
            )?;
            if stats.polls > 0 || stats.registrations > 0 || stats.events > 0 {
                self.telemetry.on_reactor_wait(stats);
            }
            return Ok(());
        }
        #[cfg(unix)]
        if !signals.is_empty() {
            self.signals
                .wait_with_wakes(&signals, Some(now), wake_sinks)?;
            if let Some(out) = ready_out {
                for &id in &signals {
                    out.push(usize::MAX - id as usize);
                }
            }
        }
        Ok(())
    }

    /// Performs a single non-blocking reactor and timer readiness service pass for the active
    /// scope without advancing virtual time or blocking on OS I/O.
    fn service_reactor_nonblocking(&mut self) {
        self.coop.polls_since_reactor = 0;
        let Some(s) = self.scope.as_ref() else {
            return;
        };
        let has_waits = match &s.kind {
            ScopeKind::Group(g) => g.pool.in_flight_io() > 0 || g.producer.wait.is_some(),
            ScopeKind::Static { pool, .. } => pool.in_flight_io() > 0,
        };
        if !has_waits {
            return;
        }
        let mut waits = Vec::new();
        s.waits(&mut waits);
        if waits.is_empty() {
            return;
        }
        let mut ready_tokens = Vec::new();
        #[cfg(not(target_family = "wasm"))]
        if !self.is_sim() {
            let mut exec_bridges = Vec::new();
            s.collect_exec_bridges(&mut exec_bridges);
            let mut wake_sinks: Vec<Arc<dyn WakeSink>> =
                exec_bridges.iter().map(|b| b.wake_sink()).collect();
            if let Some(sink) = self.blocking_wake_sink() {
                wake_sinks.push(sink);
            }
            let has_io = waits
                .iter()
                .any(|w| w.source().is_some() || w.op == Op::SignalWait);
            if has_io {
                let _ = self.poll_host_nonblocking(&waits, Some(&mut ready_tokens), &wake_sinks);
            }
        }
        let now = self.now_for_wait();
        let is_sim = self.is_sim();
        let net = self.net.as_deref();
        let blocking = self.blocking.as_ref();
        if let Some(scope) = self.scope.as_mut() {
            let woken = scope.mark_ready_after_wait(now, is_sim, net, blocking, &ready_tokens);
            for _ in 0..woken {
                self.telemetry.on_wakeup();
            }
        }
        self.telemetry.on_coop_reactor_service();
    }

    #[cfg(not(target_family = "wasm"))]
    fn wait_for_host(
        &mut self,
        waits: &[Wait],
        deadline: Duration,
        ready_out: Option<&mut Vec<usize>>,
        wake_sinks: &[Arc<dyn WakeSink>],
    ) -> io::Result<crate::telemetry::ReactorWaitStats> {
        use std::time::Instant;
        if wake_sinks.iter().any(|s| s.has_pending()) {
            return Ok(crate::telemetry::ReactorWaitStats::default());
        }
        let remaining =
            deadline.saturating_sub(self.monotonic().ok_or(io::ErrorKind::Unsupported)?);
        if wake_sinks.is_empty()
            && !waits.is_empty()
            && waits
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
        #[cfg(unix)]
        let has_signals = !signals.is_empty();
        #[cfg(not(unix))]
        let has_signals = false;
        if sources.is_empty() && !has_signals && !wake_sinks.is_empty() {
            wait_on_wake_sinks(wake_sinks, end);
            return Ok(crate::telemetry::ReactorWaitStats::default());
        }
        // Socket readiness needs the network's reactor, which only the network slot reaches.
        if let Some(net) = self.net.as_deref_mut() {
            #[cfg(unix)]
            let signals: Vec<_> = signals
                .iter()
                .map(|&id| (usize::MAX - id as usize, self.signals.fd(id)))
                .collect();
            return net.wait(
                &sources,
                #[cfg(unix)]
                &signals,
                end,
                ready_out,
                wake_sinks,
            );
        }
        if !sources.is_empty() {
            // Only network ops wait on a socket, so without the network no source exists.
            return Err(io::ErrorKind::NotFound.into());
        }
        #[cfg(unix)]
        {
            self.signals.wait_with_wakes(&signals, end, wake_sinks)?;
            if let Some(out) = ready_out {
                for &id in &signals {
                    out.push(usize::MAX - id as usize);
                }
            }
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
            let reserved_bytes = scope.reserved_bytes();
            if let Some(parent) = self.scope.replace(scope) {
                self.scope_parents.push(parent);
            }
            self.telemetry.on_scope_begin(count as u64, reserved_bytes);
            self.record(|| "async.begin".into());
            return 0;
        }
        if code == Op::ScopePark as i64 {
            let mut deadline = if id > 0 {
                self.now_for_wait()
                    .map(|now| now.saturating_add(Duration::from_millis(id as u64)))
                    .unwrap_or(Duration::MAX)
            } else {
                Duration::MAX
            };
            let Some(mut parent) = self.scope_parents.pop() else {
                return -1;
            };
            let Some(child) = self.scope.take() else {
                return -1;
            };
            let child_runnable = child.has_runnable_work();
            if child_runnable {
                deadline = Duration::ZERO;
            }
            self.coop.inherited_remaining = None;
            parent.active_task_mut().nested = Some(child);
            self.scope = Some(parent);
            self.suspend(Wait {
                deadline,
                op: Op::ScopePark,
                id: 0,
                pending_socket: None,
            });
            if child_runnable {
                let now = self.telemetry_now();
                if let Some(scope) = self.scope.as_mut() {
                    match &mut scope.kind {
                        ScopeKind::Group(g) => {
                            if let Some(idx) = g.active_slot {
                                let id = SlotId {
                                    index: idx as u32,
                                    generation: g.slots[idx].generation,
                                };
                                if g.enqueue_ready(idx, now) {
                                    self.telemetry.on_ready_enqueued(id.pack() as u64);
                                }
                                g.active_slot = None;
                            }
                        }
                        ScopeKind::Static { task, tasks, .. } => {
                            let idx = *task;
                            tasks[idx].ready = true;
                            tasks[idx].woken_at = now;
                            self.telemetry.on_ready_enqueued(idx as u64);
                        }
                    }
                }
            }
            return 0;
        }
        if code == Op::ScopeResume as i64 {
            let Some(parent) = self.scope.as_mut() else {
                return -1;
            };
            let Some(child) = parent.active_task_mut().nested.take() else {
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

    pub(crate) fn on_budget_rejected(&mut self) {
        self.telemetry.on_budget_rejected();
    }

    pub(crate) fn on_transfer_failed(&mut self) {
        self.telemetry.on_transfer_failed();
    }

    /// Checks whether `raw_slot_id` is a live `Reserved` slot in the active dynamic task group
    /// without mutating any slot or handle ownership state.
    pub(crate) fn group_can_attach_handle(&self, raw_slot_id: i64) -> bool {
        let Some(Scope {
            kind: ScopeKind::Group(g),
        }) = self.scope.as_ref()
        else {
            return false;
        };
        let Some((idx, _)) = g.validate_slot(raw_slot_id) else {
            return false;
        };
        g.slots[idx].state == SlotState::Reserved
    }

    /// Attaches a uniquely owned linear handle to a reserved dynamic group slot,
    /// removing it from the producer's handle set so cleanup has exactly one owner.
    pub(crate) fn group_attach_handle(&mut self, raw_slot_id: i64, handle_id: i64) -> bool {
        let Some(Scope {
            kind: ScopeKind::Group(g),
        }) = self.scope.as_mut()
        else {
            return false;
        };
        let Some((idx, _)) = g.validate_slot(raw_slot_id) else {
            g.pool.record_stale_wake_rejected();
            self.telemetry.on_stale_wake_rejected();
            return false;
        };
        if g.slots[idx].state != SlotState::Reserved {
            return false;
        }
        g.producer.handles.remove(&handle_id);
        for parent in &mut self.scope_parents {
            parent.released(handle_id);
        }
        g.slots[idx].task.handles.insert(handle_id);
        true
    }

    /// Executes a dynamic task-group runtime operation (`Op::GroupBegin..=Op::GroupQuery`).
    /// Returns `(status_or_slot_id, handles_to_close)`.
    pub(crate) fn group_operation_with_budget(
        &mut self,
        code: i64,
        arg: i64,
        extra: usize,
        explicit_budget: Option<u64>,
    ) -> (i64, Vec<i64>) {
        let mut handles_to_close = Vec::new();
        if code == Op::GroupBegin as i64 {
            let Ok(cap) = usize::try_from(arg) else {
                self.telemetry.on_admission_stall();
                return (GROUP_ERR_INVALID_CAPACITY, handles_to_close);
            };
            let scope = match Scope::new_group(cap, extra, explicit_budget) {
                Ok(s) => s,
                Err(ReserveError::BudgetExceeded) => {
                    self.telemetry.on_budget_rejected();
                    return (GROUP_ERR_BUDGET_EXCEEDED, handles_to_close);
                }
                Err(_) => {
                    self.telemetry.on_admission_stall();
                    return (GROUP_ERR_INVALID_CAPACITY, handles_to_close);
                }
            };
            let (frame_bytes, runtime_bytes) = match &scope.kind {
                ScopeKind::Group(g) => (g.budget.total_frames_bytes, g.budget.total_runtime_bytes),
                ScopeKind::Static { reserved_bytes, .. } => (0, *reserved_bytes),
            };
            if let Some(parent) = self.scope.replace(scope) {
                self.scope_parents.push(parent);
            }
            self.telemetry
                .on_group_begin_detailed(frame_bytes, runtime_bytes);
            self.record(|| format!("async.group.begin {cap}"));
            return (0, handles_to_close);
        }
        if code == Op::GroupPopReady as i64 && self.coop.enabled {
            if self.coop.consecutive_polls >= self.coop.config.max_consecutive_polls as u64 {
                self.coop.consecutive_polls = 0;
                if let Some(Scope {
                    kind: ScopeKind::Group(g),
                }) = self.scope.as_mut()
                {
                    g.active_slot = None;
                }
                return (0, handles_to_close);
            }
            if self.coop.polls_since_reactor >= self.coop.config.reactor_cadence as u64 {
                self.service_reactor_nonblocking();
            }
        }
        let now = self.telemetry_now();
        let is_sim = self.is_sim();
        let Some(Scope {
            kind: ScopeKind::Group(g),
        }) = self.scope.as_mut()
        else {
            return (GROUP_ERR_INVALID_CAPACITY, handles_to_close);
        };
        let res = match code {
            c if c == Op::GroupReserve as i64 => {
                if g.cancelled {
                    self.telemetry.on_admission_stall();
                    GROUP_ERR_CANCELLED
                } else if g.failed {
                    self.telemetry.on_admission_stall();
                    GROUP_ERR_FAILED
                } else if g.closed {
                    self.telemetry.on_admission_stall();
                    GROUP_ERR_CLOSED
                } else if g.free_queue.is_empty() {
                    self.telemetry.on_admission_stall();
                    GROUP_ERR_FULL
                } else {
                    // Reserve budget and slot atomically: check budget before popping free_queue.
                    match g.pool.try_reserve_slot_budget() {
                        Ok(()) => {
                            let idx = g
                                .free_queue
                                .pop_front()
                                .expect("free_queue checked non-empty");
                            let slot = &mut g.slots[idx as usize];
                            slot.state = SlotState::Reserved;
                            slot.task = Task::default();
                            slot.in_ready_queue = false;
                            slot.in_cancel_queue = false;
                            g.reserved_count += 1;
                            SlotId {
                                index: idx,
                                generation: slot.generation,
                            }
                            .pack()
                        }
                        Err(ReserveError::BudgetExceeded) => {
                            self.telemetry.on_budget_rejected();
                            GROUP_ERR_BUDGET_EXCEEDED
                        }
                        Err(ReserveError::Full) => {
                            self.telemetry.on_admission_stall();
                            GROUP_ERR_FULL
                        }
                        Err(ReserveError::Overflow) => {
                            self.telemetry.on_budget_rejected();
                            GROUP_ERR_INVALID_CAPACITY
                        }
                    }
                }
            }
            c if c == Op::GroupReleasePermit as i64 => {
                let Some((idx, _)) = g.validate_slot(arg) else {
                    g.pool.record_stale_wake_rejected();
                    self.telemetry.on_stale_wake_rejected();
                    return (GROUP_ERR_STALE, handles_to_close);
                };
                if g.slots[idx].state != SlotState::Reserved {
                    g.pool.record_stale_wake_rejected();
                    self.telemetry.on_stale_wake_rejected();
                    return (GROUP_ERR_STALE, handles_to_close);
                }
                handles_to_close.extend(std::mem::take(&mut g.slots[idx].task.handles));
                g.slots[idx].state = SlotState::Free;
                g.slots[idx].generation = SlotId::next_generation(g.slots[idx].generation);
                g.reserved_count -= 1;
                let _ = g.pool.release_slot();
                let _ = g.free_queue.push_back(idx as u32);
                0
            }
            c if c == Op::GroupSpawnReserved as i64 => {
                let Some((idx, id)) = g.validate_slot(arg) else {
                    g.pool.record_stale_wake_rejected();
                    self.telemetry.on_stale_wake_rejected();
                    return (GROUP_ERR_STALE, handles_to_close);
                };
                if g.slots[idx].state != SlotState::Reserved {
                    g.pool.record_stale_wake_rejected();
                    self.telemetry.on_stale_wake_rejected();
                    return (GROUP_ERR_STALE, handles_to_close);
                }
                let slot = &mut g.slots[idx];
                slot.state = SlotState::Running;
                slot.task.ready = true;
                slot.task.cancelled = false;
                slot.task.failed = false;
                slot.task.woken_at = None;
                g.reserved_count -= 1;
                g.running_count += 1;
                if g.exec_bridge.is_none() && g.ready_queue.push_back(id) {
                    slot.in_ready_queue = true;
                    self.telemetry.on_ready_enqueued(id.pack() as u64);
                }
                self.telemetry.on_group_admit();
                self.record(|| format!("async.group.spawn {idx}"));
                0
            }
            c if c == Op::GroupSelectSlot as i64 => {
                let Some((idx, _)) = g.validate_slot(arg) else {
                    g.pool.record_stale_wake_rejected();
                    self.telemetry.on_stale_wake_rejected();
                    return (GROUP_ERR_STALE, handles_to_close);
                };
                g.active_slot = Some(idx);
                0
            }
            c if c == Op::GroupSelectProducer as i64 => {
                g.active_slot = None;
                0
            }
            c if c == Op::GroupPopReady as i64 => loop {
                let Some(id) = g.ready_queue.pop_front() else {
                    g.active_slot = None;
                    self.coop.consecutive_polls = 0;
                    break 0;
                };
                let idx = id.index as usize;
                let valid = idx < g.capacity
                    && g.slots[idx].generation == id.generation
                    && g.slots[idx].state == SlotState::Running;
                if !valid {
                    g.pool.record_stale_wake_rejected();
                    self.telemetry.on_stale_wake_rejected();
                    self.telemetry.on_ready_cleared(id.pack() as u64);
                    continue;
                }
                g.slots[idx].in_ready_queue = false;
                g.active_slot = Some(idx);
                self.coop.consecutive_polls = self.coop.consecutive_polls.saturating_add(1);
                self.coop.polls_since_reactor = self.coop.polls_since_reactor.saturating_add(1);
                self.telemetry.on_poll();
                self.telemetry.on_ready_polled(id.pack() as u64);
                let woken_at = g.slots[idx].task.woken_at.take();
                if let (Some(ts), Some(now)) = (woken_at, now) {
                    self.telemetry
                        .on_wake_to_poll(is_sim, now.saturating_sub(ts));
                }
                break id.pack();
            },
            c if c == Op::GroupCompleteOk as i64 => {
                let Some((idx, id)) = g.validate_slot(arg) else {
                    g.pool.record_stale_wake_rejected();
                    self.telemetry.on_stale_wake_rejected();
                    return (GROUP_ERR_STALE, handles_to_close);
                };
                if g.slots[idx].state != SlotState::Running {
                    return (GROUP_ERR_STALE, handles_to_close);
                }
                if g.slots[idx].task.wait.is_some() || g.slots[idx].task.nested.is_some() {
                    self.telemetry.on_premature_reclaim_rejected();
                    return (GROUP_ERR_PREMATURE_RECLAIM, handles_to_close);
                }
                let was_ready = std::mem::replace(&mut g.slots[idx].task.ready, false);
                g.slots[idx].task.woken_at = None;
                g.slots[idx].state = SlotState::CompletedOk;
                g.running_count -= 1;
                g.completed_count += 1;
                let pushed = g.completion_queue.push_back(id);
                debug_assert!(pushed, "bounded completion queue must never overflow");
                g.active_slot = None;
                self.telemetry.on_group_complete(false, was_ready);
                self.record(|| format!("async.group.ok {idx}"));
                0
            }
            c if c == Op::GroupCompleteErr as i64 => {
                let Some((idx, id)) = g.validate_slot(arg) else {
                    g.pool.record_stale_wake_rejected();
                    self.telemetry.on_stale_wake_rejected();
                    return (GROUP_ERR_STALE, handles_to_close);
                };
                if g.slots[idx].state != SlotState::Running {
                    return (GROUP_ERR_STALE, handles_to_close);
                }
                if g.slots[idx].task.wait.is_some() || g.slots[idx].task.nested.is_some() {
                    self.telemetry.on_premature_reclaim_rejected();
                    return (GROUP_ERR_PREMATURE_RECLAIM, handles_to_close);
                }
                let was_ready = std::mem::replace(&mut g.slots[idx].task.ready, false);
                g.slots[idx].task.woken_at = None;
                g.slots[idx].task.failed = true;
                g.running_count -= 1;
                self.telemetry.on_group_complete(true, was_ready);
                if g.first_error_slot.is_none() {
                    g.first_error_slot = Some(id);
                    g.slots[idx].state = SlotState::CompletedErr;
                    g.completed_count += 1;
                    g.failed = true;
                    g.closed = true;
                    g.enqueue_cancel_all_running(Some(idx));
                    g.release_all_reserved(&mut handles_to_close);
                    let discarded = g.discard_completed(true, &mut handles_to_close);
                    for _ in 0..discarded {
                        self.telemetry.on_group_slot_reclaimed();
                    }
                    if let Some(bridge) = g.exec_bridge.clone() {
                        bridge.cancel_and_wait_all();
                    }
                } else {
                    handles_to_close.extend(std::mem::take(&mut g.slots[idx].task.handles));
                    g.slots[idx].task = Task::default();
                    g.slots[idx].state = SlotState::Free;
                    g.slots[idx].generation = SlotId::next_generation(g.slots[idx].generation);
                    let _ = g.pool.release_slot();
                    let _ = g.free_queue.push_back(idx as u32);
                    self.telemetry.on_group_slot_reclaimed();
                }
                g.active_slot = None;
                self.record(|| format!("async.group.err {idx}"));
                0
            }
            c if c == Op::GroupPopNext as i64 => {
                if g.failed && g.first_error_slot.is_some() && !g.error_delivered {
                    GROUP_ERR_FAILED
                } else {
                    loop {
                        let Some(id) = g.completion_queue.pop_front() else {
                            if g.running_count > 0 || g.cancelling_count > 0 || g.reserved_count > 0
                            {
                                break GROUP_ERR_EMPTY;
                            } else {
                                break 0;
                            }
                        };
                        let idx = id.index as usize;
                        if idx < g.capacity
                            && g.slots[idx].generation == id.generation
                            && g.slots[idx].state == SlotState::CompletedOk
                        {
                            break id.pack();
                        }
                    }
                }
            }
            c if c == Op::GroupTakeErrorSlot as i64 => {
                if let Some(id) = g.first_error_slot
                    && !g.error_delivered
                {
                    g.error_delivered = true;
                    id.pack()
                } else {
                    0
                }
            }
            c if c == Op::GroupReclaimSlot as i64 => {
                let Some((idx, id)) = g.validate_slot(arg) else {
                    g.pool.record_stale_wake_rejected();
                    self.telemetry.on_stale_wake_rejected();
                    return (GROUP_ERR_STALE, handles_to_close);
                };
                if !matches!(
                    g.slots[idx].state,
                    SlotState::CompletedOk | SlotState::CompletedErr
                ) {
                    return (GROUP_ERR_STALE, handles_to_close);
                }
                if g.slots[idx].task.wait.is_some() || g.slots[idx].task.nested.is_some() {
                    self.telemetry.on_premature_reclaim_rejected();
                    return (GROUP_ERR_PREMATURE_RECLAIM, handles_to_close);
                }
                handles_to_close.extend(std::mem::take(&mut g.slots[idx].task.handles));
                if g.first_error_slot == Some(id) {
                    g.first_error_slot = None;
                }
                g.slots[idx].task = Task::default();
                g.slots[idx].in_ready_queue = false;
                g.slots[idx].in_cancel_queue = false;
                g.slots[idx].state = SlotState::Free;
                g.slots[idx].generation = SlotId::next_generation(g.slots[idx].generation);
                g.completed_count -= 1;
                let _ = g.pool.release_slot();
                let _ = g.free_queue.push_back(idx as u32);
                self.telemetry.on_group_slot_reclaimed();
                0
            }
            c if c == Op::GroupPopCancel as i64 => {
                let popped = loop {
                    let Some(id) = g.cancel_queue.pop_front() else {
                        g.active_slot = None;
                        break None;
                    };
                    let idx = id.index as usize;
                    if idx < g.capacity
                        && g.slots[idx].generation == id.generation
                        && g.slots[idx].state == SlotState::Cancelling
                    {
                        g.slots[idx].in_cancel_queue = false;
                        g.active_slot = Some(idx);
                        break Some((idx, id));
                    }
                };
                if let Some((idx, id)) = popped {
                    let first_cancel = !g.slots[idx].task.cancelled;
                    if first_cancel {
                        g.slots[idx].task.cancelled = true;
                        let was_ready = std::mem::replace(&mut g.slots[idx].task.ready, false);
                        g.slots[idx].task.woken_at = None;
                        self.telemetry.on_cancel_requested(was_ready);
                        self.telemetry.on_ready_cleared(id.pack() as u64);
                    }
                    self.record(|| format!("async.cancel {idx}"));
                    if let Some(tok) = self.current_wait().and_then(Wait::blocking_token) {
                        self.cancel_blocking_job(tok);
                    } else if let Some(hid) = self.current_wait().and_then(Wait::abort_handle) {
                        self.close(hid);
                    }
                    if self.current_wait().is_some() {
                        self.ack();
                    } else {
                        self.record(|| format!("async.ack {idx}"));
                    }
                    if first_cancel {
                        let delay = self
                            .telemetry_now()
                            .zip(now)
                            .map_or(Duration::ZERO, |(end, start)| end.saturating_sub(start));
                        self.telemetry.on_cancel_acked(is_sim, delay);
                    }
                    if let Some(Scope {
                        kind: ScopeKind::Group(g2),
                    }) = self.scope.as_mut()
                    {
                        handles_to_close.extend(std::mem::take(&mut g2.slots[idx].task.handles));
                    }
                    id.pack()
                } else {
                    0
                }
            }
            c if c == Op::GroupCancelAck as i64 => {
                let Some((idx, _)) = g.validate_slot(arg) else {
                    g.pool.record_stale_wake_rejected();
                    self.telemetry.on_stale_wake_rejected();
                    return (GROUP_ERR_STALE, handles_to_close);
                };
                if g.slots[idx].state != SlotState::Cancelling {
                    return (GROUP_ERR_STALE, handles_to_close);
                }
                if g.slots[idx].task.wait.is_some() || g.slots[idx].task.nested.is_some() {
                    self.telemetry.on_premature_reclaim_rejected();
                    return (GROUP_ERR_PREMATURE_RECLAIM, handles_to_close);
                }
                handles_to_close.extend(std::mem::take(&mut g.slots[idx].task.handles));
                g.slots[idx].task = Task::default();
                g.slots[idx].in_ready_queue = false;
                g.slots[idx].in_cancel_queue = false;
                g.slots[idx].state = SlotState::Free;
                g.slots[idx].generation = SlotId::next_generation(g.slots[idx].generation);
                g.cancelling_count -= 1;
                let _ = g.pool.release_slot();
                let _ = g.free_queue.push_back(idx as u32);
                g.active_slot = None;
                self.telemetry.on_group_slot_reclaimed();
                0
            }
            c if c == Op::GroupClose as i64 => {
                if g.closed {
                    0
                } else {
                    g.closed = true;
                    1
                }
            }
            c if c == Op::GroupCancelAll as i64 => {
                g.closed = true;
                g.cancelled = true;
                g.release_all_reserved(&mut handles_to_close);
                g.enqueue_cancel_all_running(None);
                let discarded = g.discard_completed(false, &mut handles_to_close);
                for _ in 0..discarded {
                    self.telemetry.on_group_slot_reclaimed();
                }
                g.ready_queue.clear();
                if let Some(bridge) = g.exec_bridge.clone() {
                    bridge.cancel_and_wait_all();
                }
                // Also abort any in-flight wait on the producer itself if present.
                let prod_blocking = g.producer.wait.and_then(Wait::blocking_token);
                let prod_abort = g.producer.wait.and_then(Wait::abort_handle);
                let prod_had_wait = g.producer.wait.is_some();
                g.active_slot = None;
                if let Some(tok) = prod_blocking {
                    self.cancel_blocking_job(tok);
                } else if let Some(hid) = prod_abort {
                    self.close(hid);
                }
                if prod_had_wait {
                    self.ack();
                }
                0
            }
            c if c == Op::GroupQuery as i64 => match arg {
                GROUP_QUERY_CAPACITY => g.capacity as i64,
                GROUP_QUERY_LIVE => {
                    (g.reserved_count + g.running_count + g.cancelling_count) as i64
                }
                GROUP_QUERY_COMPLETED => g.completed_count as i64,
                GROUP_QUERY_IS_CLOSED => i64::from(g.closed),
                GROUP_QUERY_IS_FAILED => i64::from(g.failed),
                GROUP_QUERY_IS_CANCELLED => i64::from(g.cancelled),
                GROUP_QUERY_HAS_ERROR => {
                    i64::from(g.first_error_slot.is_some() && !g.error_delivered)
                }
                GROUP_QUERY_FRAME_BYTES => g.budget.frame_bytes_per_slot as i64,
                GROUP_QUERY_SLOT_BYTES => g.budget.per_slot_bytes as i64,
                GROUP_QUERY_SHARED_BYTES => g.budget.shared_group_bytes as i64,
                GROUP_QUERY_RESERVED_BYTES => g.live_reserved_bytes() as i64,
                GROUP_QUERY_BUDGET_BYTES => g.budget.budget_limit_bytes as i64,
                GROUP_QUERY_RESERVE_STATUS => {
                    if g.cancelled {
                        GROUP_ERR_CANCELLED
                    } else if g.failed {
                        GROUP_ERR_FAILED
                    } else if g.closed {
                        GROUP_ERR_CLOSED
                    } else if !g.free_queue.is_empty() {
                        if g.pool.can_reserve_budget() {
                            0
                        } else if g.completed_count > 0 {
                            GROUP_ERR_DRAIN_REQUIRED
                        } else {
                            GROUP_ERR_BUDGET_EXCEEDED
                        }
                    } else if g.completed_count > 0 {
                        GROUP_ERR_DRAIN_REQUIRED
                    } else {
                        GROUP_ERR_FULL
                    }
                }
                _ => GROUP_ERR_INVALID_CAPACITY,
            },
            _ => GROUP_ERR_INVALID_CAPACITY,
        };
        (res, handles_to_close)
    }

    /// Handles cooperative execution budget operations (`Op::CoopYield..=Op::CoopGetConfig`).
    pub fn coop_operation(&mut self, code: i64, buf: &[u8], arg: i64) -> i64 {
        match code {
            c if c == Op::CoopYield as i64 => {
                let explicit = arg == 0;
                let units = if arg < 0 {
                    self.coop.config.task_budget.max(0) as u64
                } else {
                    arg as u64
                };
                if self.scope.is_none() {
                    self.telemetry.on_coop_yield(explicit, units);
                    return 0;
                }
                if let Some(w) = self.current_wait() {
                    if w.op == Op::CoopYield {
                        self.ack();
                        return 0;
                    }
                    // Active task already holds another wait; do not overwrite it.
                    return 0;
                }
                self.telemetry.on_coop_yield(explicit, units);
                self.coop.inherited_remaining = None;
                let now = self.telemetry_now();
                if !self.suspend(Wait {
                    deadline: Duration::ZERO,
                    op: Op::CoopYield,
                    id: 0,
                    pending_socket: None,
                }) {
                    return 0;
                }
                let label = self.scope.as_ref().map_or(0, Scope::active_index_label);
                self.record(|| format!("async.coop.yield {label}"));
                if let Some(scope) = self.scope.as_mut() {
                    match &mut scope.kind {
                        ScopeKind::Group(g) => {
                            if let Some(idx) = g.active_slot {
                                let id = SlotId {
                                    index: idx as u32,
                                    generation: g.slots[idx].generation,
                                };
                                g.slots[idx].task.ready = true;
                                g.slots[idx].task.woken_at = now;
                                if !g.slots[idx].in_ready_queue && g.ready_queue.push_back(id) {
                                    g.slots[idx].in_ready_queue = true;
                                    self.telemetry.on_ready_enqueued(id.pack() as u64);
                                }
                                g.active_slot = None;
                            }
                        }
                        ScopeKind::Static { task, tasks, .. } => {
                            let idx = *task;
                            tasks[idx].ready = true;
                            tasks[idx].woken_at = now;
                            self.telemetry.on_ready_enqueued(idx as u64);
                        }
                    }
                }
                crate::standard_io::IO_PENDING
            }
            c if c == Op::CoopTurnBudget as i64 => self.coop.turn_budget(),
            c if c == Op::CoopBudgetSync as i64 => {
                if arg < 0 {
                    self.coop.inherited_remaining = None;
                    0
                } else {
                    if self.coop.enabled && arg < self.coop.config.task_budget {
                        let used = (self.coop.config.task_budget - arg).max(0) as u64;
                        self.telemetry.on_coop_checkpoint_gap(used);
                    }
                    self.coop.inherited_remaining = if arg > 0 { Some(arg) } else { None };
                    0
                }
            }
            c if c == Op::CoopSetConfig as i64 => {
                if arg == 1 {
                    self.coop.enabled = false;
                    self.coop.consecutive_polls = 0;
                    self.coop.polls_since_reactor = 0;
                    self.coop.inherited_remaining = None;
                    return 0;
                }
                if buf.len() != 24 {
                    return -1;
                }
                let task_budget = i64::from_le_bytes(buf[0..8].try_into().unwrap());
                let max_consecutive = i64::from_le_bytes(buf[8..16].try_into().unwrap());
                let reactor_cadence = i64::from_le_bytes(buf[16..24].try_into().unwrap());
                let Some(cfg) = crate::services::CoopConfig::validate(
                    task_budget,
                    max_consecutive,
                    reactor_cadence,
                ) else {
                    return -1;
                };
                self.coop.enabled = true;
                self.coop.config = cfg;
                self.coop.consecutive_polls = 0;
                self.coop.polls_since_reactor = 0;
                self.coop.inherited_remaining = None;
                0
            }
            c if c == Op::CoopGetConfig as i64 => match arg {
                0 => {
                    if self.coop.enabled {
                        self.coop.config.task_budget
                    } else {
                        0
                    }
                }
                1 => self.coop.config.max_consecutive_polls,
                2 => self.coop.config.reactor_cadence,
                _ => -1,
            },
            _ => -1,
        }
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
                let reserved_bytes = scope.reserved_bytes();
                self.scope = Some(scope);
                self.telemetry.on_scope_begin(2, reserved_bytes);
                self.record(|| "async.begin".into());
            }
            Op::ScopeTask | Op::ScopeCancel => {
                let now = self.telemetry_now();
                let is_sim = self.is_sim();
                let Some(Scope {
                    kind: ScopeKind::Static { task, tasks, .. },
                }) = self.scope.as_mut()
                else {
                    return -1;
                };
                let Some(idx) = usize::try_from(arg).ok().filter(|&i| i < tasks.len()) else {
                    return -1;
                };
                *task = idx;
                if op == Op::ScopeTask {
                    self.coop.polls_since_reactor = self.coop.polls_since_reactor.saturating_add(1);
                    self.telemetry.on_poll();
                    self.telemetry.on_ready_polled(idx as u64);
                    let woken_at = tasks[idx].woken_at.take();
                    if let (Some(ts), Some(now)) = (woken_at, now) {
                        self.telemetry
                            .on_wake_to_poll(is_sim, now.saturating_sub(ts));
                    }
                } else {
                    let first_cancel = !tasks[idx].cancelled;
                    if first_cancel {
                        tasks[idx].cancelled = true;
                        let was_ready = std::mem::replace(&mut tasks[idx].ready, false);
                        tasks[idx].woken_at = None;
                        self.telemetry.on_cancel_requested(was_ready);
                        self.telemetry.on_ready_cleared(idx as u64);
                    }
                    self.record(|| format!("async.cancel {idx}"));
                    if let Some(tok) = self.current_wait().and_then(Wait::blocking_token) {
                        self.cancel_blocking_job(tok);
                    } else if let Some(id) = self.current_wait().and_then(Wait::abort_handle) {
                        self.close(id);
                    }
                    if self.current_wait().is_some() {
                        self.ack();
                    } else {
                        self.record(|| format!("async.ack {idx}"));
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
                let is_group = matches!(s.kind, ScopeKind::Group(_));
                let has_group = s.has_group();
                let has_runnable = s.has_runnable_work();
                if is_group && has_runnable {
                    // Ready slots remain after hitting `max_consecutive_polls`; service pending
                    // reactor/timers non-blockingly and return immediately without blocking.
                    self.service_reactor_nonblocking();
                    return 0;
                }
                let mut waits = Vec::new();
                s.waits(&mut waits);
                let mut exec_bridges = Vec::new();
                s.collect_exec_bridges(&mut exec_bridges);
                if is_group
                    && arg > 0
                    && let Some(now) = self.now_for_wait()
                {
                    let cap_deadline = now.saturating_add(Duration::from_millis(arg as u64));
                    waits.push(Wait {
                        op: Op::ClockSleep,
                        id: 0,
                        deadline: cap_deadline,
                        pending_socket: None,
                    });
                }
                if waits.is_empty() && exec_bridges.is_empty() {
                    return -1;
                }
                #[cfg(not(target_family = "wasm"))]
                let wake_sinks: Vec<Arc<dyn WakeSink>> = {
                    let mut sinks: Vec<Arc<dyn WakeSink>> =
                        exec_bridges.iter().map(|b| b.wake_sink()).collect();
                    if let Some(sink) = self.blocking_wake_sink() {
                        sinks.push(sink);
                    }
                    sinks
                };
                let mut ready_tokens = Vec::new();
                let result = if has_group {
                    self.wait_for_ready_with_wakes(
                        &waits,
                        Some(&mut ready_tokens),
                        #[cfg(not(target_family = "wasm"))]
                        &wake_sinks,
                    )
                } else {
                    self.wait_for_ready_with_wakes(
                        &waits,
                        None,
                        #[cfg(not(target_family = "wasm"))]
                        &wake_sinks,
                    )
                };
                if result.is_err() {
                    return -1;
                }
                let now = if has_group {
                    self.now_for_wait()
                } else {
                    self.telemetry_now()
                };
                let is_sim = self.is_sim();
                let net = self.net.as_deref();
                let blocking = self.blocking.as_ref();
                if let Some(scope) = self.scope.as_mut() {
                    let woken =
                        scope.mark_ready_after_wait(now, is_sim, net, blocking, &ready_tokens);
                    for _ in 0..woken {
                        self.telemetry.on_wakeup();
                    }
                }
            }
            Op::ScopeEnd => {
                let Some(scope) = self.scope.as_mut() else {
                    return -1;
                };
                match &mut scope.kind {
                    ScopeKind::Static { tasks, pool, .. } => {
                        if tasks.iter().any(|t| t.nested.is_some())
                            || pool.try_reclaim_scope().is_err()
                        {
                            if pool.in_flight_io() > 0 {
                                self.telemetry.on_premature_reclaim_rejected();
                            }
                            return -1;
                        }
                        let Some(Scope {
                            kind:
                                ScopeKind::Static {
                                    mut tasks,
                                    reserved_bytes,
                                    ..
                                },
                        }) = self.scope.take()
                        else {
                            unreachable!();
                        };
                        let mut completed_tasks = 0u64;
                        let mut failed_tasks = 0u64;
                        let mut ready_remaining = 0u64;
                        for t in &tasks {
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
                        let reclaimed_slots = tasks.len() as u64;
                        self.scope = self.scope_parents.pop();
                        if let Some(parent) = &mut self.scope {
                            for task in &mut tasks {
                                parent.active_task_mut().handles.append(&mut task.handles);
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
                    ScopeKind::Group(g) => {
                        if g.running_count > 0
                            || g.cancelling_count > 0
                            || g.reserved_count > 0
                            || g.completed_count > 0
                            || g.producer.wait.is_some()
                            || g.producer.nested.is_some()
                            || g.slots.iter().any(|s| s.task.nested.is_some())
                            || g.exec_bridge.as_ref().is_some_and(|b| b.has_live_jobs())
                            || g.pool.try_reclaim_scope().is_err()
                        {
                            self.telemetry.on_premature_reclaim_rejected();
                            return -1;
                        }
                        let Some(Scope {
                            kind: ScopeKind::Group(mut g),
                        }) = self.scope.take()
                        else {
                            unreachable!();
                        };
                        let (frame_bytes, runtime_bytes) =
                            (g.budget.total_frames_bytes, g.budget.total_runtime_bytes);
                        self.scope = self.scope_parents.pop();
                        if let Some(parent) = &mut self.scope {
                            parent
                                .active_task_mut()
                                .handles
                                .append(&mut g.producer.handles);
                        }
                        self.telemetry
                            .on_group_end_detailed(frame_bytes, runtime_bytes);
                        self.record(|| "async.reclaim".into());
                    }
                }
            }
            _ => return -1,
        }
        0
    }

    fn now_for_wait(&self) -> Option<Duration> {
        if self.is_sim() {
            Some(self.virtual_time)
        } else {
            self.monotonic()
        }
    }

    #[cfg(test)]
    pub(crate) fn mark_current_task_failed(&mut self) {
        if let Some(s) = self.scope.as_mut() {
            s.active_task_mut().failed = true;
        }
    }
}

#[cfg(not(target_family = "wasm"))]
fn wait_on_wake_sinks(wake_sinks: &[Arc<dyn WakeSink>], end: Option<std::time::Instant>) {
    if wake_sinks.len() == 1 {
        wake_sinks[0].wait_until(end);
        return;
    }
    let state = Arc::new((std::sync::Mutex::new(false), std::sync::Condvar::new()));
    let s2 = Arc::clone(&state);
    let trigger: Arc<dyn Fn() + Send + Sync> = Arc::new(move || {
        let mut fired = s2.0.lock().unwrap();
        *fired = true;
        s2.1.notify_one();
    });
    let mut armed = 0usize;
    let mut already_pending = false;
    for sink in wake_sinks {
        if sink.arm(Arc::clone(&trigger)) {
            already_pending = true;
            break;
        }
        armed += 1;
    }
    if !already_pending {
        let mut g = state.0.lock().unwrap();
        while !*g {
            match end {
                None => {
                    g = state.1.wait(g).unwrap();
                }
                Some(deadline) => {
                    let now = std::time::Instant::now();
                    if now >= deadline {
                        break;
                    }
                    // Do not break on `res.timed_out()` alone: on Windows, `Condvar::wait_timeout`
                    // can report a timeout slightly before `Instant::now() >= deadline`.
                    let (next, _) = state
                        .1
                        .wait_timeout(g, deadline.saturating_duration_since(now))
                        .unwrap();
                    g = next;
                }
            }
        }
    }
    for sink in &wake_sinks[..armed] {
        sink.disarm();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::standard_io::{FileTable, IO_PENDING, process, replay};
    use crate::task_pool::{GROUP_ERR_TRANSFER_FAILED, MAX_GROUP_CAPACITY};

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

    #[test]
    fn group_bounded_reuse_capacity_validation_and_telemetry_reconciliation() {
        let mut table = FileTable::simulated();
        table.enable_telemetry(true);
        // Invalid capacities fail cleanly without entering a scope.
        assert_eq!(
            table.input(Op::GroupBegin as i64, &[], 0, 64),
            GROUP_ERR_INVALID_CAPACITY
        );
        assert_eq!(
            table.input(Op::GroupBegin as i64, &[], -5, 64),
            GROUP_ERR_INVALID_CAPACITY
        );
        assert_eq!(
            table.input(
                Op::GroupBegin as i64,
                &[],
                (MAX_GROUP_CAPACITY + 1) as i64,
                64
            ),
            GROUP_ERR_INVALID_CAPACITY
        );

        // Start a group of capacity 2 and run 20 completions through it.
        assert_eq!(table.input(Op::GroupBegin as i64, &[], 2, 128), 0);
        assert_eq!(
            table.input(Op::GroupQuery as i64, &[], GROUP_QUERY_CAPACITY, 0),
            2
        );
        let mut prev_slot0_gen = 0u32;
        for round in 0..10 {
            let p0 = table.input(Op::GroupReserve as i64, &[], 0, 0);
            let p1 = table.input(Op::GroupReserve as i64, &[], 0, 0);
            assert!(p0 > 0 && p1 > 0);
            // Third reservation sees Full while both slots are held.
            assert_eq!(
                table.input(Op::GroupReserve as i64, &[], 0, 0),
                GROUP_ERR_FULL
            );
            assert_eq!(
                table.input(Op::GroupQuery as i64, &[], GROUP_QUERY_RESERVE_STATUS, 0),
                GROUP_ERR_FULL
            );

            let s0 = SlotId::unpack(p0).unwrap();
            if round > 0 {
                assert_ne!(
                    s0.generation, prev_slot0_gen,
                    "reused slot must advance generation"
                );
            }
            prev_slot0_gen = s0.generation;

            assert_eq!(table.input(Op::GroupSpawnReserved as i64, &[], p0, 0), 0);
            assert_eq!(table.input(Op::GroupSpawnReserved as i64, &[], p1, 0), 0);

            // Pop ready in FIFO order and complete both.
            assert_eq!(table.input(Op::GroupPopReady as i64, &[], 0, 0), p0);
            assert_eq!(table.input(Op::GroupCompleteOk as i64, &[], p0, 0), 0);
            assert_eq!(table.input(Op::GroupPopReady as i64, &[], 0, 0), p1);
            assert_eq!(table.input(Op::GroupCompleteOk as i64, &[], p1, 0), 0);
            assert_eq!(table.input(Op::GroupPopReady as i64, &[], 0, 0), 0);

            // While completions are undrained, reserve status reports DrainRequired (no deadlock!).
            assert_eq!(
                table.input(Op::GroupQuery as i64, &[], GROUP_QUERY_RESERVE_STATUS, 0),
                GROUP_ERR_DRAIN_REQUIRED
            );
            // ScopeEnd refuses premature reclaim while completions are undrained.
            assert_eq!(table.input(Op::ScopeEnd as i64, &[], 0, 0), -1);

            // Consume completions in FIFO order and reclaim slots.
            assert_eq!(table.input(Op::GroupPopNext as i64, &[], 0, 0), p0);
            assert_eq!(table.input(Op::GroupReclaimSlot as i64, &[], p0, 0), 0);
            assert_eq!(table.input(Op::GroupPopNext as i64, &[], 0, 0), p1);
            assert_eq!(table.input(Op::GroupReclaimSlot as i64, &[], p1, 0), 0);
            assert_eq!(table.input(Op::GroupPopNext as i64, &[], 0, 0), 0);

            // Stale SlotId from completed generation is rejected.
            assert_eq!(
                table.input(Op::GroupSelectSlot as i64, &[], p0, 0),
                GROUP_ERR_STALE
            );
        }
        assert_eq!(table.input(Op::GroupClose as i64, &[], 0, 0), 1);
        assert_eq!(
            table.input(Op::GroupReserve as i64, &[], 0, 0),
            GROUP_ERR_CLOSED
        );
        assert_eq!(table.input(Op::ScopeEnd as i64, &[], 0, 0), 0);

        let snap = table.telemetry_snapshot();
        assert!(snap.is_reconciled());
        assert_eq!(snap.tasks_admitted, 20);
        assert_eq!(snap.tasks_completed, 20);
        assert_eq!(snap.tasks_failed, 0);
        assert_eq!(snap.tasks_cancelled, 0);
        assert_eq!(snap.live_tasks, 0);
        assert_eq!(snap.peak_tasks, 2);
        assert_eq!(snap.slots_reclaimed, 20);
        assert!(snap.stale_wakes_rejected >= 10);
        assert!(snap.premature_reclaim_rejections >= 10);
    }

    #[test]
    fn group_first_causal_error_cancels_siblings_and_releases_handles_once() {
        let mut table = FileTable::simulated();
        table.enable_telemetry(true);
        assert_eq!(table.input(Op::GroupBegin as i64, &[], 3, 64), 0);

        // Open a virtual TCP listener and connect a stream owned by producer pool 0x1000,
        // then transfer the connected stream to slot 1.
        let listener = table.input(Op::NetListen as i64, b"127.0.0.1:8080", 0, 0x0800);
        assert!(listener > 0);
        let client = table.input(Op::NetConnect as i64, b"127.0.0.1:8080", 100, 0x0800);
        assert!(client > 0);
        let sock = table.input(Op::NetAccept as i64, &[], listener, 0x1000);
        assert!(sock > 0);

        let p0 = table.input(Op::GroupReserve as i64, &[], 0, 0);
        let p1 = table.input(Op::GroupReserve as i64, &[], 0, 0);
        let p2 = table.input(Op::GroupReserve as i64, &[], 0, 0);
        assert!(p0 > 0 && p1 > 0 && p2 > 0);

        // Transfer `sock` to reserved slot p1 (new owner = 0x2000).
        assert_eq!(
            table.input(Op::GroupReownHandle as i64, &sock.to_le_bytes(), p1, 0x2000),
            0
        );
        // Releasing producer pool 0x1000 MUST NOT close `sock` because p1 owns it now!
        table.release(0x1000, 64);
        assert!(table.active() >= 4); // scope + listener + client + sock

        // Spawn p0 and p1; leave p2 reserved (will be released on fail-fast).
        assert_eq!(table.input(Op::GroupSpawnReserved as i64, &[], p0, 0), 0);
        assert_eq!(table.input(Op::GroupSpawnReserved as i64, &[], p1, 0), 0);

        // Suspend p1 on a timer so it has in-flight I/O when p0 fails.
        assert_eq!(table.input(Op::GroupPopReady as i64, &[], 0, 0), p0);
        assert_eq!(table.input(Op::GroupPopReady as i64, &[], 0, 0), p1);
        assert_eq!(table.input(Op::ClockSleep as i64, &[], 50, 0), IO_PENDING);

        // Now p0 completes with Err -> records first causal error, marks group Failed,
        // releases reserved p2, and schedules p1 for cancellation.
        assert_eq!(table.input(Op::GroupCompleteErr as i64, &[], p0, 0), 0);
        assert_eq!(
            table.input(Op::GroupReserve as i64, &[], 0, 0),
            GROUP_ERR_FAILED
        );

        // Drive cancel loop: p1 is popped, its timer is acked, and its owned `sock` is closed!
        assert_eq!(table.input(Op::GroupPopCancel as i64, &[], 0, 0), p1);
        assert_eq!(table.input(Op::GroupCancelAck as i64, &[], p1, 0), 0);
        assert_eq!(table.input(Op::GroupPopCancel as i64, &[], 0, 0), 0);

        // First causal error is preserved until consumed and reclaimed.
        assert_eq!(
            table.input(Op::GroupPopNext as i64, &[], 0, 0),
            GROUP_ERR_FAILED
        );
        assert_eq!(table.input(Op::GroupTakeErrorSlot as i64, &[], 0, 0), p0);
        assert_eq!(table.input(Op::GroupTakeErrorSlot as i64, &[], 0, 0), 0);
        assert_eq!(table.input(Op::GroupReclaimSlot as i64, &[], p0, 0), 0);
        assert_eq!(table.input(Op::ScopeEnd as i64, &[], 0, 0), 0);
        // Clean up test listener + client owned by 0x0800.
        table.release(0x0800, 64);

        // Zero leaked handles or scopes!
        assert_eq!(table.active(), 0);
        let snap = table.telemetry_snapshot();
        assert!(snap.is_reconciled());
        assert_eq!(snap.tasks_admitted, 2);
        assert_eq!(snap.tasks_failed, 1);
        assert_eq!(snap.tasks_cancelled, 1);
        assert_eq!(snap.live_tasks, 0);
        assert_eq!(snap.cancellations_requested, 1);
        assert_eq!(snap.cancellations_acked, 1);
        assert_eq!(snap.handles_acquired, 3);
        assert_eq!(snap.handles_released, 3);
        assert_eq!(snap.handles_live, 0);
    }

    #[test]
    fn group_slot_reuse_rejects_stale_ready_entries_without_affecting_replacement() {
        let mut table = FileTable::simulated();
        table.enable_telemetry(true);
        assert_eq!(table.input(Op::GroupBegin as i64, &[], 1, 64), 0);

        // Spawn generation 1, cancel it while ready (leaving a stale entry in ready_queue).
        let gen1 = table.input(Op::GroupReserve as i64, &[], 0, 0);
        assert_eq!(table.input(Op::GroupSpawnReserved as i64, &[], gen1, 0), 0);
        assert_eq!(table.input(Op::GroupCancelAll as i64, &[], 0, 0), 0);
        assert_eq!(table.input(Op::GroupPopCancel as i64, &[], 0, 0), gen1);
        assert_eq!(table.input(Op::GroupCancelAck as i64, &[], gen1, 0), 0);
        // Any late operation referencing gen1 is rejected as stale.
        assert_eq!(
            table.input(Op::GroupCompleteOk as i64, &[], gen1, 0),
            GROUP_ERR_STALE
        );
        assert_eq!(table.input(Op::ScopeEnd as i64, &[], 0, 0), 0);

        let snap = table.telemetry_snapshot();
        assert!(snap.is_reconciled());
        assert_eq!(snap.tasks_admitted, 1);
        assert_eq!(snap.tasks_cancelled, 1);
        assert!(snap.stale_wakes_rejected >= 1);
    }

    #[test]
    fn group_budget_separates_budget_exceeded_from_full_and_rejects_pinned_handles() {
        let mut table = FileTable::simulated();
        table.enable_telemetry(true);

        let slot_rt = runtime_slot_bookkeeping_bytes();
        let shared = shared_group_bookkeeping_bytes();
        let frame_bytes = 128u64;
        let per_slot = frame_bytes + slot_rt;

        // 1 byte short of fitting even 1 slot must fail GroupBegin with GROUP_ERR_BUDGET_EXCEEDED.
        let too_small = (shared + per_slot - 1) as i64;
        assert_eq!(
            table.input(
                Op::GroupBegin as i64,
                &too_small.to_le_bytes(),
                4,
                frame_bytes as usize
            ),
            GROUP_ERR_BUDGET_EXCEEDED
        );

        // Exact fit for 2 live slots inside a 4-slot group.
        let budget_for_2 = (shared + 2 * per_slot) as i64;
        assert_eq!(
            table.input(
                Op::GroupBegin as i64,
                &budget_for_2.to_le_bytes(),
                4,
                frame_bytes as usize
            ),
            0
        );
        assert_eq!(
            table.input(Op::GroupQuery as i64, &[], GROUP_QUERY_FRAME_BYTES, 0),
            frame_bytes as i64
        );
        assert_eq!(
            table.input(Op::GroupQuery as i64, &[], GROUP_QUERY_SLOT_BYTES, 0),
            per_slot as i64
        );
        assert_eq!(
            table.input(Op::GroupQuery as i64, &[], GROUP_QUERY_SHARED_BYTES, 0),
            shared as i64
        );
        assert_eq!(
            table.input(Op::GroupQuery as i64, &[], GROUP_QUERY_BUDGET_BYTES, 0),
            budget_for_2
        );
        assert_eq!(
            table.input(Op::GroupQuery as i64, &[], GROUP_QUERY_RESERVED_BYTES, 0),
            shared as i64
        );

        // Reserve 2 slots: succeeds, live reserved bytes == budget_for_2.
        let p0 = table.input(Op::GroupReserve as i64, &[], 0, 0);
        let p1 = table.input(Op::GroupReserve as i64, &[], 0, 0);
        assert!(p0 > 0 && p1 > 0);
        assert_eq!(
            table.input(Op::GroupQuery as i64, &[], GROUP_QUERY_RESERVED_BYTES, 0),
            budget_for_2
        );

        // 3rd reserve has 2 free slots left, so it MUST return GROUP_ERR_BUDGET_EXCEEDED (not Full)!
        assert_eq!(
            table.input(Op::GroupReserve as i64, &[], 0, 0),
            GROUP_ERR_BUDGET_EXCEEDED
        );
        assert_eq!(
            table.input(Op::GroupQuery as i64, &[], GROUP_QUERY_RESERVE_STATUS, 0),
            GROUP_ERR_BUDGET_EXCEEDED
        );

        // Attempting to transfer a scheduler-pinned listener or UDP socket fails with TRANSFER_FAILED.
        let listener = table.input(Op::NetListen as i64, b"127.0.0.1:9090", 0, 0x3000);
        let udp = table.input(Op::NetUdpBind as i64, b"127.0.0.1:0", 0, 0x3000);
        assert!(listener > 0 && udp > 0);
        assert_eq!(
            table.input(
                Op::GroupReownHandle as i64,
                &listener.to_le_bytes(),
                p0,
                0x4000
            ),
            GROUP_ERR_TRANSFER_FAILED
        );
        assert_eq!(
            table.input(Op::GroupReownHandle as i64, &udp.to_le_bytes(), p0, 0x4000),
            GROUP_ERR_TRANSFER_FAILED
        );
        // Invalid handle id also fails cleanly.
        assert_eq!(
            table.input(
                Op::GroupReownHandle as i64,
                &999999i64.to_le_bytes(),
                p0,
                0x4000
            ),
            GROUP_ERR_TRANSFER_FAILED
        );

        // Release p1 -> frees its byte budget so a new slot can be reserved immediately.
        assert_eq!(table.input(Op::GroupReleasePermit as i64, &[], p1, 0), 0);
        assert_eq!(
            table.input(Op::GroupQuery as i64, &[], GROUP_QUERY_RESERVED_BYTES, 0),
            (shared + per_slot) as i64
        );
        let p2 = table.input(Op::GroupReserve as i64, &[], 0, 0);
        assert!(p2 > 0);
        assert_eq!(table.input(Op::GroupReleasePermit as i64, &[], p0, 0), 0);
        assert_eq!(table.input(Op::GroupReleasePermit as i64, &[], p2, 0), 0);
        assert_eq!(table.input(Op::ScopeEnd as i64, &[], 0, 0), 0);
        table.release(0x3000, 64);

        let snap = table.telemetry_snapshot();
        assert!(snap.is_reconciled());
        assert_eq!(snap.reserved_bytes_live, 0);
        assert_eq!(snap.reserved_frame_bytes_live, 0);
        assert_eq!(snap.reserved_runtime_bytes_live, 0);
        assert!(snap.reserved_frame_bytes_peak >= 4 * frame_bytes);
        assert!(snap.reserved_runtime_bytes_peak >= shared + 4 * slot_rt);
        assert!(snap.budget_rejections >= 2);
        assert_eq!(snap.transfer_failures, 3);
        assert_eq!(snap.handles_live, 0);
    }

    #[test]
    fn coop_config_validation_and_fifo_fairness_bounds() {
        let mut table = FileTable::simulated();
        table.enable_telemetry(true);

        // Default config is active.
        assert_eq!(
            table.input(Op::CoopGetConfig as i64, &[], 0, 0),
            crate::services::DEFAULT_COOP_BUDGET
        );
        assert_eq!(
            table.input(Op::CoopTurnBudget as i64, &[], 0, 0),
            crate::services::DEFAULT_COOP_BUDGET
        );

        // Zero / negative / oversized config values are rejected without mutating active config.
        let encode = |b: i64, c: i64, r: i64| {
            let mut out = [0u8; 24];
            out[0..8].copy_from_slice(&b.to_le_bytes());
            out[8..16].copy_from_slice(&c.to_le_bytes());
            out[16..24].copy_from_slice(&r.to_le_bytes());
            out
        };
        assert_eq!(
            table.input(Op::CoopSetConfig as i64, &encode(0, 64, 64), 0, 0),
            -1
        );
        assert_eq!(
            table.input(Op::CoopSetConfig as i64, &encode(-1, 64, 64), 0, 0),
            -1
        );
        assert_eq!(
            table.input(
                Op::CoopSetConfig as i64,
                &encode(crate::services::MAX_COOP_BUDGET + 1, 64, 64),
                0,
                0
            ),
            -1
        );
        assert_eq!(
            table.input(Op::CoopSetConfig as i64, &encode(16, 0, 64), 0, 0),
            -1
        );
        assert_eq!(
            table.input(Op::CoopSetConfig as i64, &encode(16, 64, 0), 0, 0),
            -1
        );
        assert_eq!(table.input(Op::CoopSetConfig as i64, &[0u8; 8], 0, 0), -1);
        assert_eq!(
            table.input(Op::CoopGetConfig as i64, &[], 0, 0),
            crate::services::DEFAULT_COOP_BUDGET
        );

        // Explicitly disable budgets via mode=1.
        assert_eq!(
            table.input(Op::CoopSetConfig as i64, &encode(16, 4, 2), 1, 0),
            0
        );
        assert_eq!(table.input(Op::CoopGetConfig as i64, &[], 0, 0), 0);
        assert_eq!(table.input(Op::CoopTurnBudget as i64, &[], 0, 0), 0);

        // Re-enable with small budget=8, max_consecutive_polls=2, reactor_cadence=2.
        assert_eq!(
            table.input(Op::CoopSetConfig as i64, &encode(8, 2, 2), 0, 0),
            0
        );
        assert_eq!(table.input(Op::CoopGetConfig as i64, &[], 0, 0), 8);
        assert_eq!(table.input(Op::CoopGetConfig as i64, &[], 1, 0), 2);
        assert_eq!(table.input(Op::CoopGetConfig as i64, &[], 2, 0), 2);

        // Spawn 4 runnable slots in a group and verify FIFO tail requeue + max_consecutive_polls=2.
        assert_eq!(table.input(Op::GroupBegin as i64, &[], 4, 4), 0);
        let mut slots = Vec::new();
        for _ in 0..4 {
            let p = table.input(Op::GroupReserve as i64, &[], 0, 0);
            assert!(p > 0);
            assert_eq!(table.input(Op::GroupSpawnReserved as i64, &[], p, 0), 0);
            slots.push(p);
        }

        // First drain batch caps at max_consecutive_polls=2: pops slots[0], slots[1], then returns 0.
        assert_eq!(table.input(Op::GroupPopReady as i64, &[], 0, 0), slots[0]);
        assert_eq!(
            table.input(Op::CoopYield as i64, &[], -1, 0),
            crate::standard_io::IO_PENDING
        );
        assert_eq!(table.input(Op::GroupPopReady as i64, &[], 0, 0), slots[1]);
        assert_eq!(
            table.input(Op::CoopYield as i64, &[], 0, 0),
            crate::standard_io::IO_PENDING
        );
        assert_eq!(table.input(Op::GroupPopReady as i64, &[], 0, 0), 0);

        // ScopeWait with runnable slots remaining services reactor non-blockingly and returns 0.
        assert_eq!(table.input(Op::ScopeWait as i64, &[], 0, 0), 0);

        // Next batch pops slots[2], slots[3] (strict FIFO before requeued slots[0], slots[1]).
        assert_eq!(table.input(Op::GroupPopReady as i64, &[], 0, 0), slots[2]);
        assert_eq!(table.input(Op::GroupCompleteOk as i64, &[], slots[2], 0), 0);
        assert_eq!(table.input(Op::GroupPopReady as i64, &[], 0, 0), slots[3]);
        assert_eq!(table.input(Op::GroupCompleteOk as i64, &[], slots[3], 0), 0);
        assert_eq!(table.input(Op::GroupPopReady as i64, &[], 0, 0), 0);

        // Next batch pops requeued slots[0], slots[1] in FIFO order, acks their yields, and completes them.
        assert_eq!(table.input(Op::GroupPopReady as i64, &[], 0, 0), slots[0]);
        assert_eq!(table.input(Op::CoopYield as i64, &[], -1, 0), 0);
        assert_eq!(table.input(Op::GroupCompleteOk as i64, &[], slots[0], 0), 0);
        assert_eq!(table.input(Op::GroupPopReady as i64, &[], 0, 0), slots[1]);
        assert_eq!(table.input(Op::CoopYield as i64, &[], 0, 0), 0);
        assert_eq!(table.input(Op::GroupCompleteOk as i64, &[], slots[1], 0), 0);
        assert_eq!(table.input(Op::GroupPopReady as i64, &[], 0, 0), 0);

        for _ in 0..4 {
            let done = table.input(Op::GroupPopNext as i64, &[], 0, 0);
            assert!(done > 0);
            assert_eq!(table.input(Op::GroupReclaimSlot as i64, &[], done, 0), 0);
        }
        assert_eq!(table.input(Op::ScopeEnd as i64, &[], 0, 0), 0);

        let snap = table.telemetry_snapshot();
        assert!(snap.is_reconciled());
        assert_eq!(snap.coop_budget_yields, 1);
        assert_eq!(snap.coop_explicit_yields, 1);
        assert!(snap.coop_reactor_services >= 1);
        assert_eq!(snap.coop_max_checkpoint_gap, 8);
        assert!(snap.coop_ready_turns_max <= 3);
    }

    #[cfg(not(target_family = "wasm"))]
    #[test]
    fn blocking_dns_isolation_numeric_fast_path_and_cancel_late_discard() {
        use std::net::{IpAddr, Ipv4Addr, SocketAddr};
        use std::sync::{Arc, Condvar, Mutex};

        let mut s = Services::default();
        s.enable_telemetry(true);

        // 1. Numeric IP literal resolves synchronously without touching BlockingPool (0 threads).
        assert_eq!(s.net_input(Op::NetTimeout, &[], 1_000, 0), 0);
        assert_eq!(s.net_input(Op::NetResolveHost, b"127.0.0.1", 8080, 0), 0);
        let mut out = [0u8; 64];
        assert_eq!(s.net_output(Op::NetResolve, &mut out, 0), 24);
        assert!(s.blocking.is_none());

        // 2. Install a barrier-held DNS hook on the blocking pool (W=1, Q=2).
        let gate = Arc::new((Mutex::new((false, false)), Condvar::new()));
        let g_hook = Arc::clone(&gate);
        {
            let mut cfg_bytes = [0u8; 32];
            cfg_bytes[0..8].copy_from_slice(&1i64.to_le_bytes());
            cfg_bytes[8..16].copy_from_slice(&2i64.to_le_bytes());
            cfg_bytes[16..24].copy_from_slice(&(1024 * 1024i64).to_le_bytes());
            cfg_bytes[24..32].copy_from_slice(&5_000i64.to_le_bytes());
            assert_eq!(
                s.blocking_operation(Op::BlockingSetConfig as i64, &cfg_bytes, 0),
                0
            );
            s.blocking_pool()
                .set_dns_hook(Some(Arc::new(move |_host, port| {
                    let mut st = g_hook.0.lock().unwrap();
                    st.0 = true; // entered
                    g_hook.1.notify_all();
                    while !st.1 {
                        st = g_hook.1.wait(st).unwrap();
                    }
                    Ok(vec![SocketAddr::new(
                        IpAddr::V4(Ipv4Addr::new(10, 20, 30, 40)),
                        port,
                    )])
                })));
        }

        // 3. Static 2-task scope: task 0 starts blocked DNS; task 1 runs a 1ms timer while DNS is held!
        assert_eq!(s.schedule(Op::ScopeBegin, 2), 0);
        assert_eq!(s.schedule(Op::ScopeTask, 0), 0);
        assert_eq!(s.net_input(Op::NetTimeout, &[], 5_000, 0), 0);
        assert_eq!(
            s.net_input(Op::NetResolveHost, b"slow.example.test", 443, 0),
            0
        );
        assert_eq!(s.net_output(Op::NetResolve, &mut out, 0), IO_PENDING);

        // Wait until the blocking worker has entered the DNS hook.
        {
            let mut st = gate.0.lock().unwrap();
            while !st.0 {
                st = gate.1.wait(st).unwrap();
            }
        }

        // Task 1 sleeps 1ms and completes while task 0's DNS worker is STILL held at the barrier!
        assert_eq!(s.schedule(Op::ScopeTask, 1), 0);
        assert_eq!(s.sleep_for(Op::ClockSleep, 1, 0), IO_PENDING);
        assert_eq!(s.schedule(Op::ScopeWait, 0), 0);
        assert_eq!(s.schedule(Op::ScopeTask, 1), 0);
        assert_eq!(s.sleep_for(Op::ClockSleep, 1, 0), 0);

        // Task 0 is still pending! Now cancel task 0 while its worker is blocked.
        assert_eq!(s.schedule(Op::ScopeTask, 0), 0);
        assert_eq!(s.net_output(Op::NetResolve, &mut out, 0), IO_PENDING);
        assert_eq!(s.schedule(Op::ScopeCancel, 0), 0);
        assert_eq!(s.schedule(Op::ScopeEnd, 0), 0);

        // Release the DNS gate after cancellation and wait for the detached worker to discard late result.
        {
            let mut st = gate.0.lock().unwrap();
            st.1 = true;
            gate.1.notify_all();
        }
        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        while s.blocking.as_ref().unwrap().late_discards() == 0
            && std::time::Instant::now() < deadline
        {
            std::thread::sleep(Duration::from_millis(2));
        }
        assert_eq!(s.blocking.as_ref().unwrap().late_discards(), 1);
        assert_eq!(s.blocking.as_ref().unwrap().outstanding_bytes(), 0);

        // Clean shutdown reports 0 detached workers.
        assert_eq!(
            s.blocking_operation(Op::BlockingShutdown as i64, &[], 2_000),
            0
        );
        let snap = s.telemetry_snapshot();
        assert_eq!(snap.blocking_submitted, 1);
        assert_eq!(snap.blocking_cancelled_running, 1);
        assert_eq!(snap.blocking_late_discards, 1);
        assert_eq!(snap.blocking_workers_peak, 1);
        assert_eq!(snap.blocking_outstanding_bytes_live, 0);
    }
}
