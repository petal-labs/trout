//! `trout_rt_crypto_sig_input` and `trout_rt_crypto_sig_output`: the CryptoSig subsystem's host ops.
use trout_runtime::standard_io::Subsystem;

io_shims!(
    Subsystem::CryptoSig,
    trout_rt_crypto_sig_input,
    trout_rt_crypto_sig_output
);
