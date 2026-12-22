//! Native C ABI. Pointer ownership and lengths are specified in include/trout_rt.h.
mod memory;
mod scope;

use std::ffi::{CStr, c_char, c_int};
use std::io::{self, Write};

unsafe extern "C" {
    fn snprintf(buf: *mut c_char, len: usize, format: *const c_char, ...) -> c_int;
}

fn write_line(bytes: &[u8]) {
    let mut out = io::stdout().lock();
    if out
        .write_all(bytes)
        .and_then(|()| out.write_all(b"\n"))
        .is_err()
    {
        std::process::exit(1);
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn trout_rt_print_i64(value: i64) {
    if writeln!(io::stdout().lock(), "{value}").is_err() {
        std::process::exit(1);
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn trout_rt_print_f64(value: f64) {
    let mut buf = [0u8; 64];
    // SAFETY: snprintf receives the buffer's size and one double for the fixed %g conversion.
    let len = unsafe { snprintf(buf.as_mut_ptr().cast(), buf.len(), c"%.6g".as_ptr(), value) };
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

// Darwin's stack-check libcall takes its byte count in x9. The tail branch
// leaves SP and the caller's return address intact for the platform routine.
#[cfg(all(target_arch = "aarch64", target_os = "macos"))]
#[unsafe(naked)]
#[unsafe(no_mangle)]
pub extern "C" fn trout_rt_probe_stack(_bytes: u64) {
    core::arch::naked_asm!("mov x9, x0", "b ___chkstk_darwin");
}
