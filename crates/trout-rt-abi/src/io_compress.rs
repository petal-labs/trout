//! `trout_rt_compress_input` and `trout_rt_compress_output`: the Compress subsystem's host ops.
use trout_runtime::standard_io;

io_shims!(
    trout_rt_compress_input => standard_io::dispatch_input_compress,
    trout_rt_compress_output => standard_io::dispatch_output_compress
);
