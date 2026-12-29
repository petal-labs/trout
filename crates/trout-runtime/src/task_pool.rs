use crate::pools::PoolFull;

/// Opt-in counters for a fixed-capacity `TaskPool` (disabled by default).
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct TaskPoolTelemetry {
    pub slots_admitted: u64,
    pub slots_reclaimed: u64,
    pub live_slots: u64,
    pub peak_slots: u64,
    pub admission_stalls: u64,
    pub reserved_bytes_live: u64,
    pub reserved_bytes_peak: u64,
    pub outstanding_io_current: u64,
    pub outstanding_io_peak: u64,
    pub io_acks: u64,
    pub premature_reclaim_rejections: u64,
    pub stale_wakes_rejected: u64,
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

/// Query selectors for `Op::GroupQuery`.
pub const GROUP_QUERY_CAPACITY: i64 = 0;
pub const GROUP_QUERY_LIVE: i64 = 1;
pub const GROUP_QUERY_COMPLETED: i64 = 2;
pub const GROUP_QUERY_IS_CLOSED: i64 = 3;
pub const GROUP_QUERY_IS_FAILED: i64 = 4;
pub const GROUP_QUERY_IS_CANCELLED: i64 = 5;
pub const GROUP_QUERY_RESERVE_STATUS: i64 = 6;
pub const GROUP_QUERY_HAS_ERROR: i64 = 7;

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
    slot_bytes: usize,
    telemetry: Option<TaskPoolTelemetry>,
}

impl TaskPool {
    pub fn fixed(capacity_slots: usize) -> Self {
        Self {
            capacity_slots,
            active_slots: 0,
            in_flight_io: 0,
            slot_bytes: 0,
            telemetry: None,
        }
    }

    /// Creates a `TaskPool` with opt-in telemetry enabled and an explicit per-slot byte budget.
    pub fn with_telemetry(capacity_slots: usize, slot_bytes: usize) -> Self {
        Self {
            capacity_slots,
            active_slots: 0,
            in_flight_io: 0,
            slot_bytes,
            telemetry: Some(TaskPoolTelemetry::default()),
        }
    }

    pub fn enable_telemetry(&mut self, slot_bytes: usize) {
        self.slot_bytes = slot_bytes;
        if self.telemetry.is_none() {
            let live_slots = self.active_slots as u64;
            let live_bytes = live_slots.saturating_mul(slot_bytes as u64);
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

    pub fn try_spawn_slot(&mut self) -> Result<(), PoolFull> {
        if self.remaining() == 0 {
            if let Some(t) = &mut self.telemetry {
                t.admission_stalls = t.admission_stalls.saturating_add(1);
            }
            return Err(PoolFull);
        }
        self.active_slots += 1;
        if let Some(t) = &mut self.telemetry {
            t.slots_admitted = t.slots_admitted.saturating_add(1);
            t.live_slots = self.active_slots as u64;
            if t.live_slots > t.peak_slots {
                t.peak_slots = t.live_slots;
            }
            t.reserved_bytes_live = t.live_slots.saturating_mul(self.slot_bytes as u64);
            if t.reserved_bytes_live > t.reserved_bytes_peak {
                t.reserved_bytes_peak = t.reserved_bytes_live;
            }
        }
        Ok(())
    }

    /// Reclaims one completed or cancelled slot back to the pool once its I/O is acknowledged.
    pub fn release_slot(&mut self) -> bool {
        if self.active_slots == 0 {
            return false;
        }
        self.active_slots -= 1;
        if let Some(t) = &mut self.telemetry {
            t.slots_reclaimed = t.slots_reclaimed.saturating_add(1);
            t.live_slots = self.active_slots as u64;
            t.reserved_bytes_live = t.live_slots.saturating_mul(self.slot_bytes as u64);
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
}
