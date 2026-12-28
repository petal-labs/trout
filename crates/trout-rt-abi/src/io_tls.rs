//! `trout_rt_tls_input` and `trout_rt_tls_output`: the Tls subsystem's host ops.
use trout_runtime::standard_io::Subsystem;

io_shims!(Subsystem::Tls, trout_rt_tls_input, trout_rt_tls_output);
