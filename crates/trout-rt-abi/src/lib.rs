//! Native C ABI. Pointer ownership and lengths are specified in include/trout_rt.h.
mod memory;
mod scalar;
mod scope;
pub use scalar::*;
use trout_runtime::standard_io::{ReplayResult, process};

// Darwin's stack-check libcall takes its byte count in x9. The tail branch
// leaves SP and the caller's return address intact for the platform routine.
#[cfg(all(target_arch = "aarch64", target_os = "macos"))]
#[unsafe(naked)]
#[unsafe(no_mangle)]
pub extern "C" fn trout_rt_probe_stack(_bytes: u64) {
    core::arch::naked_asm!("mov x9, x0", "b ___chkstk_darwin");
}

#[unsafe(no_mangle)]
pub extern "C" fn trout_rt_float(op: i64, a: f64, b: f64, c: f64) -> f64 {
    trout_runtime::standard::float(op, a, b, c)
}

/// # Safety
/// The buffer must contain len readable bytes. The owner is an opaque identity.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn trout_rt_input(
    op: i64,
    data: *const u8,
    len: i64,
    arg: i64,
    owner: *const u8,
) -> i64 {
    // SAFETY: the validated view is borrowed only for this synchronous dispatch.
    let buf = unsafe { byte_slice(data, len) };
    process(|p| p.input(op, buf, arg, owner as usize))
}
/// # Safety
/// The caller grants exclusive access to len initialized writable bytes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn trout_rt_output(op: i64, data: *mut u8, len: i64, arg: i64) -> i64 {
    let buf = if len == 0 {
        &mut []
    } else if !(0..=isize::MAX as i64).contains(&len) || data.is_null() {
        return -1;
    } else {
        // SAFETY: lowering accepts only a live mutable Bytes view of this extent.
        unsafe { std::slice::from_raw_parts_mut(data, len as usize) }
    };
    process(|p| p.output(op, buf, arg))
}
#[unsafe(no_mangle)]
pub extern "C" fn trout_rt_release_files(owner: *const u8, extent: i64) {
    process(|p| p.release(owner as usize, usize::try_from(extent).unwrap_or(0)));
}

#[unsafe(no_mangle)]
pub extern "C" fn trout_rt_sim_run(seed: u64, test: extern "C" fn() -> i64) -> ReplayResult {
    trout_runtime::standard_io::replay(seed, test)
}

#[unsafe(no_mangle)]
pub extern "C" fn trout_rt_print_sim_trace() {
    trout_runtime::standard_io::print_trace()
}
