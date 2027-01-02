//! Unbuffered scalar output without Rust formatting or host services.
#[cfg(windows)]
#[path = "console/windows.rs"]
mod windows;
#[cfg(not(windows))]
use std::ffi::c_void;
#[cfg(unix)]
use std::sync::atomic::{AtomicU8, Ordering};
#[cfg(windows)]
use windows::{leave, stderr, stdout};

#[cfg(not(any(unix, windows, target_os = "wasi")))]
compile_error!("the console runtime needs POSIX, Win32 or wasi-libc");

/// `struct iovec`, laid out identically on Linux, macOS and wasi-libc.
#[cfg(not(windows))]
#[repr(C)]
struct IoVec {
    base: *const c_void,
    len: usize,
}

// errno: `__error` on macOS/iOS/FreeBSD; `__errno_location` on glibc, musl and wasi-libc.
#[cfg(not(windows))]
unsafe extern "C" {
    fn writev(fd: i32, iov: *const IoVec, count: i32) -> isize;
    fn write(fd: i32, buf: *const c_void, len: usize) -> isize;
    fn exit(code: i32) -> !;
    #[cfg(unix)]
    fn signal(sig: i32, handler: usize) -> usize;
    #[cfg(any(target_os = "macos", target_os = "ios", target_os = "freebsd"))]
    fn __error() -> *mut i32;
    #[cfg(not(any(windows, target_os = "macos", target_os = "ios", target_os = "freebsd")))]
    fn __errno_location() -> *mut i32;
}

#[cfg(not(windows))]
const EINTR: i32 = 4;
#[cfg(unix)]
const SIGPIPE: i32 = 13;
#[cfg(unix)]
const SIG_ERR: usize = usize::MAX;

/// Leave the process with `code`, flushing nothing: console output is unbuffered.
#[cfg(not(windows))]
fn leave(code: i32) -> ! {
    // SAFETY: `exit` takes any status and does not return.
    unsafe { exit(code) }
}

#[cfg(not(windows))]
fn last_errno() -> i32 {
    // SAFETY: the C library returns a valid thread-local errno slot on these targets.
    #[cfg(any(target_os = "macos", target_os = "ios", target_os = "freebsd"))]
    return unsafe { *__error() };
    // SAFETY: as above.
    #[cfg(not(any(windows, target_os = "macos", target_os = "ios", target_os = "freebsd")))]
    return unsafe { *__errno_location() };
}

#[cfg(unix)]
extern "C" fn ignore_sigpipe(_sig: i32) {}

/// Make a write to a closed pipe return EPIPE instead of killing the process.
///
/// A Trout executable enters through C main, bypassing Rust's startup. The
/// disposition is a caught no-op handler, not SIG_IGN: a caught disposition
/// resets to the default across exec, so spawned children are unaffected. It
/// replaces whatever was installed before, unconditionally: the I/O runtime's
/// own SIGPIPE registration only needs the signal to be caught, and if it
/// registers later it chains to this handler. An atomic state machine (0 = not
/// started, 1 = installing, 2 = done) makes concurrent callers wait until the
/// handler is in place; unlike `Once` it has no poisoning path, so no code that
/// can panic is reachable from console output.
#[cfg(unix)]
fn catch_sigpipe() {
    static STATE: AtomicU8 = AtomicU8::new(0);
    if STATE
        .compare_exchange(0, 1, Ordering::Acquire, Ordering::Acquire)
        .is_ok()
    {
        // SAFETY: `signal` is given a valid signal number and an `extern "C" fn(i32)`
        // handler that does nothing, which is async-signal-safe.
        let previous = unsafe { signal(SIGPIPE, ignore_sigpipe as extern "C" fn(i32) as usize) };
        if previous == SIG_ERR {
            // `leave` never returns, so waiting callers cannot spin forever.
            leave(1);
        }
        STATE.store(2, Ordering::Release);
    } else {
        while STATE.load(Ordering::Acquire) != 2 {
            core::hint::spin_loop();
        }
    }
}

#[cfg(not(unix))]
fn catch_sigpipe() {}

/// The bytes after the first `n`, or exit 1 if `n` exceeds the length (which a
/// correct `write` never reports). Unlike `&bytes[n..]` it cannot panic.
fn advance(bytes: &[u8], n: usize) -> &[u8] {
    match bytes.get(n..) {
        Some(rest) => rest,
        None => leave(1),
    }
}

/// Store `byte` at `buf[at]`, or exit 1 when `at` is out of range. Cannot panic.
fn put(buf: &mut [u8], at: usize, byte: u8) {
    match buf.get_mut(at) {
        Some(slot) => *slot = byte,
        None => leave(1),
    }
}

#[cfg(not(windows))]
/// Write every byte to stdout, retrying EINTR and short writes; any other error exits 1.
fn stdout(mut bytes: &[u8]) {
    while !bytes.is_empty() {
        // SAFETY: `bytes` is a live slice, so the pointer is readable for its length.
        let n = unsafe { write(1, bytes.as_ptr().cast(), bytes.len()) };
        if n > 0 {
            bytes = advance(bytes, n as usize);
        } else if n == 0 || last_errno() != EINTR {
            leave(1);
        }
    }
}

/// Use a single write for short lines, including when redirected to a pipe.
pub fn write_line(bytes: &[u8]) {
    catch_sigpipe();
    let mut line = [0u8; 512];
    if bytes.len() < line.len() {
        // SAFETY: `bytes.len() < line.len()`, so the copy stays inside `line`, and a
        // live `&[u8]` cannot overlap the local array.
        unsafe { core::ptr::copy_nonoverlapping(bytes.as_ptr(), line.as_mut_ptr(), bytes.len()) };
        put(&mut line, bytes.len(), b'\n');
        // SAFETY: `bytes.len() + 1 <= line.len()`, so the pointer and length are in bounds.
        let out = unsafe { core::slice::from_raw_parts(line.as_ptr(), bytes.len() + 1) };
        stdout(out);
        return;
    }
    #[cfg(windows)]
    {
        stdout(bytes);
        stdout(b"\n");
    }
    #[cfg(not(windows))]
    {
        let iov = [
            IoVec {
                base: bytes.as_ptr().cast(),
                len: bytes.len(),
            },
            IoVec {
                base: b"\n".as_ptr().cast(),
                len: 1,
            },
        ];
        let written = loop {
            // SAFETY: both iovecs describe live, readable slices for the whole call.
            let n = unsafe { writev(1, iov.as_ptr(), 2) };
            if n >= 0 {
                break n as usize;
            }
            if last_errno() != EINTR {
                leave(1);
            }
        };
        if written < bytes.len() {
            stdout(advance(bytes, written));
            stdout(b"\n");
        } else if written == bytes.len() {
            stdout(b"\n");
        }
    }
}

/// Fill `buf` from the end with the decimal digits of `rest`, returning the
/// index of the first digit.
fn digits_into(buf: &mut [u8], mut at: usize, mut rest: u64) -> usize {
    loop {
        at = at.wrapping_sub(1);
        put(buf, at, b'0' + (rest % 10) as u8);
        rest /= 10;
        if rest == 0 {
            return at;
        }
    }
}

/// Decimal digits of `value` (with `-` for negatives) followed by a newline.
pub fn print_i64(value: i64) {
    let mut buf = [0u8; 21];
    let mut at = buf.len() - 1;
    put(&mut buf, at, b'\n');
    at = digits_into(&mut buf, at, value.unsigned_abs());
    if value < 0 {
        at = at.wrapping_sub(1);
        put(&mut buf, at, b'-');
    }
    catch_sigpipe();
    stdout(advance(&buf, at));
}

/// Write `trout trap (<code>): <reason>` and a newline to stderr, then exit.
pub fn trap(code: i64) -> ! {
    let reason = match code {
        100 => "assertion failed",
        101 => "FFI precondition (req) violated",
        102 => "FFI postcondition (ens) violated",
        103 => "invalid dyn Spec tag",
        104 => "stack pool exhausted (Box or async `dyn` call)",
        108 => "no match arm matched",
        _ => "runtime trap",
    };
    let mut digits = [0u8; 20];
    let end = digits.len();
    let at = digits_into(&mut digits, end, code.unsigned_abs());
    let mut line = [0u8; 96];
    let mut len = 0usize;
    let mut push = |bytes: &[u8]| {
        if bytes.len() > line.len().wrapping_sub(len) {
            leave((code & 255) as i32);
        }
        // SAFETY: the check above guarantees `len + bytes.len() <= line.len()`, and a
        // live `&[u8]` cannot overlap the local array.
        unsafe {
            core::ptr::copy_nonoverlapping(bytes.as_ptr(), line.as_mut_ptr().add(len), bytes.len())
        };
        len += bytes.len();
    };
    push(b"trout trap (");
    if code < 0 {
        push(b"-");
    }
    push(advance(&digits, at));
    push(b"): ");
    push(reason.as_bytes());
    push(b"\n");
    // SAFETY: `push` keeps `len <= line.len()`.
    let out = unsafe { core::slice::from_raw_parts(line.as_ptr(), len) };
    #[cfg(windows)]
    stderr(out);
    #[cfg(not(windows))]
    let mut out = out;
    #[cfg(not(windows))]
    while !out.is_empty() {
        // SAFETY: `out` is a live slice, so the pointer is readable for its length.
        let n = unsafe { write(2, out.as_ptr().cast(), out.len()) };
        if n > 0 {
            out = advance(out, n as usize);
        } else if n == 0 || last_errno() != EINTR {
            break;
        }
    }
    leave((code & 255) as i32)
}

// The C-ABI entry points that console-only programs reach live in this module so
// that rustc places them in the same codegen unit as the code above. An ELF
// linker extracts whole archive members, so sharing a unit with unrelated
// entry points (for example `trout_rt_print_f64`) would pull in the host
// services and std's panic and backtrace code through that unit's references.
forward!(trout_rt_print_i64(value: i64) -> () = print_i64);
forward!(trout_rt_trap(code: i64) -> ! = trap);

/// # Safety
/// A non-null pointer must refer to a readable NUL-terminated string for this call.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn trout_rt_print_str(text: *const std::ffi::c_char) {
    if text.is_null() {
        trap(100);
    }
    // SAFETY: the caller supplies a terminated string, and the borrow ends before returning.
    write_line(unsafe { std::ffi::CStr::from_ptr(text) }.to_bytes());
}

/// # Safety
/// For positive lengths, data must reference that many readable bytes for the call.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn trout_rt_print_bytes(data: *const u8, len: i64) {
    // SAFETY: the caller guarantees the lifetime and extent of this borrow.
    write_line(unsafe { crate::bytes::byte_slice(data, len) });
}
