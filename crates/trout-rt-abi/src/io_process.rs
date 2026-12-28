//! `trout_rt_process_input` and `trout_rt_process_output`: the Process subsystem's host ops.
use trout_runtime::standard_io::Subsystem;

io_shims!(
    Subsystem::Process,
    trout_rt_process_input,
    trout_rt_process_output
);
