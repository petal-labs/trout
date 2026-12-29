//! Native C ABI. Pointer ownership and lengths are specified in include/trout_rt.h.
// Export a safe runtime function with its stable C symbol and signature.
macro_rules! forward {
    ($name:ident($($arg:ident: $ty:ty),*) -> $ret:ty = $f:path) => {
        #[unsafe(no_mangle)]
        pub extern "C" fn $name($($arg: $ty),*) -> $ret { $f($($arg),*) }
    };
}
#[cfg(not(all(target_arch = "wasm32", target_os = "unknown")))]
mod console;
#[cfg(not(all(target_arch = "wasm32", target_os = "unknown")))]
use console::trout_rt_trap;
mod bytes;
mod memory;
mod pool_op;
mod scalar;
mod scope;
mod utf8;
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

forward!(trout_rt_float(op: i64, a: f64, b: f64, c: f64) -> f64 = trout_runtime::standard::float);

// Export one subsystem's input/output pair. Each pair lives in its own module, so it lands
// in its own codegen unit, and calls only its subsystem's runtime entry points, which admit
// only that subsystem's ops. The linker can then drop a subsystem no program calls.
macro_rules! io_shims {
    ($input:ident => $input_fn:path, $output:ident => $output_fn:path) => {
        /// # Safety
        /// The buffer must contain len readable bytes.
        #[unsafe(no_mangle)]
        pub unsafe extern "C" fn $input(
            op: i64,
            data: *const u8,
            len: i64,
            arg: i64,
            owner: *const u8,
        ) -> i64 {
            // SAFETY: the view is borrowed only for this synchronous dispatch, and this
            // function's caller guarantees len readable bytes.
            let buf = unsafe { $crate::bytes::byte_slice(data, len) };
            $input_fn(op, buf, arg, owner as usize)
        }
        io_shims!(@output $output => $output_fn);
    };
    // A subsystem with vectored ops, whose Bytes headers lend payloads for the call.
    (vectored $input:ident => $input_fn:path, $output:ident => $output_fn:path) => {
        /// # Safety
        /// The buffer must contain len readable bytes. Vectored ops additionally lend
        /// each described payload for this call, exclusively for reads into that payload.
        #[unsafe(no_mangle)]
        pub unsafe extern "C" fn $input(
            op: i64,
            data: *const u8,
            len: i64,
            arg: i64,
            owner: *const u8,
        ) -> i64 {
            // SAFETY: the view is borrowed only for this synchronous dispatch, and this
            // function's caller guarantees len readable bytes.
            let buf = unsafe { $crate::bytes::byte_slice(data, len) };
            // SAFETY: lowering supplies live Bytes headers for vectored ops. The runtime
            // validates all lengths and disjoint mutable ranges before borrowing a nonempty
            // payload, and the borrows end with this synchronous dispatch.
            let lend = unsafe {
                (
                    |a: usize, n: usize| std::slice::from_raw_parts(a as *const u8, n),
                    |a: usize, n: usize| std::slice::from_raw_parts_mut(a as *mut u8, n),
                )
            };
            $input_fn(op, buf, arg, owner as usize, lend)
        }
        io_shims!(@output $output => $output_fn);
    };
    (@output $output:ident => $output_fn:path) => {
        /// # Safety
        /// The caller grants exclusive access to len initialized writable bytes.
        #[unsafe(no_mangle)]
        pub unsafe extern "C" fn $output(op: i64, data: *mut u8, len: i64, arg: i64) -> i64 {
            // SAFETY: this function's caller upholds the contract output_slice requires.
            match unsafe { $crate::output_slice(data, len) } {
                Some(buf) => $output_fn(op, buf, arg),
                None => -1,
            }
        }
    };
}
mod io_compress;
mod io_crypto_aead;
mod io_crypto_hash;
mod io_crypto_sig;
mod io_fs;
mod io_net;
mod io_process;
mod io_thread;
mod io_tls;

io_shims!(
    trout_rt_input => trout_runtime::standard_io::dispatch_input_core,
    trout_rt_output => trout_runtime::standard_io::dispatch_output_core
);

/// The writable view of an output op, or `None` for an invalid extent.
///
/// # Safety
/// Same contract as `trout_rt_output`: exclusive access to len initialized writable bytes.
unsafe fn output_slice<'a>(data: *mut u8, len: i64) -> Option<&'a mut [u8]> {
    if len == 0 {
        Some(&mut [])
    } else if !(0..=isize::MAX as i64).contains(&len) || data.is_null() {
        None
    } else {
        // SAFETY: lowering accepts only a live mutable Bytes view of this extent.
        Some(unsafe { std::slice::from_raw_parts_mut(data, len as usize) })
    }
}
#[unsafe(no_mangle)]
pub extern "C" fn trout_rt_release_files(owner: *const u8, extent: i64) {
    process(|p| p.release(owner as usize, usize::try_from(extent).unwrap_or(0)));
}

forward!(trout_rt_sim_run(seed: u64, test: extern "C" fn() -> i64) -> ReplayResult = trout_runtime::standard_io::replay);
forward!(trout_rt_print_sim_trace() -> () = trout_runtime::standard_io::print_trace);
