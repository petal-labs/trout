//! `trout_rt_fs_input` and `trout_rt_fs_output`: the Fs subsystem's host ops.
use trout_runtime::standard_io::Subsystem;

io_shims!(Subsystem::Fs, trout_rt_fs_input, trout_rt_fs_output);
