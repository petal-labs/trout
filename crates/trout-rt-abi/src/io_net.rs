//! `trout_rt_net_input` and `trout_rt_net_output`: the Net subsystem's host ops.
use trout_runtime::standard_io::Subsystem;

io_shims!(Subsystem::Net, trout_rt_net_input, trout_rt_net_output);
