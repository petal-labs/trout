//! `trout_rt_compress_input` and `trout_rt_compress_output`: the Compress subsystem's host ops.
use trout_runtime::standard_io::Subsystem;

io_shims!(
    Subsystem::Compress,
    trout_rt_compress_input,
    trout_rt_compress_output
);
