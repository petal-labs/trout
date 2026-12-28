//! `trout_rt_tls_input` and `trout_rt_tls_output`: the Tls subsystem's host ops.
use trout_runtime::standard_io;

io_shims!(
    trout_rt_tls_input => standard_io::dispatch_input_tls,
    trout_rt_tls_output => standard_io::dispatch_output_tls
);
