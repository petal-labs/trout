use crate::pools::PoolFull;

/// Fixed-capacity `TaskPool` backing structured `async scope` coroutine frames (zero `malloc`).
#[derive(Debug)]
pub struct TaskPool {
    capacity_slots: usize,
    active_slots: usize,
    in_flight_io: usize,
}

impl TaskPool {
    pub fn fixed(capacity_slots: usize) -> Self {
        Self {
            capacity_slots,
            active_slots: 0,
            in_flight_io: 0,
        }
    }

    pub fn remaining(&self) -> usize {
        self.capacity_slots.saturating_sub(self.active_slots)
    }

    pub fn try_spawn_slot(&mut self) -> Result<(), PoolFull> {
        if self.remaining() == 0 {
            return Err(PoolFull);
        }
        self.active_slots += 1;
        Ok(())
    }

    pub fn begin_io(&mut self) {
        self.in_flight_io += 1;
    }

    pub fn ack_io_complete(&mut self) {
        assert!(self.in_flight_io > 0, "unbalanced ack_io_complete");
        self.in_flight_io -= 1;
    }

    /// Spec v0.1 §7.2 Completion-Before-Reclaim invariant:
    /// `async scope` CANNOT roll back `TaskPool` or child subpools while any I/O op is in flight!
    pub fn try_reclaim_scope(&mut self) -> Result<(), &'static str> {
        if self.in_flight_io > 0 {
            return Err("E0412: completion-before-reclaim violated — in-flight I/O unacknowledged");
        }
        self.active_slots = 0;
        Ok(())
    }
}
