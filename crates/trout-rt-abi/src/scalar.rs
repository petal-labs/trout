#[cfg(not(all(target_arch = "wasm32", target_os = "unknown")))]
use crate::console;
use trout_runtime::compiled_abi;
#[cfg(not(all(target_arch = "wasm32", target_os = "unknown")))]
forward!(trout_rt_print_i64(value: i64) -> () = console::print_i64);

#[cfg(not(all(target_arch = "wasm32", target_os = "unknown")))]
forward!(trout_rt_print_f64(value: f64) -> () = compiled_abi::print_f64);

/// # Safety
/// A non-null pointer must refer to a readable NUL-terminated string for this call.
#[cfg(not(all(target_arch = "wasm32", target_os = "unknown")))]
#[unsafe(no_mangle)]
pub unsafe extern "C" fn trout_rt_print_str(text: *const std::ffi::c_char) {
    if text.is_null() {
        trout_rt_trap(100);
    }
    // SAFETY: the caller supplies a terminated string, and the borrow ends before returning.
    console::write_line(unsafe { std::ffi::CStr::from_ptr(text) }.to_bytes());
}

/// # Safety
/// For positive lengths, data must reference that many readable bytes for the call.
#[cfg(not(all(target_arch = "wasm32", target_os = "unknown")))]
#[unsafe(no_mangle)]
pub unsafe extern "C" fn trout_rt_print_bytes(data: *const u8, len: i64) {
    // SAFETY: the caller guarantees the lifetime and extent of this borrow.
    console::write_line(unsafe { byte_slice(data, len) });
}

/// # Safety
/// The input follows the same readable byte-slice contract as trout_rt_print_bytes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn trout_rt_utf8(data: *const u8, len: i64) -> i64 {
    // SAFETY: this call only reads the caller-owned slice.
    let bytes = unsafe { byte_slice(data, len) };
    std::str::from_utf8(bytes).is_ok().into()
}

pub(super) unsafe fn byte_slice<'a>(data: *const u8, len: i64) -> &'a [u8] {
    if len == 0 {
        return &[];
    }
    if data.is_null() || !(0..=isize::MAX as i64).contains(&len) {
        trout_rt_trap(100);
    }
    // SAFETY: the caller guarantees len initialized bytes, and len fits isize on supported targets.
    unsafe { std::slice::from_raw_parts(data, len as usize) }
}

#[cfg(not(all(target_arch = "wasm32", target_os = "unknown")))]
forward!(trout_rt_trap(code: i64) -> ! = console::trap);
#[cfg(all(target_arch = "wasm32", target_os = "unknown"))]
forward!(trout_rt_trap(code: i64) -> ! = compiled_abi::trap);
