//! Native C ABI. Pointer ownership and lengths are specified in include/trout_rt.h.
mod memory;
mod scope;

use std::ffi::{CStr, c_char, c_int};
use trout_runtime::compiled_abi::{self, write_line};

unsafe extern "C" {
    fn snprintf(buf: *mut c_char, len: usize, format: *const c_char, ...) -> c_int;
}

#[unsafe(no_mangle)]
pub extern "C" fn trout_rt_print_i64(value: i64) {
    compiled_abi::print_i64(value);
}

#[unsafe(no_mangle)]
pub extern "C" fn trout_rt_print_f64(value: f64) {
    let mut buf = [0u8; 64];
    // SAFETY: snprintf receives the buffer's size and one double for the fixed %g conversion.
    let len = unsafe { snprintf(buf.as_mut_ptr().cast(), buf.len(), c"%.6g".as_ptr(), value) };
    compiled_abi::print_buffer(&buf, len);
}

/// # Safety
/// A non-null pointer must refer to a readable NUL-terminated string for this call.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn trout_rt_print_str(text: *const c_char) {
    if text.is_null() {
        trout_rt_trap(100);
    }
    // SAFETY: the caller supplies a terminated string, and the borrow ends before returning.
    write_line(unsafe { CStr::from_ptr(text) }.to_bytes());
}

/// # Safety
/// For positive lengths, data must reference that many readable bytes for the call.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn trout_rt_print_bytes(data: *const u8, len: i64) {
    // SAFETY: the caller guarantees the lifetime and extent of this borrow.
    write_line(unsafe { byte_slice(data, len) });
}

/// # Safety
/// The input follows the same readable byte-slice contract as trout_rt_print_bytes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn trout_rt_utf8(data: *const u8, len: i64) -> i64 {
    // SAFETY: this call only reads the caller-owned slice.
    std::str::from_utf8(unsafe { byte_slice(data, len) })
        .is_ok()
        .into()
}

unsafe fn byte_slice<'a>(data: *const u8, len: i64) -> &'a [u8] {
    if len == 0 {
        return &[];
    }
    if data.is_null() || len < 0 {
        trout_rt_trap(100);
    }
    // SAFETY: the caller guarantees len initialized bytes, and len fits isize on supported targets.
    unsafe { std::slice::from_raw_parts(data, len as usize) }
}

#[unsafe(no_mangle)]
pub extern "C" fn trout_rt_trap(code: i64) -> ! {
    compiled_abi::trap(code)
}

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

use trout_runtime::standard_io::{ReplayResult, process};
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
    } else if len < 0 || data.is_null() {
        return -1;
    } else {
        // SAFETY: lowering accepts only a live mutable Bytes view of this extent.
        unsafe { std::slice::from_raw_parts_mut(data, len as usize) }
    };
    process(|p| p.output(op, buf, arg))
}
#[unsafe(no_mangle)]
pub extern "C" fn trout_rt_release_files(owner: *const u8, extent: usize) {
    process(|p| p.release(owner as usize, extent));
}

#[unsafe(no_mangle)]
pub extern "C" fn trout_rt_sim_run(seed: u64, test: extern "C" fn() -> i64) -> ReplayResult {
    trout_runtime::standard_io::replay(seed, test)
}

#[unsafe(no_mangle)]
pub extern "C" fn trout_rt_print_sim_trace() {
    trout_runtime::standard_io::print_trace()
}
