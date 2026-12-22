//! Native C ABI. Pointer ownership and lengths are specified in include/trout_rt.h.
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
/// For positive lengths, words must reference that many initialized, aligned i64s.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn trout_rt_print_bytes(words: *const i64, len: i64) {
    if len == 0 {
        return write_line(b"");
    }
    let Ok(count) = usize::try_from(len) else {
        trout_rt_trap(100)
    };
    if words.is_null() || !words.is_aligned() || count > isize::MAX as usize / size_of::<i64>() {
        trout_rt_trap(100);
    }
    // SAFETY: the caller owns this readable word slice for this call; its size was checked above.
    let words = unsafe { std::slice::from_raw_parts(words, count) };
    let mut out = io::stdout().lock();
    const CHUNK_BYTES: usize = 256;
    let mut bytes = [0u8; CHUNK_BYTES];
    for chunk in words.chunks(CHUNK_BYTES) {
        for (dst, word) in bytes.iter_mut().zip(chunk) {
            *dst = *word as u8;
        }
        if out.write_all(&bytes[..chunk.len()]).is_err() {
            std::process::exit(1);
        }
    }
    if out.write_all(b"\n").is_err() {
        std::process::exit(1);
    }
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
