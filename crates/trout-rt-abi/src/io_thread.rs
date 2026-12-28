//! `trout_rt_thread_input` and `trout_rt_thread_output`: the Thread subsystem's host ops.
use trout_runtime::standard_io::Subsystem;

io_shims!(
    Subsystem::Thread,
    trout_rt_thread_input,
    trout_rt_thread_output
);
