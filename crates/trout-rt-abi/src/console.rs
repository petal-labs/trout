//! Console output through the C library's `write`, with no Rust formatting or
//! `std::io` machinery, so a program that only prints links almost no runtime.
use std::ffi::c_void;
use std::sync::atomic::{AtomicBool, Ordering};

unsafe extern "C" {
    fn write(fd: i32, buf: *const c_void, len: usize) -> isize;
    fn exit(code: i32) -> !;
    #[cfg(unix)]
    fn signal(sig: i32, handler: usize) -> usize;
    #[cfg(any(target_os = "macos", target_os = "ios", target_os = "freebsd"))]
    fn __error() -> *mut i32;
    #[cfg(not(any(windows, target_os = "macos", target_os = "ios", target_os = "freebsd")))]
    fn __errno_location() -> *mut i32;
}

const EINTR: i32 = 4;
#[cfg(unix)]
const SIGPIPE: i32 = 13;
#[cfg(unix)]
const SIG_ERR: usize = usize::MAX;

/// Leave the process with `code`, flushing nothing: console output is unbuffered.
fn leave(code: i32) -> ! {
    // SAFETY: `exit` takes any status and does not return.
    unsafe { exit(code) }
}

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
/// resets to the default across exec, so spawned children are unaffected. A
/// handler another component already installed is left in place; it also makes
/// writes return EPIPE.
#[cfg(unix)]
fn catch_sigpipe() {
    static DONE: AtomicBool = AtomicBool::new(false);
    if DONE.swap(true, Ordering::Relaxed) {
        return;
    }
    // SAFETY: `signal` is given a valid signal number and an `extern "C" fn(i32)`
    // handler that does nothing, which is async-signal-safe.
    let previous = unsafe { signal(SIGPIPE, ignore_sigpipe as extern "C" fn(i32) as usize) };
    if previous == SIG_ERR {
        leave(1);
    }
    // Default (0) and ignored (1) are replaced; any real handler is restored.
    if previous > 1 && previous != ignore_sigpipe as extern "C" fn(i32) as usize {
        // SAFETY: `previous` is the handler `signal` just reported for SIGPIPE.
        unsafe { signal(SIGPIPE, previous) };
    }
}

#[cfg(not(unix))]
fn catch_sigpipe() {}

/// Write every byte to `fd`, retrying EINTR and short writes; any other error exits 1.
fn write_all(fd: i32, mut bytes: &[u8]) {
    while !bytes.is_empty() {
        // SAFETY: `bytes` is a live slice, so the pointer is readable for its length.
        let n = unsafe { write(fd, bytes.as_ptr().cast(), bytes.len()) };
        if n > 0 {
            bytes = &bytes[n as usize..];
        } else if n == 0 || last_errno() != EINTR {
            leave(1);
        }
    }
}

/// The bytes followed by a newline on stdout.
pub fn write_line(bytes: &[u8]) {
    catch_sigpipe();
    write_all(1, bytes);
    write_all(1, b"\n");
}

/// Decimal digits of `value` (with `-` for negatives) followed by a newline.
pub fn print_i64(value: i64) {
    let mut buf = [0u8; 21];
    let mut at = buf.len() - 1;
    buf[at] = b'\n';
    let mut rest = value.unsigned_abs();
    loop {
        at -= 1;
        buf[at] = b'0' + (rest % 10) as u8;
        rest /= 10;
        if rest == 0 {
            break;
        }
    }
    if value < 0 {
        at -= 1;
        buf[at] = b'-';
    }
    catch_sigpipe();
    write_all(1, &buf[at..]);
}

/// Write `trout trap (<code>): <reason>` and a newline to stderr, then exit.
pub fn trap(code: i64) -> ! {
    let reason = match code {
        100 => "assertion failed",
        101 => "FFI precondition (req) violated",
        102 => "FFI postcondition (ens) violated",
        103 => "invalid dyn Spec tag",
        104 => "stack pool exhausted (Box allocation)",
        _ => "runtime trap",
    };
    let mut digits = [0u8; 20];
    let mut at = digits.len();
    let mut rest = code.unsigned_abs();
    loop {
        at -= 1;
        digits[at] = b'0' + (rest % 10) as u8;
        rest /= 10;
        if rest == 0 {
            break;
        }
    }
    let mut line = [0u8; 96];
    let mut len = 0;
    let mut push = |bytes: &[u8]| {
        line[len..len + bytes.len()].copy_from_slice(bytes);
        len += bytes.len();
    };
    push(b"trout trap (");
    if code < 0 {
        push(b"-");
    }
    push(&digits[at..]);
    push(b"): ");
    push(reason.as_bytes());
    push(b"\n");
    let mut out: &[u8] = &line[..len];
    while !out.is_empty() {
        // SAFETY: `out` is a live slice, so the pointer is readable for its length.
        let n = unsafe { write(2, out.as_ptr().cast(), out.len()) };
        if n > 0 {
            out = &out[n as usize..];
        } else if n == 0 || last_errno() != EINTR {
            break;
        }
    }
    leave((code & 255) as i32)
}
