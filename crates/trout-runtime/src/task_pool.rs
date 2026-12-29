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
