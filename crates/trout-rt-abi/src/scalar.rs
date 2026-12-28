#[cfg(not(all(target_arch = "wasm32", target_os = "unknown")))]
use crate::console::trout_rt_trap;
use trout_runtime::compiled_abi;
#[cfg(not(all(target_arch = "wasm32", target_os = "unknown")))]
forward!(trout_rt_print_f64(value: f64) -> () = compiled_abi::print_f64);

pub(crate) unsafe fn byte_slice<'a>(data: *const u8, len: i64) -> &'a [u8] {
    if len == 0 {
        return &[];
    }
    if data.is_null() || !(0..=isize::MAX as i64).contains(&len) {
        trout_rt_trap(100);
    }
    // SAFETY: the caller guarantees len initialized bytes, and len fits isize on supported targets.
    unsafe { std::slice::from_raw_parts(data, len as usize) }
}

#[cfg(all(target_arch = "wasm32", target_os = "unknown"))]
forward!(trout_rt_trap(code: i64) -> ! = compiled_abi::trap);
