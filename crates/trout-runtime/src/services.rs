//! Per-process clock, entropy, socket operations and ordered simulator trace.
use crate::{
    SimRng,
    network::Network,
    scheduler::{Scope, Wait},
    standard_io::Op,
};
use std::io;

#[derive(Debug)]
enum Clock {
    Sim,
    #[cfg(not(all(target_family = "wasm", target_os = "unknown")))]
    Host(std::time::Instant),
    #[cfg(all(target_family = "wasm", target_os = "unknown"))]
    Unavailable,
}

#[derive(Debug)]
pub(crate) struct Services {
    clock: Clock,
    pub now_ms: u64,
    pub rng: SimRng,
    pub trace: Vec<String>,
    pub net: Network,
    pub next_id: i64,
    pub scope: Option<Scope>,
    timeout: i64,
}
impl Default for Services {
    fn default() -> Self {
        Self {
            #[cfg(not(all(target_family = "wasm", target_os = "unknown")))]
            clock: Clock::Host(std::time::Instant::now()),
            #[cfg(all(target_family = "wasm", target_os = "unknown"))]
            clock: Clock::Unavailable,
            ..Self::seeded(0)
        }
    }
}
impl Services {
    pub fn seeded(seed: u64) -> Self {
        Self {
            clock: Clock::Sim,
            now_ms: 0,
            rng: SimRng::seeded(seed),
            trace: Vec::new(),
            net: Network::default(),
            next_id: 0,
            scope: None,
            timeout: 0,
        }
    }
    pub fn is_sim(&self) -> bool {
        matches!(self.clock, Clock::Sim)
    }
    pub fn record(&mut self, event: impl FnOnce() -> String) {
        if self.is_sim() {
            self.trace.push(format!("{} {}", self.now_ms, event()));
        }
    }
    pub fn millis(&self) -> i64 {
        match self.clock {
            Clock::Sim => self.now_ms.min(i64::MAX as u64) as i64,
            #[cfg(not(all(target_family = "wasm", target_os = "unknown")))]
            Clock::Host(at) => at.elapsed().as_millis().min(i64::MAX as u128) as i64,
            #[cfg(all(target_family = "wasm", target_os = "unknown"))]
            Clock::Unavailable => -1,
        }
    }
    pub fn clock_now(&mut self) -> i64 {
        let now = self.millis();
        self.record(|| format!("clock.now {now}"));
        now
    }
    pub fn sleep(&mut self, ms: i64) -> i64 {
        self.drive(Op::ClockSleep, 0, ms, |this, w| {
            if this.millis() >= w.deadline {
                Ok(0)
            } else {
                Err(io::ErrorKind::WouldBlock.into())
            }
        })
    }
    pub fn random(&mut self, buf: &mut [u8]) -> i64 {
        if self.is_sim() {
            for chunk in buf.chunks_mut(8) {
                chunk.copy_from_slice(&self.rng.next_u64().to_le_bytes()[..chunk.len()]);
            }
            self.record(|| {
                format!(
                    "rand.fill {} {}",
                    buf.len(),
                    trout_kernel::sha256_prefixed(buf)
                )
            });
        } else {
            #[cfg(target_family = "wasm")]
            return -1;
            #[cfg(not(target_family = "wasm"))]
            {
                use std::{fs::File, io::Read};
                if File::open("/dev/urandom")
                    .and_then(|mut f| f.read_exact(buf))
                    .is_err()
                {
                    return -1;
                }
            }
        }
        buf.len() as i64
    }
    pub fn new_id(&mut self) -> Option<i64> {
        self.next_id = self.next_id.checked_add(1)?;
        Some(self.next_id)
    }
    pub fn close(&mut self, id: i64) -> i64 {
        let ok = self.net.close(id);
        if ok && let Some(scope) = &mut self.scope {
            scope.released(id);
        }
        self.record(|| format!("net.close {id} {ok}"));
        if ok { 0 } else { -1 }
    }
    fn operation_timeout(&self, op: Op) -> i64 {
        if op.can_suspend() {
            self.scope.as_ref().map_or(self.timeout, Scope::timeout)
        } else {
            0
        }
    }
    pub fn input(&mut self, op: Op, buf: &[u8], arg: i64, owner: usize) -> i64 {
        if op == Op::NetTimeout {
            if arg < 0 {
                return -1;
            }
            if let Some(scope) = &mut self.scope {
                scope.set_timeout(arg);
            } else {
                self.timeout = arg;
            }
            return 0;
        }
        if op == Op::NetClose {
            return self.close(arg);
        }
        let result = self.drive(op, arg, self.operation_timeout(op), |s, w| {
            s.try_input(op, buf, arg, owner, w)
        });
        if result >= 0
            && matches!(
                op,
                Op::NetListen | Op::NetUdpBind | Op::NetConnect | Op::NetAccept
            )
            && let Some(scope) = &mut self.scope
        {
            scope.acquired(result);
        }
        if result != crate::standard_io::IO_PENDING {
            self.record(|| {
                format!(
                    "net.input {op:?} {arg} {}",
                    trout_kernel::sha256_prefixed(buf)
                )
            });
        }
        result
    }
    fn try_input(
        &mut self,
        op: Op,
        buf: &[u8],
        arg: i64,
        owner: usize,
        w: &mut Wait,
    ) -> io::Result<i64> {
        let sim = self.is_sim();
        match op {
            Op::NetListen | Op::NetUdpBind => {
                let id = self.new_id().ok_or(io::ErrorKind::OutOfMemory)?;
                self.net.bind(op, buf, sim, owner, id)
            }
            Op::NetConnect => {
                let id = match w.connecting {
                    Some(id) => id,
                    None => self.new_id().ok_or(io::ErrorKind::OutOfMemory)?,
                };
                self.net.connect(buf, sim, owner, id, &mut w.connecting)
            }
            Op::NetAccept => {
                let id = self
                    .next_id
                    .checked_add(1)
                    .ok_or(io::ErrorKind::OutOfMemory)?;
                let accepted = self.net.accept(arg, owner, id)?;
                self.next_id = id;
                Ok(accepted)
            }
            Op::NetSend | Op::NetSendTo => self.net.send(op, arg, buf).map(|n| n as i64),
            Op::NetTarget => self.net.target(arg, buf),
            Op::NetFault => self.net.inject(buf, sim),
            _ => Err(io::ErrorKind::InvalidInput.into()),
        }
    }
    pub fn output(&mut self, op: Op, buf: &mut [u8], arg: i64) -> i64 {
        let result = self.drive(op, arg, self.operation_timeout(op), |s, _| {
            let count = match op {
                Op::NetRecv | Op::NetRecvFrom => s.net.recv(op, arg, buf),
                Op::NetLocal | Op::NetPeer => s.net.endpoint(arg, op == Op::NetPeer, buf),
                _ => Err(io::ErrorKind::InvalidInput.into()),
            }?;
            Ok(count as i64)
        });
        if result >= 0 {
            self.record(|| {
                format!(
                    "net.recv {arg} {result} {}",
                    trout_kernel::sha256_prefixed(&buf[..result as usize])
                )
            });
        }
        result
    }
    fn drive(
        &mut self,
        op: Op,
        arg: i64,
        timeout: i64,
        mut attempt: impl FnMut(&mut Self, &mut Wait) -> io::Result<i64>,
    ) -> i64 {
        let previous = self.current_wait();
        let mut wait = match previous {
            Some(w) => w,
            None => {
                let Some(deadline) = self.millis().checked_add(timeout).filter(|_| timeout >= 0)
                else {
                    return -1;
                };
                Wait {
                    deadline,
                    op,
                    id: arg,
                    connecting: None,
                }
            }
        };
        let result = loop {
            match attempt(self, &mut wait) {
                Ok(n) => break n,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                    if self.millis() >= wait.deadline {
                        break -3;
                    }
                    if self.suspend(wait) {
                        return crate::standard_io::IO_PENDING;
                    }
                    if self.wait_for(&[wait]).is_err() {
                        break -1;
                    }
                }
                Err(_) => break -1,
            }
        };
        if result < 0
            && let Some(id) = wait.connecting
        {
            self.close(id);
        }
        if previous.is_some() {
            self.ack();
        }
        self.record(|| {
            format!(
                "{} {arg} {timeout} {result}",
                if op == Op::ClockSleep {
                    "clock.sleep".into()
                } else {
                    format!("net.{op:?}")
                }
            )
        });
        result
    }
}
