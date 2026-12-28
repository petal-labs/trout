//! `trout_rt_thread_input` and `trout_rt_thread_output`: the Thread subsystem's host ops.
use trout_runtime::standard_io;

io_shims!(
    trout_rt_thread_input => standard_io::dispatch_input_thread,
    trout_rt_thread_output => standard_io::dispatch_output_thread
);
