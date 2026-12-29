use trout_runtime::compiled_abi;
#[cfg(not(all(target_arch = "wasm32", target_os = "unknown")))]
forward!(trout_rt_print_f64(value: f64) -> () = compiled_abi::print_f64);

#[cfg(all(target_arch = "wasm32", target_os = "unknown"))]
forward!(trout_rt_trap(code: i64) -> ! = compiled_abi::trap);
