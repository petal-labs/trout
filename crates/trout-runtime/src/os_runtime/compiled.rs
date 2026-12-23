//! Drive the compiler's two-child poll ABI with the same ready exchanges as fetch_context.
use super::*;

enum Slot {
    Active(Exchange),
    Failed,
    Cancel,
    Done,
}
struct Driver<'a, F> {
    reactor: Reactor,
    slots: [Slot; 2],
    tasks: &'a mut TaskPool,
    step: F,
    outcome: CompiledScopeOutcome,
}
impl<F: FnMut(i64, i64, i64) -> [i64; 5]> Driver<'_, F> {
    fn poll_slot(&mut self, i: usize) -> Option<(i64, i64)> {
        let event = match &mut self.slots[i] {
            Slot::Done => return None,
            Slot::Failed => (2, -500),
            Slot::Cancel => {
                self.tasks.ack_io_complete();
                self.outcome.cancelled_acked += 1;
                self.outcome
                    .events
                    .push(format!("os_compiled_cancel_acked child={i}"));
                (3, 0)
            }
            Slot::Active(exchange) if self.reactor.ready(i) => {
                let response = match exchange.advance() {
                    Ok(None) => return None,
                    Ok(Some(bytes)) => parse_value(&bytes),
                    Err(_) => Err(-500),
                };
                self.slots[i] = Slot::Done;
                self.tasks.ack_io_complete();
                match response {
                    Ok(n) => (1, n),
                    Err(n) => (2, n),
                }
            }
            Slot::Active(_) => return None,
        };
        self.slots[i] = Slot::Done;
        Some(event)
    }
    fn step_ready(&mut self) -> Option<Result<i64, i64>> {
        for i in 0..self.slots.len() {
            let Some((event, value)) = self.poll_slot(i) else {
                continue;
            };
            let cmd = (self.step)(event, i as i64, value);
            match cmd[0] {
                0 => {}
                1 => return Some(Ok(cmd[1])),
                2 => return Some(Err(cmd[1])),
                4 => {
                    let Ok(target) = usize::try_from(cmd[1]) else {
                        return Some(Err(-103));
                    };
                    match self.slots.get_mut(target) {
                        Some(slot @ Slot::Active(_)) => {
                            self.outcome.premature_reclaim_rejected =
                                self.tasks.try_reclaim_scope().is_err();
                            *slot = Slot::Cancel;
                        }
                        Some(slot @ Slot::Failed) => {
                            *slot = Slot::Done;
                            self.outcome.cancelled_child = Some(target);
                            let reply = (self.step)(3, target as i64, 0);
                            return Some(match reply[0] {
                                1 => Ok(reply[1]),
                                2 => Err(reply[1]),
                                _ => Err(-103),
                            });
                        }
                        _ => return Some(Err(-103)),
                    }
                    self.outcome.cancelled_child = Some(target);
                }
                _ => return Some(Err(-103)),
            }
        }
        None
    }
    fn run(&mut self, deadline: Instant) -> Result<i64, i64> {
        loop {
            if let Some(result) = self.step_ready() {
                return result;
            }
            if self
                .slots
                .iter()
                .any(|s| matches!(s, Slot::Cancel | Slot::Failed))
            {
                continue;
            }
            if Instant::now() >= deadline {
                return Err(-408);
            }
            if self.slots.iter().all(|s| matches!(s, Slot::Done)) {
                return Err(-103);
            }
            self.reactor.wait(deadline).map_err(|_| -500)?;
        }
    }
    fn finish(mut self, started: Instant, deadline: Instant) -> CompiledScopeOutcome {
        self.outcome.value = self.run(deadline);
        for slot in &mut self.slots {
            if matches!(slot, Slot::Active(_) | Slot::Cancel) {
                *slot = Slot::Done;
                self.tasks.ack_io_complete();
            }
        }
        self.outcome.elapsed_ms = started.elapsed().as_millis() as u64;
        self.outcome.reclaim_after_ack = self.tasks.try_reclaim_scope().is_ok();
        self.outcome
    }
}
fn parse_value(bytes: &[u8]) -> Result<i64, i64> {
    let text = std::str::from_utf8(bytes).map_err(|_| -500)?;
    let (headers, body) = text.split_once("\r\n\r\n").ok_or(-500)?;
    if headers.split_whitespace().nth(1) != Some("200") {
        return Err(-500);
    }
    body.trim().parse().map_err(|_| -500)
}

impl OsRuntime {
    pub fn drive_compiled_scope_os<F: FnMut(i64, i64, i64) -> [i64; 5]>(
        &mut self,
        deadline: Duration,
        tasks: &mut TaskPool,
        parent_pool: &mut StackPool,
        mut step: F,
    ) -> CompiledScopeOutcome {
        let started = Instant::now();
        let cmd = step(0, 0, 0);
        let mut out = CompiledScopeOutcome {
            value: Err(-103),
            elapsed_ms: 0,
            premature_reclaim_rejected: false,
            reclaim_after_ack: true,
            cancelled_child: None,
            cancelled_acked: 0,
            subpool_budgets: (0, 0),
            events: Vec::new(),
        };
        if cmd[0] != 3 {
            out.value = match cmd[0] {
                1 => Ok(cmd[1]),
                2 => Err(cmd[1]),
                _ => Err(-103),
            };
            return out;
        }
        let Some(deadline) = started.checked_add(deadline) else {
            out.value = Err(-408);
            return out;
        };
        let Ok(reactor) = Reactor::new() else {
            out.value = Err(-500);
            return out;
        };
        let (Ok(a), Ok(b)) = (usize::try_from(cmd[3]), usize::try_from(cmd[4])) else {
            out.value = Err(-101);
            return out;
        };
        if tasks.remaining() < 2
            || parent_pool
                .try_split("os_scope_a", a, "os_scope_b", b)
                .is_err()
        {
            out.value = Err(-101);
            return out;
        }
        out.subpool_budgets = (a, b);
        let slots = std::array::from_fn(|i| {
            tasks.try_spawn_slot().expect("two slots reserved");
            let request = Exchange::start(
                &reactor,
                self.base_addr,
                i,
                &format!("/item/{}", cmd[i + 1]),
                [a, b][i],
            );
            match request {
                Ok(exchange) => {
                    tasks.begin_io();
                    out.events
                        .push(format!("os_compiled_spawn child={i} arg={}", cmd[i + 1]));
                    Slot::Active(exchange)
                }
                Err(_) => Slot::Failed,
            }
        });
        Driver {
            slots,
            reactor,
            tasks,
            step,
            outcome: out,
        }
        .finish(started, deadline)
    }
}
