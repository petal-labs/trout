//! Value types for the native compiled-scope interface.
use crate::CompiledScopeOutcome;

#[repr(C)]
pub struct ScopeResult {
    tag: i64,
    value: i64,
}

impl ScopeResult {
    pub const INVALID: Self = Self { tag: 2, value: 0 };
}

impl From<CompiledScopeOutcome> for ScopeResult {
    fn from(outcome: CompiledScopeOutcome) -> Self {
        match outcome.value {
            Ok(value) => Self { tag: 0, value },
            Err(value) => Self { tag: 1, value },
        }
    }
}

#[repr(C)]
pub struct Child {
    delay_ms: u32,
    value: i64,
    is_error: u32,
    cancel_ms: u32,
}

impl Child {
    pub fn spec(self) -> Option<(u64, Result<i64, i64>, u64)> {
        let value = match self.is_error {
            0 => Ok(self.value),
            1 => Err(self.value),
            _ => return None,
        };
        Some((self.delay_ms.into(), value, self.cancel_ms.into()))
    }
}

use std::io::{self, Write};
pub fn write_line(bytes: &[u8]) {
    let mut out = io::stdout().lock();
    if out
        .write_all(bytes)
        .and_then(|()| out.write_all(b"\n"))
        .is_err()
    {
        std::process::exit(1);
    }
}

pub fn print_i64(value: i64) {
    if writeln!(io::stdout().lock(), "{value}").is_err() {
        std::process::exit(1);
    }
}
pub fn print_buffer(buf: &[u8], len: i32) {
    if let Some(bytes) = usize::try_from(len)
        .ok()
        .filter(|n| *n < buf.len())
        .and_then(|n| buf.get(..n))
    {
        write_line(bytes);
    } else {
        std::process::exit(1);
    }
}
pub fn trap(code: i64) -> ! {
    let reason = match code {
        100 => "assertion failed",
        101 => "FFI precondition (req) violated",
        102 => "FFI postcondition (ens) violated",
        103 => "invalid dyn Spec tag",
        104 => "stack pool exhausted (Box allocation)",
        _ => "runtime trap",
    };
    let _ = writeln!(io::stderr().lock(), "trout trap ({code}): {reason}");
    std::process::exit((code & 255) as i32);
}

use crate::{OsRuntime, SimRuntime, StackPool, TaskPool};
use std::net::{Ipv4Addr, SocketAddr};
use std::time::Duration;

pub fn sim(
    pool_bytes: usize,
    seed: u64,
    a: (u64, Result<i64, i64>, u64),
    b: (u64, Result<i64, i64>, u64),
    step: impl FnMut(i64, i64, i64) -> [i64; 5],
) -> ScopeResult {
    SimRuntime::seeded(seed)
        .drive_compiled_scope(
            &mut TaskPool::fixed(2),
            &mut StackPool::new(pool_bytes),
            [a, b],
            step,
        )
        .into()
}
pub fn os(
    pool_bytes: usize,
    ipv4: u32,
    port: u16,
    deadline_ms: u32,
    step: impl FnMut(i64, i64, i64) -> [i64; 5],
) -> ScopeResult {
    let addr = SocketAddr::from((Ipv4Addr::from(ipv4), port));
    OsRuntime::new(addr)
        .drive_compiled_scope_os(
            Duration::from_millis(deadline_ms.into()),
            &mut TaskPool::fixed(2),
            &mut StackPool::new(pool_bytes),
            step,
        )
        .into()
}
