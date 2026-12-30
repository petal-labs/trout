//! Opt-in, zero-lock, zero-per-event-allocation runtime telemetry counters.
//!
//! Collection is disabled by default so programs that do not enable telemetry pay only a
//! single predicted-not-taken boolean branch on scheduler transitions and perform no extra
//! allocations, clock reads, or synchronization.

use std::fmt::Write as _;
use std::time::Duration;

/// Lightweight per-wait counts returned by `Reactor` to the scheduler.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct ReactorWaitStats {
    pub registrations: u64,
    pub polls: u64,
    pub events: u64,
}

/// Summary statistics for a latency/error series accumulated without per-event allocation.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct LatencySummary {
    pub count: u64,
    pub total_ns: u64,
    pub max_ns: u64,
}

impl LatencySummary {
    #[inline]
    pub fn record_ns(&mut self, ns: u64) {
        self.count = self.count.saturating_add(1);
        self.total_ns = self.total_ns.saturating_add(ns);
        if ns > self.max_ns {
            self.max_ns = ns;
        }
    }

    #[inline]
    pub fn record(&mut self, dur: Duration) {
        let ns = u64::try_from(dur.as_nanos()).unwrap_or(u64::MAX);
        self.record_ns(ns);
    }

    #[inline]
    pub fn mean_ns(&self) -> u64 {
        self.total_ns.checked_div(self.count).unwrap_or(0)
    }
}

/// Time metrics isolated to one time domain (logical simulation time OR native wall time).
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct TimeDomainMetrics {
    pub elapsed_ns: u64,
    pub wait_ns: u64,
    pub wake_to_poll: LatencySummary,
    pub cancel_to_ack: LatencySummary,
    pub timer_deadline_error: LatencySummary,
}

/// Per-dispatch scoped thread counters merged back on worker join (no global lock).
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct ThreadDispatchStats {
    pub threads_spawned: u64,
    pub peak_threads: u64,
    pub yields: u64,
    pub parks: u64,
}

/// Immutable snapshot of scheduler, pool, reactor, thread, and handle telemetry.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct TelemetrySnapshot {
    pub enabled: bool,
    pub is_sim: bool,
    // Tasks & scopes
    pub scopes_started: u64,
    pub scopes_completed: u64,
    pub live_scopes: u64,
    pub peak_scopes: u64,
    pub tasks_admitted: u64,
    pub tasks_completed: u64,
    pub tasks_failed: u64,
    pub tasks_cancelled: u64,
    pub live_tasks: u64,
    pub peak_tasks: u64,
    pub slots_reclaimed: u64,
    pub admission_stalls: u64,
    pub budget_rejections: u64,
    pub transfer_failures: u64,
    pub reserved_bytes_live: u64,
    pub reserved_bytes_peak: u64,
    pub reserved_frame_bytes_live: u64,
    pub reserved_frame_bytes_peak: u64,
    pub reserved_runtime_bytes_live: u64,
    pub reserved_runtime_bytes_peak: u64,
    // Scheduling & queues
    pub ready_depth_current: u64,
    pub ready_depth_peak: u64,
    pub poll_count: u64,
    pub wakeups: u64,
    pub coop_budget_yields: u64,
    pub coop_explicit_yields: u64,
    pub coop_reactor_services: u64,
    pub coop_ready_turns_max: u64,
    pub coop_max_checkpoint_gap: u64,
    // Cancellations & acknowledgements
    pub cancellations_requested: u64,
    pub cancellations_acked: u64,
    pub acks_total: u64,
    pub premature_reclaim_rejections: u64,
    pub stale_wakes_rejected: u64,
    // I/O & reactor
    pub outstanding_io_current: u64,
    pub outstanding_io_peak: u64,
    pub reactor_registrations: u64,
    pub reactor_polls: u64,
    pub reactor_events: u64,
    pub timer_sleeps: u64,
    // Threads & handles
    pub threads_spawned: u64,
    pub threads_live: u64,
    pub threads_peak: u64,
    pub thread_scopes_started: u64,
    pub thread_scopes_completed: u64,
    pub thread_yields: u64,
    pub thread_parks: u64,
    pub executor_jobs_submitted: u64,
    pub executor_jobs_completed: u64,
    pub executor_queue_full: u64,
    pub executor_wakeups: u64,
    pub blocking_submitted: u64,
    pub blocking_completed: u64,
    pub blocking_queue_full: u64,
    pub blocking_budget_rejected: u64,
    pub blocking_cancelled_queued: u64,
    pub blocking_cancelled_running: u64,
    pub blocking_late_discards: u64,
    pub blocking_workers_peak: u64,
    pub blocking_outstanding_bytes_live: u64,
    pub blocking_outstanding_bytes_peak: u64,
    pub handles_acquired: u64,
    pub handles_released: u64,
    pub handles_live: u64,
    pub handles_peak: u64,
    // Strictly separated logical simulation time vs native wall time
    pub sim_time: TimeDomainMetrics,
    pub wall_time: TimeDomainMetrics,
}

impl TelemetrySnapshot {
    /// Checks exact work conservation: every admitted task is completed, failed, cancelled, or live.
    pub fn is_reconciled(&self) -> bool {
        self.tasks_admitted
            == self
                .tasks_completed
                .saturating_add(self.tasks_failed)
                .saturating_add(self.tasks_cancelled)
                .saturating_add(self.live_tasks)
    }

    /// Formats the snapshot as compact, self-contained JSON without external dependencies.
    pub fn to_json_string(&self) -> String {
        let mut s = String::with_capacity(1664);
        let domain = if self.is_sim { "sim" } else { "native" };
        let _ = write!(
            s,
            concat!(
                "{{\"schema_version\":1,\"enabled\":{},\"time_domain\":\"{}\",\"reconciled\":{},",
                "\"scopes_started\":{},\"scopes_completed\":{},\"live_scopes\":{},\"peak_scopes\":{},",
                "\"tasks_admitted\":{},\"tasks_completed\":{},\"tasks_failed\":{},\"tasks_cancelled\":{},",
                "\"live_tasks\":{},\"peak_tasks\":{},\"slots_reclaimed\":{},\"admission_stalls\":{},",
                "\"budget_rejections\":{},\"transfer_failures\":{},",
                "\"reserved_bytes_live\":{},\"reserved_bytes_peak\":{},",
                "\"reserved_frame_bytes_live\":{},\"reserved_frame_bytes_peak\":{},",
                "\"reserved_runtime_bytes_live\":{},\"reserved_runtime_bytes_peak\":{},",
                "\"ready_depth_current\":{},\"ready_depth_peak\":{},\"poll_count\":{},\"wakeups\":{},",
                "\"coop_budget_yields\":{},\"coop_explicit_yields\":{},\"coop_reactor_services\":{},",
                "\"coop_ready_turns_max\":{},\"coop_max_checkpoint_gap\":{},",
                "\"cancellations_requested\":{},\"cancellations_acked\":{},\"acks_total\":{},",
                "\"premature_reclaim_rejections\":{},\"stale_wakes_rejected\":{},",
                "\"outstanding_io_current\":{},\"outstanding_io_peak\":{},",
                "\"reactor_registrations\":{},\"reactor_polls\":{},\"reactor_events\":{},\"timer_sleeps\":{},",
                "\"threads_spawned\":{},\"threads_live\":{},\"threads_peak\":{},",
                "\"thread_scopes_started\":{},\"thread_scopes_completed\":{},",
                "\"thread_yields\":{},\"thread_parks\":{},",
                "\"executor_jobs_submitted\":{},\"executor_jobs_completed\":{},",
                "\"executor_queue_full\":{},\"executor_wakeups\":{},",
                "\"blocking_submitted\":{},\"blocking_completed\":{},\"blocking_queue_full\":{},",
                "\"blocking_budget_rejected\":{},\"blocking_cancelled_queued\":{},\"blocking_cancelled_running\":{},",
                "\"blocking_late_discards\":{},\"blocking_workers_peak\":{},",
                "\"blocking_outstanding_bytes_live\":{},\"blocking_outstanding_bytes_peak\":{},",
                "\"handles_acquired\":{},\"handles_released\":{},\"handles_live\":{},\"handles_peak\":{},",
                "\"sim_time\":"
            ),
            self.enabled,
            domain,
            self.is_reconciled(),
            self.scopes_started,
            self.scopes_completed,
            self.live_scopes,
            self.peak_scopes,
            self.tasks_admitted,
            self.tasks_completed,
            self.tasks_failed,
            self.tasks_cancelled,
            self.live_tasks,
            self.peak_tasks,
            self.slots_reclaimed,
            self.admission_stalls,
            self.budget_rejections,
            self.transfer_failures,
            self.reserved_bytes_live,
            self.reserved_bytes_peak,
            self.reserved_frame_bytes_live,
            self.reserved_frame_bytes_peak,
            self.reserved_runtime_bytes_live,
            self.reserved_runtime_bytes_peak,
            self.ready_depth_current,
            self.ready_depth_peak,
            self.poll_count,
            self.wakeups,
            self.coop_budget_yields,
            self.coop_explicit_yields,
            self.coop_reactor_services,
            self.coop_ready_turns_max,
            self.coop_max_checkpoint_gap,
            self.cancellations_requested,
            self.cancellations_acked,
            self.acks_total,
            self.premature_reclaim_rejections,
            self.stale_wakes_rejected,
            self.outstanding_io_current,
            self.outstanding_io_peak,
            self.reactor_registrations,
            self.reactor_polls,
            self.reactor_events,
            self.timer_sleeps,
            self.threads_spawned,
            self.threads_live,
            self.threads_peak,
            self.thread_scopes_started,
            self.thread_scopes_completed,
            self.thread_yields,
            self.thread_parks,
            self.executor_jobs_submitted,
            self.executor_jobs_completed,
            self.executor_queue_full,
            self.executor_wakeups,
            self.blocking_submitted,
            self.blocking_completed,
            self.blocking_queue_full,
            self.blocking_budget_rejected,
            self.blocking_cancelled_queued,
            self.blocking_cancelled_running,
            self.blocking_late_discards,
            self.blocking_workers_peak,
            self.blocking_outstanding_bytes_live,
            self.blocking_outstanding_bytes_peak,
            self.handles_acquired,
            self.handles_released,
            self.handles_live,
            self.handles_peak,
        );
        write_time_domain(&mut s, &self.sim_time);
        s.push_str(",\"wall_time\":");
        write_time_domain(&mut s, &self.wall_time);
        s.push('}');
        s
    }
}

fn write_latency(s: &mut String, l: &LatencySummary) {
    let _ = write!(
        s,
        "{{\"count\":{},\"total_ns\":{},\"mean_ns\":{},\"max_ns\":{}}}",
        l.count,
        l.total_ns,
        l.mean_ns(),
        l.max_ns,
    );
}

fn write_time_domain(s: &mut String, t: &TimeDomainMetrics) {
    let _ = write!(
        s,
        "{{\"elapsed_ns\":{},\"wait_ns\":{},\"wake_to_poll\":",
        t.elapsed_ns, t.wait_ns,
    );
    write_latency(s, &t.wake_to_poll);
    s.push_str(",\"cancel_to_ack\":");
    write_latency(s, &t.cancel_to_ack);
    s.push_str(",\"timer_deadline_error\":");
    write_latency(s, &t.timer_deadline_error);
    s.push('}');
}

/// Mutable per-`Services` telemetry collector (off by default, no global lock).
#[derive(Debug, Default)]
pub(crate) struct SchedulerTelemetry {
    pub(crate) enabled: bool,
    #[cfg(not(target_family = "wasm"))]
    pub(crate) out_path: Option<std::path::PathBuf>,
    poll_epoch: u64,
    ready_enqueued_epoch: std::collections::BTreeMap<u64, u64>,
    snapshot: TelemetrySnapshot,
}

impl SchedulerTelemetry {
    pub(crate) const fn disabled() -> Self {
        Self {
            enabled: false,
            #[cfg(not(target_family = "wasm"))]
            out_path: None,
            poll_epoch: 0,
            ready_enqueued_epoch: std::collections::BTreeMap::new(),
            snapshot: TelemetrySnapshot {
                enabled: false,
                is_sim: false,
                scopes_started: 0,
                scopes_completed: 0,
                live_scopes: 0,
                peak_scopes: 0,
                tasks_admitted: 0,
                tasks_completed: 0,
                tasks_failed: 0,
                tasks_cancelled: 0,
                live_tasks: 0,
                peak_tasks: 0,
                slots_reclaimed: 0,
                admission_stalls: 0,
                budget_rejections: 0,
                transfer_failures: 0,
                reserved_bytes_live: 0,
                reserved_bytes_peak: 0,
                reserved_frame_bytes_live: 0,
                reserved_frame_bytes_peak: 0,
                reserved_runtime_bytes_live: 0,
                reserved_runtime_bytes_peak: 0,
                ready_depth_current: 0,
                ready_depth_peak: 0,
                poll_count: 0,
                wakeups: 0,
                coop_budget_yields: 0,
                coop_explicit_yields: 0,
                coop_reactor_services: 0,
                coop_ready_turns_max: 0,
                coop_max_checkpoint_gap: 0,
                cancellations_requested: 0,
                cancellations_acked: 0,
                acks_total: 0,
                premature_reclaim_rejections: 0,
                stale_wakes_rejected: 0,
                outstanding_io_current: 0,
                outstanding_io_peak: 0,
                reactor_registrations: 0,
                reactor_polls: 0,
                reactor_events: 0,
                timer_sleeps: 0,
                threads_spawned: 0,
                threads_live: 0,
                threads_peak: 0,
                thread_scopes_started: 0,
                thread_scopes_completed: 0,
                thread_yields: 0,
                thread_parks: 0,
                executor_jobs_submitted: 0,
                executor_jobs_completed: 0,
                executor_queue_full: 0,
                executor_wakeups: 0,
                blocking_submitted: 0,
                blocking_completed: 0,
                blocking_queue_full: 0,
                blocking_budget_rejected: 0,
                blocking_cancelled_queued: 0,
                blocking_cancelled_running: 0,
                blocking_late_discards: 0,
                blocking_workers_peak: 0,
                blocking_outstanding_bytes_live: 0,
                blocking_outstanding_bytes_peak: 0,
                handles_acquired: 0,
                handles_released: 0,
                handles_live: 0,
                handles_peak: 0,
                sim_time: TimeDomainMetrics {
                    elapsed_ns: 0,
                    wait_ns: 0,
                    wake_to_poll: LatencySummary {
                        count: 0,
                        total_ns: 0,
                        max_ns: 0,
                    },
                    cancel_to_ack: LatencySummary {
                        count: 0,
                        total_ns: 0,
                        max_ns: 0,
                    },
                    timer_deadline_error: LatencySummary {
                        count: 0,
                        total_ns: 0,
                        max_ns: 0,
                    },
                },
                wall_time: TimeDomainMetrics {
                    elapsed_ns: 0,
                    wait_ns: 0,
                    wake_to_poll: LatencySummary {
                        count: 0,
                        total_ns: 0,
                        max_ns: 0,
                    },
                    cancel_to_ack: LatencySummary {
                        count: 0,
                        total_ns: 0,
                        max_ns: 0,
                    },
                    timer_deadline_error: LatencySummary {
                        count: 0,
                        total_ns: 0,
                        max_ns: 0,
                    },
                },
            },
        }
    }

    #[cfg(not(target_family = "wasm"))]
    pub(crate) fn from_env() -> Self {
        match std::env::var_os("TROUT_TELEMETRY_OUT").filter(|v| !v.is_empty()) {
            Some(path) => {
                let mut t = Self::disabled();
                t.enabled = true;
                t.snapshot.enabled = true;
                t.out_path = Some(std::path::PathBuf::from(path));
                t
            }
            None => Self::disabled(),
        }
    }

    pub(crate) fn set_enabled(&mut self, enabled: bool) {
        self.enabled = enabled;
        self.snapshot.enabled = enabled;
    }

    pub(crate) fn snapshot(&self, is_sim: bool, elapsed: Option<Duration>) -> TelemetrySnapshot {
        let mut snap = self.snapshot.clone();
        snap.enabled = self.enabled;
        snap.is_sim = is_sim;
        let elapsed_ns = elapsed.map_or(0, |d| u64::try_from(d.as_nanos()).unwrap_or(u64::MAX));
        if is_sim {
            snap.sim_time.elapsed_ns = elapsed_ns;
            snap.wall_time = TimeDomainMetrics::default();
        } else {
            snap.wall_time.elapsed_ns = elapsed_ns;
            snap.sim_time = TimeDomainMetrics::default();
        }
        snap
    }

    #[cfg(not(target_family = "wasm"))]
    pub(crate) fn flush_to_file(&self, is_sim: bool, elapsed: Option<Duration>) {
        if !self.enabled {
            return;
        }
        let Some(path) = &self.out_path else {
            return;
        };
        let snap = self.snapshot(is_sim, elapsed);
        let _ = std::fs::write(path, snap.to_json_string());
    }

    #[inline]
    fn time_mut(&mut self, is_sim: bool) -> &mut TimeDomainMetrics {
        if is_sim {
            &mut self.snapshot.sim_time
        } else {
            &mut self.snapshot.wall_time
        }
    }

    #[inline]
    pub(crate) fn on_scope_begin(&mut self, task_count: u64, reserved_bytes: u64) {
        if !self.enabled {
            return;
        }
        let s = &mut self.snapshot;
        s.scopes_started = s.scopes_started.saturating_add(1);
        s.live_scopes = s.live_scopes.saturating_add(1);
        if s.live_scopes > s.peak_scopes {
            s.peak_scopes = s.live_scopes;
        }
        s.tasks_admitted = s.tasks_admitted.saturating_add(task_count);
        s.live_tasks = s.live_tasks.saturating_add(task_count);
        if s.live_tasks > s.peak_tasks {
            s.peak_tasks = s.live_tasks;
        }
        s.ready_depth_current = s.ready_depth_current.saturating_add(task_count);
        if s.ready_depth_current > s.ready_depth_peak {
            s.ready_depth_peak = s.ready_depth_current;
        }
        s.reserved_bytes_live = s.reserved_bytes_live.saturating_add(reserved_bytes);
        if s.reserved_bytes_live > s.reserved_bytes_peak {
            s.reserved_bytes_peak = s.reserved_bytes_live;
        }
    }

    #[inline]
    pub(crate) fn on_scope_end(
        &mut self,
        completed_tasks: u64,
        failed_tasks: u64,
        reclaimed_slots: u64,
        reserved_bytes: u64,
        ready_remaining: u64,
    ) {
        if !self.enabled {
            return;
        }
        let s = &mut self.snapshot;
        s.scopes_completed = s.scopes_completed.saturating_add(1);
        s.live_scopes = s.live_scopes.saturating_sub(1);
        s.tasks_completed = s.tasks_completed.saturating_add(completed_tasks);
        s.tasks_failed = s.tasks_failed.saturating_add(failed_tasks);
        s.live_tasks = s
            .live_tasks
            .saturating_sub(completed_tasks.saturating_add(failed_tasks));
        s.slots_reclaimed = s.slots_reclaimed.saturating_add(reclaimed_slots);
        s.reserved_bytes_live = s.reserved_bytes_live.saturating_sub(reserved_bytes);
        s.ready_depth_current = s.ready_depth_current.saturating_sub(ready_remaining);
    }

    #[inline]
    pub(crate) fn on_admission_stall(&mut self) {
        if !self.enabled {
            return;
        }
        self.snapshot.admission_stalls = self.snapshot.admission_stalls.saturating_add(1);
    }

    #[inline]
    pub(crate) fn on_poll(&mut self) {
        if !self.enabled {
            return;
        }
        self.snapshot.poll_count = self.snapshot.poll_count.saturating_add(1);
    }

    #[inline]
    pub(crate) fn on_io_begin(&mut self, was_ready: bool) {
        if !self.enabled {
            return;
        }
        let s = &mut self.snapshot;
        s.outstanding_io_current = s.outstanding_io_current.saturating_add(1);
        if s.outstanding_io_current > s.outstanding_io_peak {
            s.outstanding_io_peak = s.outstanding_io_current;
        }
        if was_ready {
            s.ready_depth_current = s.ready_depth_current.saturating_sub(1);
        }
    }

    #[inline]
    pub(crate) fn on_io_ack(&mut self, became_ready: bool) {
        if !self.enabled {
            return;
        }
        let s = &mut self.snapshot;
        s.outstanding_io_current = s.outstanding_io_current.saturating_sub(1);
        s.acks_total = s.acks_total.saturating_add(1);
        if became_ready {
            s.ready_depth_current = s.ready_depth_current.saturating_add(1);
            if s.ready_depth_current > s.ready_depth_peak {
                s.ready_depth_peak = s.ready_depth_current;
            }
        }
    }

    #[inline]
    pub(crate) fn on_wakeup(&mut self) {
        if !self.enabled {
            return;
        }
        let s = &mut self.snapshot;
        s.wakeups = s.wakeups.saturating_add(1);
        s.ready_depth_current = s.ready_depth_current.saturating_add(1);
        if s.ready_depth_current > s.ready_depth_peak {
            s.ready_depth_peak = s.ready_depth_current;
        }
    }

    #[inline]
    pub(crate) fn on_wake_to_poll(&mut self, is_sim: bool, delay: Duration) {
        if !self.enabled {
            return;
        }
        self.time_mut(is_sim).wake_to_poll.record(delay);
    }

    #[inline]
    pub(crate) fn on_cancel_requested(&mut self, was_ready: bool) {
        if !self.enabled {
            return;
        }
        let s = &mut self.snapshot;
        s.cancellations_requested = s.cancellations_requested.saturating_add(1);
        s.tasks_cancelled = s.tasks_cancelled.saturating_add(1);
        s.live_tasks = s.live_tasks.saturating_sub(1);
        if was_ready {
            s.ready_depth_current = s.ready_depth_current.saturating_sub(1);
        }
    }

    #[inline]
    pub(crate) fn on_cancel_acked(&mut self, is_sim: bool, delay: Duration) {
        if !self.enabled {
            return;
        }
        self.snapshot.cancellations_acked = self.snapshot.cancellations_acked.saturating_add(1);
        self.time_mut(is_sim).cancel_to_ack.record(delay);
    }

    #[inline]
    pub(crate) fn on_premature_reclaim_rejected(&mut self) {
        if !self.enabled {
            return;
        }
        self.snapshot.premature_reclaim_rejections =
            self.snapshot.premature_reclaim_rejections.saturating_add(1);
    }

    #[inline]
    pub(crate) fn on_stale_wake_rejected(&mut self) {
        if !self.enabled {
            return;
        }
        self.snapshot.stale_wakes_rejected = self.snapshot.stale_wakes_rejected.saturating_add(1);
    }

    #[inline]
    pub(crate) fn on_budget_rejected(&mut self) {
        if !self.enabled {
            return;
        }
        self.snapshot.budget_rejections = self.snapshot.budget_rejections.saturating_add(1);
    }

    #[inline]
    pub(crate) fn on_transfer_failed(&mut self) {
        if !self.enabled {
            return;
        }
        self.snapshot.transfer_failures = self.snapshot.transfer_failures.saturating_add(1);
    }

    #[inline]
    pub(crate) fn on_group_begin_detailed(&mut self, frame_bytes: u64, runtime_bytes: u64) {
        if !self.enabled {
            return;
        }
        let s = &mut self.snapshot;
        s.scopes_started = s.scopes_started.saturating_add(1);
        s.live_scopes = s.live_scopes.saturating_add(1);
        if s.live_scopes > s.peak_scopes {
            s.peak_scopes = s.live_scopes;
        }
        let total = frame_bytes.saturating_add(runtime_bytes);
        s.reserved_bytes_live = s.reserved_bytes_live.saturating_add(total);
        if s.reserved_bytes_live > s.reserved_bytes_peak {
            s.reserved_bytes_peak = s.reserved_bytes_live;
        }
        s.reserved_frame_bytes_live = s.reserved_frame_bytes_live.saturating_add(frame_bytes);
        if s.reserved_frame_bytes_live > s.reserved_frame_bytes_peak {
            s.reserved_frame_bytes_peak = s.reserved_frame_bytes_live;
        }
        s.reserved_runtime_bytes_live = s.reserved_runtime_bytes_live.saturating_add(runtime_bytes);
        if s.reserved_runtime_bytes_live > s.reserved_runtime_bytes_peak {
            s.reserved_runtime_bytes_peak = s.reserved_runtime_bytes_live;
        }
    }

    #[inline]
    pub(crate) fn on_group_admit(&mut self) {
        if !self.enabled {
            return;
        }
        let s = &mut self.snapshot;
        s.tasks_admitted = s.tasks_admitted.saturating_add(1);
        s.live_tasks = s.live_tasks.saturating_add(1);
        if s.live_tasks > s.peak_tasks {
            s.peak_tasks = s.live_tasks;
        }
        s.ready_depth_current = s.ready_depth_current.saturating_add(1);
        if s.ready_depth_current > s.ready_depth_peak {
            s.ready_depth_peak = s.ready_depth_current;
        }
    }

    #[inline]
    pub(crate) fn on_group_complete(&mut self, failed: bool, was_ready: bool) {
        if !self.enabled {
            return;
        }
        let s = &mut self.snapshot;
        if failed {
            s.tasks_failed = s.tasks_failed.saturating_add(1);
        } else {
            s.tasks_completed = s.tasks_completed.saturating_add(1);
        }
        s.live_tasks = s.live_tasks.saturating_sub(1);
        if was_ready {
            s.ready_depth_current = s.ready_depth_current.saturating_sub(1);
        }
    }

    #[inline]
    pub(crate) fn on_group_slot_reclaimed(&mut self) {
        if !self.enabled {
            return;
        }
        self.snapshot.slots_reclaimed = self.snapshot.slots_reclaimed.saturating_add(1);
    }

    #[inline]
    pub(crate) fn on_group_end_detailed(&mut self, frame_bytes: u64, runtime_bytes: u64) {
        if !self.enabled {
            return;
        }
        let s = &mut self.snapshot;
        s.scopes_completed = s.scopes_completed.saturating_add(1);
        s.live_scopes = s.live_scopes.saturating_sub(1);
        let total = frame_bytes.saturating_add(runtime_bytes);
        s.reserved_bytes_live = s.reserved_bytes_live.saturating_sub(total);
        s.reserved_frame_bytes_live = s.reserved_frame_bytes_live.saturating_sub(frame_bytes);
        s.reserved_runtime_bytes_live = s.reserved_runtime_bytes_live.saturating_sub(runtime_bytes);
    }

    #[inline]
    pub(crate) fn on_wait(&mut self, is_sim: bool, dur: Duration) {
        if !self.enabled {
            return;
        }
        let ns = u64::try_from(dur.as_nanos()).unwrap_or(u64::MAX);
        let t = self.time_mut(is_sim);
        t.wait_ns = t.wait_ns.saturating_add(ns);
    }

    #[inline]
    pub(crate) fn on_reactor_wait(&mut self, stats: ReactorWaitStats) {
        if !self.enabled {
            return;
        }
        let s = &mut self.snapshot;
        s.reactor_registrations = s.reactor_registrations.saturating_add(stats.registrations);
        s.reactor_polls = s.reactor_polls.saturating_add(stats.polls);
        s.reactor_events = s.reactor_events.saturating_add(stats.events);
    }

    #[inline]
    pub(crate) fn on_timer_sleep(&mut self) {
        if !self.enabled {
            return;
        }
        self.snapshot.timer_sleeps = self.snapshot.timer_sleeps.saturating_add(1);
    }

    #[inline]
    pub(crate) fn on_timer_deadline_error(&mut self, is_sim: bool, err: Duration) {
        if !self.enabled {
            return;
        }
        self.time_mut(is_sim).timer_deadline_error.record(err);
    }

    #[inline]
    pub(crate) fn on_thread_dispatch(&mut self, stats: ThreadDispatchStats) {
        if !self.enabled {
            return;
        }
        let s = &mut self.snapshot;
        s.thread_scopes_started = s.thread_scopes_started.saturating_add(1);
        s.thread_scopes_completed = s.thread_scopes_completed.saturating_add(1);
        s.threads_spawned = s.threads_spawned.saturating_add(stats.threads_spawned);
        if stats.peak_threads > s.threads_peak {
            s.threads_peak = stats.peak_threads;
        }
        s.thread_yields = s.thread_yields.saturating_add(stats.yields);
        s.thread_parks = s.thread_parks.saturating_add(stats.parks);
    }

    #[inline]
    pub(crate) fn on_executor_started(&mut self, workers: u64) {
        if !self.enabled || workers == 0 {
            return;
        }
        let s = &mut self.snapshot;
        s.threads_spawned = s.threads_spawned.saturating_add(workers);
        s.threads_live = s.threads_live.saturating_add(workers);
        if s.threads_live > s.threads_peak {
            s.threads_peak = s.threads_live;
        }
    }

    #[inline]
    pub(crate) fn on_executor_shutdown(&mut self, workers: u64) {
        if !self.enabled || workers == 0 {
            return;
        }
        self.snapshot.threads_live = self.snapshot.threads_live.saturating_sub(workers);
    }

    #[inline]
    pub(crate) fn on_executor_job_submitted(&mut self) {
        if !self.enabled {
            return;
        }
        self.snapshot.executor_jobs_submitted =
            self.snapshot.executor_jobs_submitted.saturating_add(1);
    }

    #[inline]
    pub(crate) fn on_executor_job_completed(&mut self) {
        if !self.enabled {
            return;
        }
        let s = &mut self.snapshot;
        s.executor_jobs_completed = s.executor_jobs_completed.saturating_add(1);
        s.executor_wakeups = s.executor_wakeups.saturating_add(1);
    }

    #[inline]
    pub(crate) fn on_executor_queue_full(&mut self) {
        if !self.enabled {
            return;
        }
        let s = &mut self.snapshot;
        s.executor_queue_full = s.executor_queue_full.saturating_add(1);
        s.admission_stalls = s.admission_stalls.saturating_add(1);
    }

    #[inline]
    pub(crate) fn on_handle_acquired(&mut self) {
        if !self.enabled {
            return;
        }
        let s = &mut self.snapshot;
        s.handles_acquired = s.handles_acquired.saturating_add(1);
        s.handles_live = s.handles_live.saturating_add(1);
        if s.handles_live > s.handles_peak {
            s.handles_peak = s.handles_live;
        }
    }

    #[inline]
    pub(crate) fn on_handles_released(&mut self, count: u64) {
        if !self.enabled || count == 0 {
            return;
        }
        let s = &mut self.snapshot;
        s.handles_released = s.handles_released.saturating_add(count);
        s.handles_live = s.handles_live.saturating_sub(count);
    }

    #[inline]
    pub(crate) fn on_coop_yield(&mut self, explicit: bool, units: u64) {
        if !self.enabled {
            return;
        }
        let s = &mut self.snapshot;
        if explicit {
            s.coop_explicit_yields = s.coop_explicit_yields.saturating_add(1);
        } else {
            s.coop_budget_yields = s.coop_budget_yields.saturating_add(1);
        }
        if units > s.coop_max_checkpoint_gap {
            s.coop_max_checkpoint_gap = units;
        }
    }

    #[inline]
    pub(crate) fn on_coop_checkpoint_gap(&mut self, units: u64) {
        if !self.enabled {
            return;
        }
        if units > self.snapshot.coop_max_checkpoint_gap {
            self.snapshot.coop_max_checkpoint_gap = units;
        }
    }

    #[inline]
    pub(crate) fn on_coop_reactor_service(&mut self) {
        if !self.enabled {
            return;
        }
        self.snapshot.coop_reactor_services = self.snapshot.coop_reactor_services.saturating_add(1);
    }

    #[inline]
    pub(crate) fn on_ready_enqueued(&mut self, key: u64) {
        if !self.enabled {
            return;
        }
        self.ready_enqueued_epoch
            .entry(key)
            .or_insert(self.poll_epoch);
    }

    #[inline]
    pub(crate) fn on_ready_polled(&mut self, key: u64) {
        if !self.enabled {
            return;
        }
        if let Some(enq) = self.ready_enqueued_epoch.remove(&key) {
            let waited = self.poll_epoch.saturating_sub(enq);
            if waited > self.snapshot.coop_ready_turns_max {
                self.snapshot.coop_ready_turns_max = waited;
            }
        }
        self.poll_epoch = self.poll_epoch.saturating_add(1);
    }

    #[inline]
    pub(crate) fn on_ready_cleared(&mut self, key: u64) {
        if !self.enabled {
            return;
        }
        self.ready_enqueued_epoch.remove(&key);
    }

    #[inline]
    pub(crate) fn on_blocking_submitted(
        &mut self,
        workers_peak: u64,
        bytes_live: u64,
        bytes_peak: u64,
    ) {
        if !self.enabled {
            return;
        }
        self.snapshot.blocking_submitted = self.snapshot.blocking_submitted.saturating_add(1);
        self.on_blocking_gauge(workers_peak, bytes_live, bytes_peak);
    }

    #[inline]
    pub(crate) fn on_blocking_completed(
        &mut self,
        workers_peak: u64,
        bytes_live: u64,
        bytes_peak: u64,
    ) {
        if !self.enabled {
            return;
        }
        self.snapshot.blocking_completed = self.snapshot.blocking_completed.saturating_add(1);
        self.on_blocking_gauge(workers_peak, bytes_live, bytes_peak);
    }

    #[inline]
    pub(crate) fn on_blocking_queue_full(&mut self) {
        if !self.enabled {
            return;
        }
        self.snapshot.blocking_queue_full = self.snapshot.blocking_queue_full.saturating_add(1);
    }

    #[inline]
    pub(crate) fn on_blocking_budget_rejected(&mut self) {
        if !self.enabled {
            return;
        }
        self.snapshot.blocking_budget_rejected =
            self.snapshot.blocking_budget_rejected.saturating_add(1);
    }

    #[inline]
    pub(crate) fn on_blocking_cancelled_queued(&mut self) {
        if !self.enabled {
            return;
        }
        self.snapshot.blocking_cancelled_queued =
            self.snapshot.blocking_cancelled_queued.saturating_add(1);
    }

    #[inline]
    pub(crate) fn on_blocking_cancelled_running(&mut self) {
        if !self.enabled {
            return;
        }
        self.snapshot.blocking_cancelled_running =
            self.snapshot.blocking_cancelled_running.saturating_add(1);
    }

    #[inline]
    pub(crate) fn on_blocking_late_discards(&mut self, delta: u64) {
        if !self.enabled {
            return;
        }
        self.snapshot.blocking_late_discards =
            self.snapshot.blocking_late_discards.saturating_add(delta);
    }

    #[inline]
    pub(crate) fn on_blocking_gauge(
        &mut self,
        workers_peak: u64,
        bytes_live: u64,
        bytes_peak: u64,
    ) {
        if !self.enabled {
            return;
        }
        if workers_peak > self.snapshot.blocking_workers_peak {
            self.snapshot.blocking_workers_peak = workers_peak;
        }
        self.snapshot.blocking_outstanding_bytes_live = bytes_live;
        if bytes_peak > self.snapshot.blocking_outstanding_bytes_peak {
            self.snapshot.blocking_outstanding_bytes_peak = bytes_peak;
        }
    }

    #[inline]
    pub(crate) fn on_thread_spawned(&mut self) {
        self.on_executor_started(1);
    }

    #[inline]
    pub(crate) fn on_thread_exited(&mut self) {
        self.on_executor_shutdown(1);
    }
}
