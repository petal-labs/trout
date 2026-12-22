use std::net::{Ipv4Addr, SocketAddr};
use std::time::Duration;
use trout_runtime::{CompiledScopeOutcome, OsRuntime, SimRuntime, StackPool, TaskPool};

type Poll = unsafe extern "C" fn(*mut i64, i64, i64, i64, *mut i64);

#[repr(C)]
pub struct ScopeResult {
    tag: i64,
    value: i64,
}

impl ScopeResult {
    const INVALID: Self = Self { tag: 2, value: 0 };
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
    fn spec(self) -> Option<(u64, Result<i64, i64>, u64)> {
        let value = match self.is_error {
            0 => Ok(self.value),
            1 => Err(self.value),
            _ => return None,
        };
        Some((self.delay_ms.into(), value, self.cancel_ms.into()))
    }
}

// SAFETY contract of both exported drivers: frame is the exclusively borrowed, initialized
// frame of poll, which writes at most five output words and retains neither pointer.
unsafe fn step(poll: Poll, frame: *mut i64) -> impl FnMut(i64, i64, i64) -> [i64; 5] {
    move |event, child, value| {
        let mut out = [0; 5];
        // SAFETY: the synchronous callback obeys the caller's frame contract above.
        unsafe { poll(frame, event, child, value, out.as_mut_ptr()) }
        // PollCancelChild indexes the two runtime slots.
        if out[0] == 4 && !matches!(out[1], 0 | 1) {
            [2, -103, 0, 0, 0]
        } else {
            out
        }
    }
}

/// # Safety
/// A supplied poll/frame pair must obey the callback contract in trout_rt.h.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn trout_rt_drive_sim(
    poll: Option<Poll>,
    frame: *mut i64,
    pool_bytes: usize,
    seed: u64,
    first: Child,
    second: Child,
) -> ScopeResult {
    let (Some(poll), Some(a), Some(b)) = (poll, first.spec(), second.spec()) else {
        return ScopeResult::INVALID;
    };
    if frame.is_null() || !frame.is_aligned() {
        return ScopeResult::INVALID;
    }
    // SAFETY: the caller supplies the matching frame; the runtime calls poll synchronously.
    let step = unsafe { step(poll, frame) };
    SimRuntime::seeded(seed)
        .drive_compiled_scope(
            &mut TaskPool::fixed(2),
            &mut StackPool::new(pool_bytes),
            [a, b],
            step,
        )
        .into()
}

/// # Safety
/// A supplied poll/frame pair must obey the callback contract in trout_rt.h.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn trout_rt_drive_os(
    poll: Option<Poll>,
    frame: *mut i64,
    pool_bytes: usize,
    ipv4: u32,
    port: u16,
    deadline_ms: u32,
) -> ScopeResult {
    let Some(poll) = poll else {
        return ScopeResult::INVALID;
    };
    if frame.is_null() || !frame.is_aligned() {
        return ScopeResult::INVALID;
    }
    // SAFETY: the caller supplies the matching frame; the runtime calls poll synchronously.
    let step = unsafe { step(poll, frame) };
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
