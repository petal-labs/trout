//! `trout_rt_process_input` and `trout_rt_process_output`: the Process subsystem's host ops.
use trout_runtime::standard_io;

io_shims!(
    trout_rt_process_input => standard_io::dispatch_input_process,
    trout_rt_process_output => standard_io::dispatch_output_process
);
