//! `trout_rt_fs_input` and `trout_rt_fs_output`: the Fs subsystem's host ops.
use trout_runtime::standard_io;

io_shims!(
    vectored trout_rt_fs_input => standard_io::dispatch_input_fs,
    trout_rt_fs_output => standard_io::dispatch_output_fs
);
