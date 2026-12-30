type Poll = unsafe extern "C" fn(*mut i64, i64, i64, i64, *mut i64);
use trout_runtime::compiled_abi::{self, Child, ScopeResult};
// SAFETY contract of both exported drivers: frame is the exclusively borrowed, initialized
// frame of poll, which writes at most five output words and retains neither pointer.
unsafe fn step(
    poll: Option<Poll>,
    frame: *mut i64,
) -> Option<impl FnMut(i64, i64, i64) -> [i64; 5]> {
    let poll = poll.filter(|_| !frame.is_null() && frame.is_aligned())?;
    Some(move |event, child, value| {
        let mut out = [0; 5];
        // SAFETY: the synchronous callback obeys the caller's frame contract above.
        unsafe { poll(frame, event, child, value, out.as_mut_ptr()) }
        compiled_abi::poll_result(out)
    })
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
    // SAFETY: the caller supplies the matching frame; the runtime calls poll synchronously.
    compiled_abi::sim_driver(pool_bytes, seed, first, second, unsafe {
        step(poll, frame)
    })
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
    // SAFETY: the caller supplies the matching frame; the runtime calls poll synchronously.
    unsafe { step(poll, frame) }.map_or(ScopeResult::INVALID, |step| {
        compiled_abi::os(pool_bytes, ipv4, port, deadline_ms, step)
    })
}
#[unsafe(no_mangle)]
pub extern "C" fn trout_rt_thread_pair(
    a: Option<extern "C" fn(*mut i64)>,
    x: *mut i64,
    b: Option<extern "C" fn(*mut i64)>,
    y: *mut i64,
) -> i64 {
    trout_runtime::threads::pair(a, x.expose_provenance(), b, y.expose_provenance())
}
#[unsafe(no_mangle)]
pub extern "C" fn trout_rt_executor_submit(
    exec_id: i64,
    slot_id: i64,
    func: Option<extern "C" fn(*mut i64, i64) -> i64>,
    frame: *mut i64,
) -> i64 {
    trout_runtime::threads::executor_submit(exec_id, slot_id, func, frame.expose_provenance())
}
