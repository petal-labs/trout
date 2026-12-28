//! `trout_rt_crypto_sig_input` and `trout_rt_crypto_sig_output`: the CryptoSig subsystem's host ops.
use trout_runtime::standard_io;

io_shims!(
    trout_rt_crypto_sig_input => standard_io::dispatch_input_crypto_sig,
    trout_rt_crypto_sig_output => standard_io::dispatch_output_crypto_sig
);
