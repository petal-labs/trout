//! `trout_rt_net_input` and `trout_rt_net_output`: the Net subsystem's host ops.
use trout_runtime::standard_io;

io_shims!(
    vectored trout_rt_net_input => standard_io::dispatch_input_net,
    trout_rt_net_output => standard_io::dispatch_output_net
);
