use crate::pools::PoolFull;

/// Opt-in counters for a fixed-capacity `TaskPool` (disabled by default).
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct TaskPoolTelemetry {
    pub slots_admitted: u64,
    pub slots_reclaimed: u64,
    pub live_slots: u64,
    pub peak_slots: u64,
    pub admission_stalls: u64,
    pub budget_rejections: u64,
    pub reserved_bytes_live: u64,
    pub reserved_bytes_peak: u64,
    pub outstanding_io_current: u64,
    pub outstanding_io_peak: u64,
    pub io_acks: u64,
    pub premature_reclaim_rejections: u64,
    pub stale_wakes_rejected: u64,
}

/// Reason a bounded slot + budget reservation was refused without mutating pool state.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReserveError {
    /// All slot indices are currently occupied (temporarily full group).
    Full,
    /// Slot capacity remains available, but admitting another slot would exceed the byte budget.
    BudgetExceeded,
    /// Capacity, frame size, or total budget calculation overflowed.
    Overflow,
}

/// Exact overflow-checked budget specification for a homogeneous dynamic `TaskGroup`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TaskGroupBudgetSpec {
    pub capacity: usize,
    pub frame_bytes_per_slot: u64,
    pub runtime_slot_bytes: u64,
    pub per_slot_bytes: u64,
    pub shared_group_bytes: u64,
    pub total_frames_bytes: u64,
    pub total_runtime_bytes: u64,
    pub total_max_bytes: u64,
    pub budget_limit_bytes: u64,
}

impl TaskGroupBudgetSpec {
    /// Validates and computes exact group memory accounting with overflow checks before every
    /// multiplication or alignment. Distinguishes `ReserveError::Overflow` from
    /// `ReserveError::BudgetExceeded`.
    pub fn compute(
        capacity: usize,
        frame_bytes: usize,
        runtime_slot_bytes: u64,
        shared_group_bytes: u64,
        explicit_budget: Option<u64>,
    ) -> Result<Self, ReserveError> {
        if capacity == 0 || capacity > MAX_GROUP_CAPACITY {
            return Err(ReserveError::Overflow);
        }
        let raw_frame = u64::try_from(frame_bytes).map_err(|_| ReserveError::Overflow)?;
        if raw_frame == 0 {
            return Err(ReserveError::Overflow);
        }
        let rem = raw_frame % 8;
        let frame_bytes_per_slot = if rem == 0 {
            raw_frame
        } else {
            raw_frame
                .checked_add(8 - rem)
                .ok_or(ReserveError::Overflow)?
        };
        let per_slot_bytes = frame_bytes_per_slot
            .checked_add(runtime_slot_bytes)
            .ok_or(ReserveError::Overflow)?;
        let cap_u64 = capacity as u64;
        let total_frames_bytes = cap_u64
            .checked_mul(frame_bytes_per_slot)
            .ok_or(ReserveError::Overflow)?;
        let runtime_slots_bytes = cap_u64
            .checked_mul(runtime_slot_bytes)
            .ok_or(ReserveError::Overflow)?;
        let total_runtime_bytes = shared_group_bytes
            .checked_add(runtime_slots_bytes)
            .ok_or(ReserveError::Overflow)?;
        let total_max_bytes = total_frames_bytes
            .checked_add(total_runtime_bytes)
            .ok_or(ReserveError::Overflow)?;
        if i64::try_from(total_max_bytes).is_err() {
            return Err(ReserveError::Overflow);
        }
        let min_one_slot = shared_group_bytes
            .checked_add(per_slot_bytes)
            .ok_or(ReserveError::Overflow)?;
        let budget_limit_bytes = match explicit_budget {
            Some(limit) => {
                if i64::try_from(limit).is_err() {
                    return Err(ReserveError::Overflow);
                }
                if limit < min_one_slot {
                    return Err(ReserveError::BudgetExceeded);
                }
                limit
            }
            None => total_max_bytes,
        };
        Ok(Self {
            capacity,
            frame_bytes_per_slot,
            runtime_slot_bytes,
            per_slot_bytes,
            shared_group_bytes,
            total_frames_bytes,
            total_runtime_bytes,
            total_max_bytes,
            budget_limit_bytes,
        })
    }
}

/// Platform-enforced upper bound on a single homogeneous dynamic task group's capacity.
pub const MAX_GROUP_CAPACITY: usize = 65_536;

/// Packed status/error codes returned by dynamic task-group runtime operations.
/// Valid packed `SlotId`s are strictly positive (`> 0`); `0` means empty/none.
pub const GROUP_ERR_INVALID_CAPACITY: i64 = -1;
pub const GROUP_ERR_FULL: i64 = -2;
pub const GROUP_ERR_DRAIN_REQUIRED: i64 = -3;
pub const GROUP_ERR_CLOSED: i64 = -4;
pub const GROUP_ERR_FAILED: i64 = -5;
pub const GROUP_ERR_CANCELLED: i64 = -6;
pub const GROUP_ERR_STALE: i64 = -7;
pub const GROUP_ERR_EMPTY: i64 = -8;
pub const GROUP_ERR_PREMATURE_RECLAIM: i64 = -9;
pub const GROUP_ERR_BUDGET_EXCEEDED: i64 = -10;
pub const GROUP_ERR_TRANSFER_FAILED: i64 = -11;

/// Query selectors for `Op::GroupQuery`.
pub const GROUP_QUERY_CAPACITY: i64 = 0;
pub const GROUP_QUERY_LIVE: i64 = 1;
pub const GROUP_QUERY_COMPLETED: i64 = 2;
pub const GROUP_QUERY_IS_CLOSED: i64 = 3;
pub const GROUP_QUERY_IS_FAILED: i64 = 4;
pub const GROUP_QUERY_IS_CANCELLED: i64 = 5;
pub const GROUP_QUERY_RESERVE_STATUS: i64 = 6;
pub const GROUP_QUERY_HAS_ERROR: i64 = 7;
pub const GROUP_QUERY_FRAME_BYTES: i64 = 8;
pub const GROUP_QUERY_SLOT_BYTES: i64 = 9;
pub const GROUP_QUERY_SHARED_BYTES: i64 = 10;
pub const GROUP_QUERY_RESERVED_BYTES: i64 = 11;
pub const GROUP_QUERY_BUDGET_BYTES: i64 = 12;

/// Generation-checked slot identifier for dynamic task groups.
///
/// Packed into a strictly positive `i64`:
/// - bits 0..24: `index` (`0 .. MAX_GROUP_CAPACITY`)
/// - bits 24..62: `generation` (`1 ..= 0x3F_FFFF_FFFF`, never 0 so packed id > 0)
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct SlotId {
    pub index: u32,
    pub generation: u32,
}

impl SlotId {
    pub const INDEX_MASK: u64 = 0x00FF_FFFF;
    pub const GEN_SHIFT: u32 = 24;
    pub const MAX_GEN: u32 = 0x7FFF_FFFF;

    #[inline]
    pub fn new(index: u32, generation: u32) -> Option<Self> {
        if (index as usize) < MAX_GROUP_CAPACITY && generation > 0 && generation <= Self::MAX_GEN {
            Some(Self { index, generation })
        } else {
            None
        }
    }

    #[inline]
    pub fn pack(self) -> i64 {
        debug_assert!(self.generation > 0 && self.generation <= Self::MAX_GEN);
        debug_assert!((self.index as usize) < MAX_GROUP_CAPACITY);
        (((self.generation as u64) << Self::GEN_SHIFT) | (self.index as u64)) as i64
    }

    #[inline]
    pub fn unpack(raw: i64) -> Option<Self> {
        if raw <= 0 {
            return None;
        }
        let bits = raw as u64;
        let index = (bits & Self::INDEX_MASK) as u32;
        let gen_u64 = bits >> Self::GEN_SHIFT;
        if gen_u64 == 0 || gen_u64 > Self::MAX_GEN as u64 {
            return None;
        }
        Self::new(index, gen_u64 as u32)
    }

    #[inline]
    pub fn next_generation(generation: u32) -> u32 {
        if generation >= Self::MAX_GEN {
            1
        } else {
            generation + 1
        }
    }
}

/// Finite lifecycle state of a single slot in a bounded dynamic task group.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SlotState {
    /// Available in the free queue.
    Free,
    /// Permit issued by `try_reserve`; caller must call `spawn_reserved` or `release_permit`.
    Reserved,
    /// Admitted child coroutine executing or waiting on I/O.
    Running,
    /// Cancellation requested; waiting for I/O acknowledgement and child cleanup before reclaim.
    Cancelling,
    /// Completed `Ok`; sitting in the bounded completion queue until consumed or discarded.
    CompletedOk,
    /// Completed `Err`; holding the first causal error until consumed or discarded.
    CompletedErr,
}

/// Fixed-capacity circular FIFO queue allocated once with `try_reserve_exact`.
#[derive(Debug)]
pub struct RingBuf<T> {
    buf: Vec<Option<T>>,
    head: usize,
    len: usize,
}

impl<T> RingBuf<T> {
    pub fn try_with_capacity(capacity: usize) -> Option<Self> {
        let mut buf = Vec::new();
        buf.try_reserve_exact(capacity).ok()?;
        for _ in 0..capacity {
            buf.push(None);
        }
        Some(Self {
            buf,
            head: 0,
            len: 0,
        })
    }

    #[inline]
    pub fn capacity(&self) -> usize {
        self.buf.len()
    }

    #[inline]
    pub fn len(&self) -> usize {
        self.len
    }

    #[inline]
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    #[inline]
    pub fn push_back(&mut self, item: T) -> bool {
        let cap = self.buf.len();
        if cap == 0 || self.len >= cap {
            return false;
        }
        let tail = (self.head + self.len) % cap;
        self.buf[tail] = Some(item);
        self.len += 1;
        true
    }

    #[inline]
    pub fn pop_front(&mut self) -> Option<T> {
        if self.len == 0 {
            return None;
        }
        let cap = self.buf.len();
        let item = self.buf[self.head].take();
        self.head = (self.head + 1) % cap;
        self.len -= 1;
        item
    }

    pub fn clear(&mut self) {
        while self.pop_front().is_some() {}
        self.head = 0;
    }
}

/// Fixed-capacity `TaskPool` backing structured `async scope` coroutine frames (zero `malloc`).
#[derive(Debug)]
pub struct TaskPool {
    capacity_slots: usize,
    active_slots: usize,
    in_flight_io: usize,
    slot_bytes: u64,
    budget_bytes: Option<u64>,
    reserved_bytes_live: u64,
    telemetry: Option<TaskPoolTelemetry>,
}

impl TaskPool {
    pub fn fixed(capacity_slots: usize) -> Self {
        Self {
            capacity_slots,
            active_slots: 0,
            in_flight_io: 0,
            slot_bytes: 0,
            budget_bytes: None,
            reserved_bytes_live: 0,
            telemetry: None,
        }
    }

    /// Creates a `TaskPool` enforcing both fixed slot capacity and an optional byte budget.
    pub fn with_budget(capacity_slots: usize, slot_bytes: u64, budget_bytes: Option<u64>) -> Self {
        Self {
            capacity_slots,
            active_slots: 0,
            in_flight_io: 0,
            slot_bytes,
            budget_bytes,
            reserved_bytes_live: 0,
            telemetry: None,
        }
    }

    /// Creates a `TaskPool` with opt-in telemetry enabled and an explicit per-slot byte budget.
    pub fn with_telemetry(capacity_slots: usize, slot_bytes: usize) -> Self {
        Self {
            capacity_slots,
            active_slots: 0,
            in_flight_io: 0,
            slot_bytes: slot_bytes as u64,
            budget_bytes: None,
            reserved_bytes_live: 0,
            telemetry: Some(TaskPoolTelemetry::default()),
        }
    }

    pub fn enable_telemetry(&mut self, slot_bytes: usize) {
        self.slot_bytes = slot_bytes as u64;
        self.reserved_bytes_live = (self.active_slots as u64).saturating_mul(self.slot_bytes);
        if self.telemetry.is_none() {
            let live_slots = self.active_slots as u64;
            let live_bytes = self.reserved_bytes_live;
            let live_io = self.in_flight_io as u64;
            self.telemetry = Some(TaskPoolTelemetry {
                slots_admitted: live_slots,
                live_slots,
                peak_slots: live_slots,
                reserved_bytes_live: live_bytes,
                reserved_bytes_peak: live_bytes,
                outstanding_io_current: live_io,
                outstanding_io_peak: live_io,
                ..TaskPoolTelemetry::default()
            });
        }
    }

    pub fn telemetry(&self) -> Option<TaskPoolTelemetry> {
        self.telemetry
    }

    pub fn capacity(&self) -> usize {
        self.capacity_slots
    }

    pub fn active_slots(&self) -> usize {
        self.active_slots
    }

    pub fn in_flight_io(&self) -> usize {
        self.in_flight_io
    }

    pub fn remaining(&self) -> usize {
        self.capacity_slots.saturating_sub(self.active_slots)
    }

    pub fn reserved_bytes_live(&self) -> u64 {
        self.reserved_bytes_live
    }

    pub fn budget_bytes(&self) -> Option<u64> {
        self.budget_bytes
    }

    /// Returns `true` iff reserving one additional slot fits inside the configured byte budget.
    pub fn can_reserve_budget(&self) -> bool {
        match self.budget_bytes {
            Some(limit) => self
                .reserved_bytes_live
                .checked_add(self.slot_bytes)
                .is_some_and(|next| next <= limit),
            None => self
                .reserved_bytes_live
                .checked_add(self.slot_bytes)
                .is_some(),
        }
    }

    /// Atomically reserves one slot and its per-slot byte budget.
    /// On failure (`Full`, `BudgetExceeded`, or `Overflow`), neither `active_slots` nor
    /// `reserved_bytes_live` is modified.
    pub fn try_reserve_slot_budget(&mut self) -> Result<(), ReserveError> {
        if self.remaining() == 0 {
            if let Some(t) = &mut self.telemetry {
                t.admission_stalls = t.admission_stalls.saturating_add(1);
            }
            return Err(ReserveError::Full);
        }
        let next_bytes = self
            .reserved_bytes_live
            .checked_add(self.slot_bytes)
            .ok_or(ReserveError::Overflow)?;
        if let Some(limit) = self.budget_bytes
            && next_bytes > limit
        {
            if let Some(t) = &mut self.telemetry {
                t.budget_rejections = t.budget_rejections.saturating_add(1);
            }
            return Err(ReserveError::BudgetExceeded);
        }
        self.active_slots += 1;
        self.reserved_bytes_live = next_bytes;
        if let Some(t) = &mut self.telemetry {
            t.slots_admitted = t.slots_admitted.saturating_add(1);
            t.live_slots = self.active_slots as u64;
            if t.live_slots > t.peak_slots {
                t.peak_slots = t.live_slots;
            }
            t.reserved_bytes_live = self.reserved_bytes_live;
            if t.reserved_bytes_live > t.reserved_bytes_peak {
                t.reserved_bytes_peak = t.reserved_bytes_live;
            }
        }
        Ok(())
    }

    pub fn try_spawn_slot(&mut self) -> Result<(), PoolFull> {
        self.try_reserve_slot_budget().map_err(|_| PoolFull)
    }

    /// Reclaims one completed or cancelled slot and its reserved byte budget once I/O is acknowledged.
    pub fn release_slot(&mut self) -> bool {
        if self.active_slots == 0 {
            return false;
        }
        self.active_slots -= 1;
        self.reserved_bytes_live = self.reserved_bytes_live.saturating_sub(self.slot_bytes);
        if let Some(t) = &mut self.telemetry {
            t.slots_reclaimed = t.slots_reclaimed.saturating_add(1);
            t.live_slots = self.active_slots as u64;
            t.reserved_bytes_live = self.reserved_bytes_live;
        }
        true
    }

    pub fn record_stale_wake_rejected(&mut self) {
        if let Some(t) = &mut self.telemetry {
            t.stale_wakes_rejected = t.stale_wakes_rejected.saturating_add(1);
        }
    }

    pub fn begin_io(&mut self) {
        self.in_flight_io += 1;
        if let Some(t) = &mut self.telemetry {
            t.outstanding_io_current = self.in_flight_io as u64;
            if t.outstanding_io_current > t.outstanding_io_peak {
                t.outstanding_io_peak = t.outstanding_io_current;
            }
        }
    }

    pub fn ack_io_complete(&mut self) {
        assert!(self.in_flight_io > 0, "unbalanced ack_io_complete");
        self.in_flight_io -= 1;
        if let Some(t) = &mut self.telemetry {
            t.outstanding_io_current = self.in_flight_io as u64;
            t.io_acks = t.io_acks.saturating_add(1);
        }
    }

    /// Spec v0.1 §7.2 Completion-Before-Reclaim invariant:
    /// `async scope` CANNOT roll back `TaskPool` or child subpools while any I/O op is in flight!
    pub fn try_reclaim_scope(&mut self) -> Result<(), &'static str> {
        if self.in_flight_io > 0 {
            if let Some(t) = &mut self.telemetry {
                t.premature_reclaim_rejections = t.premature_reclaim_rejections.saturating_add(1);
            }
            return Err("E0412: completion-before-reclaim violated — in-flight I/O unacknowledged");
        }
        let reclaimed = self.active_slots as u64;
        self.active_slots = 0;
        self.reserved_bytes_live = 0;
        if let Some(t) = &mut self.telemetry {
            t.slots_reclaimed = t.slots_reclaimed.saturating_add(reclaimed);
            t.live_slots = 0;
            t.reserved_bytes_live = 0;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn slot_id_pack_unpack_and_generation_wrap() {
        let s = SlotId::new(0, 1).unwrap();
        assert!(s.pack() > 0);
        assert_eq!(SlotId::unpack(s.pack()), Some(s));

        let high = SlotId::new((MAX_GROUP_CAPACITY - 1) as u32, SlotId::MAX_GEN).unwrap();
        assert!(high.pack() > 0);
        assert_eq!(SlotId::unpack(high.pack()), Some(high));

        assert_eq!(SlotId::unpack(0), None);
        assert_eq!(SlotId::unpack(-1), None);
        assert_eq!(SlotId::new(MAX_GROUP_CAPACITY as u32, 1), None);
        assert_eq!(SlotId::new(0, 0), None);
        assert_eq!(SlotId::next_generation(SlotId::MAX_GEN), 1);
    }

    #[test]
    fn ring_buf_is_strictly_bounded_fifo() {
        let mut q = RingBuf::try_with_capacity(3).unwrap();
        assert!(q.is_empty());
        assert!(q.push_back(10));
        assert!(q.push_back(20));
        assert!(q.push_back(30));
        assert!(!q.push_back(40));
        assert_eq!(q.len(), 3);
        assert_eq!(q.pop_front(), Some(10));
        assert!(q.push_back(40));
        assert_eq!(q.pop_front(), Some(20));
        assert_eq!(q.pop_front(), Some(30));
        assert_eq!(q.pop_front(), Some(40));
        assert_eq!(q.pop_front(), None);
    }

    #[test]
    fn single_slot_release_updates_telemetry() {
        let mut pool = TaskPool::with_telemetry(2, 128);
        assert!(pool.try_spawn_slot().is_ok());
        assert!(pool.try_spawn_slot().is_ok());
        assert!(pool.try_spawn_slot().is_err());
        assert!(pool.release_slot());
        assert!(pool.try_spawn_slot().is_ok());
        let t = pool.telemetry().unwrap();
        assert_eq!(t.slots_admitted, 3);
        assert_eq!(t.slots_reclaimed, 1);
        assert_eq!(t.peak_slots, 2);
        assert_eq!(t.admission_stalls, 1);
    }

    #[test]
    fn budget_spec_checks_exact_fit_one_byte_short_and_overflow() {
        let spec = TaskGroupBudgetSpec::compute(4, 128, 248, 448, None).unwrap();
        assert_eq!(spec.per_slot_bytes, 376);
        assert_eq!(spec.total_frames_bytes, 512);
        assert_eq!(spec.total_runtime_bytes, 448 + 4 * 248);
        assert_eq!(spec.total_max_bytes, 512 + 448 + 4 * 248);
        assert_eq!(spec.budget_limit_bytes, spec.total_max_bytes);

        // Exact fit at 2 slots out of 4 capacity.
        let exact_2 = TaskGroupBudgetSpec::compute(4, 128, 248, 448, Some(448 + 2 * 376)).unwrap();
        assert_eq!(exact_2.budget_limit_bytes, 448 + 2 * 376);
        assert!(
            exact_2.shared_group_bytes + 2 * exact_2.per_slot_bytes <= exact_2.budget_limit_bytes
        );
        assert!(
            exact_2.shared_group_bytes + 3 * exact_2.per_slot_bytes > exact_2.budget_limit_bytes
        );

        // 1 byte short of 2 slots -> only 1 slot fits.
        let short_2 =
            TaskGroupBudgetSpec::compute(4, 128, 248, 448, Some(448 + 2 * 376 - 1)).unwrap();
        assert!(short_2.shared_group_bytes + short_2.per_slot_bytes <= short_2.budget_limit_bytes);
        assert!(
            short_2.shared_group_bytes + 2 * short_2.per_slot_bytes > short_2.budget_limit_bytes
        );

        // 1 byte short of 1 slot -> creation fails with BudgetExceeded.
        assert_eq!(
            TaskGroupBudgetSpec::compute(4, 128, 248, 448, Some(448 + 376 - 1)),
            Err(ReserveError::BudgetExceeded)
        );

        // Zero capacity, above max capacity, and arithmetic overflow return Overflow.
        assert_eq!(
            TaskGroupBudgetSpec::compute(0, 128, 248, 448, None),
            Err(ReserveError::Overflow)
        );
        assert_eq!(
            TaskGroupBudgetSpec::compute(MAX_GROUP_CAPACITY + 1, 128, 248, 448, None),
            Err(ReserveError::Overflow)
        );
        assert_eq!(
            TaskGroupBudgetSpec::compute(4, usize::MAX, 248, 448, None),
            Err(ReserveError::Overflow)
        );
        assert_eq!(
            TaskGroupBudgetSpec::compute(4, (i64::MAX as usize) / 2, 248, 448, None),
            Err(ReserveError::Overflow)
        );
    }

    #[test]
    fn task_pool_separates_budget_exceeded_from_full_and_rolls_back_atomically() {
        let mut pool = TaskPool::with_budget(4, 256, Some(512));
        pool.enable_telemetry(256);
        assert_eq!(pool.budget_bytes(), Some(512));
        assert!(pool.can_reserve_budget());
        assert_eq!(pool.try_reserve_slot_budget(), Ok(()));
        assert_eq!(pool.try_reserve_slot_budget(), Ok(()));
        assert!(!pool.can_reserve_budget());
        // Capacity still has 2 free slots, so failure MUST be BudgetExceeded (not Full) and leave state untouched.
        assert_eq!(
            pool.try_reserve_slot_budget(),
            Err(ReserveError::BudgetExceeded)
        );
        assert_eq!(pool.active_slots(), 2);
        assert_eq!(pool.reserved_bytes_live(), 512);
        let t = pool.telemetry().unwrap();
        assert_eq!(t.budget_rejections, 1);
        assert_eq!(t.admission_stalls, 0);

        // Releasing one slot frees 256 bytes so another admission succeeds.
        assert!(pool.release_slot());
        assert!(pool.can_reserve_budget());
        assert_eq!(pool.try_reserve_slot_budget(), Ok(()));
        assert_eq!(pool.active_slots(), 2);
        assert_eq!(pool.reserved_bytes_live(), 512);

        // When budget allows all slots, exceeding capacity returns Full (not BudgetExceeded).
        let mut full_pool = TaskPool::with_budget(2, 64, Some(1024));
        full_pool.enable_telemetry(64);
        assert_eq!(full_pool.try_reserve_slot_budget(), Ok(()));
        assert_eq!(full_pool.try_reserve_slot_budget(), Ok(()));
        assert_eq!(full_pool.try_reserve_slot_budget(), Err(ReserveError::Full));
        let ft = full_pool.telemetry().unwrap();
        assert_eq!(ft.admission_stalls, 1);
        assert_eq!(ft.budget_rejections, 0);
    }
}
