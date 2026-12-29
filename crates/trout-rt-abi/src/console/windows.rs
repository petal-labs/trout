//! Keep the scalar print path independent of the CRT's text mode, Rust formatting
//! and host services. The process owns the standard handles, never this module.
use std::ffi::c_void;
use std::ptr;

type Handle = *mut c_void;
const STD_OUTPUT_HANDLE: u32 = -11i32 as u32;
const STD_ERROR_HANDLE: u32 = -12i32 as u32;
const CP_UTF8: u32 = 65001;

#[link(name = "kernel32")]
unsafe extern "system" {
    fn GetStdHandle(which: u32) -> Handle;
    fn GetConsoleMode(handle: Handle, mode: *mut u32) -> i32;
    fn WriteFile(
        handle: Handle,
        bytes: *const u8,
        n: u32,
        written: *mut u32,
        overlapped: *mut c_void,
    ) -> i32;
    fn WriteConsoleW(
        handle: Handle,
        text: *const u16,
        n: u32,
        written: *mut u32,
        reserved: *mut c_void,
    ) -> i32;
    fn MultiByteToWideChar(
        cp: u32,
        flags: u32,
        src: *const u8,
        n: i32,
        dst: *mut u16,
        capacity: i32,
    ) -> i32;
    fn ExitProcess(code: u32) -> !;
}

pub(super) fn leave(code: i32) -> ! {
    // SAFETY: ExitProcess accepts any DWORD and never returns.
    unsafe { ExitProcess(code as u32) }
}

// The callback counts bytes for WriteFile and UTF-16 code units for WriteConsoleW.
// A zero or impossible count must terminate even if the driver reports success.
fn drain<T>(mut rest: &[T], mut write: impl FnMut(&[T]) -> u32) -> bool {
    while !rest.is_empty() {
        let count = write(rest) as usize;
        let Some(tail) = rest.get(count..) else {
            return false;
        };
        if count == 0 {
            return false;
        }
        rest = tail;
    }
    true
}

fn console(handle: Handle, mut bytes: &[u8]) -> bool {
    let mut wide = [0u16; 1024];
    while !bytes.is_empty() {
        let mut n = bytes.len().min(wide.len());
        // Do not split a UTF-8 scalar at a conversion boundary. Windows replaces
        // malformed sequences for display only. Redirected bytes bypass conversion.
        for _ in 0..3 {
            if !bytes.get(n).is_some_and(|b| b & 0xc0 == 0x80) {
                break;
            }
            n -= 1;
        }
        // SAFETY: n is positive and bounded by both arrays. Explicit lengths
        // preserve NULs. Windows returns the number of initialized UTF-16 units.
        let count = unsafe {
            MultiByteToWideChar(
                CP_UTF8,
                0,
                bytes.as_ptr(),
                n as i32,
                wide.as_mut_ptr(),
                wide.len() as i32,
            )
        };
        let Some(units) = wide.get(..count as usize) else {
            return false;
        };
        if units.is_empty()
            || !drain(units, |part| {
                let mut written = 0;
                // SAFETY: synchronous write of at most 1024 live UTF-16 units.
                if unsafe {
                    WriteConsoleW(
                        handle,
                        part.as_ptr(),
                        part.len() as u32,
                        &mut written,
                        ptr::null_mut(),
                    ) != 0
                } {
                    written
                } else {
                    0
                }
            })
        {
            return false;
        }
        bytes = super::advance(bytes, n);
    }
    true
}

fn send(which: u32, bytes: &[u8]) -> bool {
    // SAFETY: a standard handle selector requests a borrowed process handle.
    let handle = unsafe { GetStdHandle(which) };
    if handle.is_null() || handle.addr() == usize::MAX {
        return false;
    }
    let mut mode = 0;
    // SAFETY: mode is writable. Files and pipes fail this query.
    if unsafe { GetConsoleMode(handle, &mut mode) } != 0 {
        return console(handle, bytes);
    }
    drain(bytes, |part| {
        let mut written = 0;
        let n = part.len().min(64 * 1024) as u32;
        // SAFETY: the handle is borrowed for a synchronous operation, and part
        // remains readable for all n requested bytes until WriteFile returns.
        if unsafe { WriteFile(handle, part.as_ptr(), n, &mut written, ptr::null_mut()) } != 0 {
            written
        } else {
            0
        }
    })
}

pub(super) fn stdout(bytes: &[u8]) {
    if !send(STD_OUTPUT_HANDLE, bytes) {
        leave(1);
    }
}

pub(super) fn stderr(bytes: &[u8]) {
    // Reporting a trap must never replace its exit status with a write failure.
    let _ = send(STD_ERROR_HANDLE, bytes);
}

#[cfg(test)]
mod tests {
    #[test]
    fn short_writes_advance_and_stalled_writes_fail() {
        let mut seen = Vec::new();
        assert!(super::drain(b"ab\0cdef", |part| {
            let count = part.len().min(2);
            seen.extend_from_slice(&part[..count]);
            count as u32
        }));
        assert_eq!(seen, b"ab\0cdef");
        assert!(!super::drain(b"abc", |_| 0));
        assert!(!super::drain(&[1u16], |_| 2));
    }
}
