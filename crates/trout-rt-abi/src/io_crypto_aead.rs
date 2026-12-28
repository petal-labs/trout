//! `trout_rt_crypto_aead_input` and `trout_rt_crypto_aead_output`: the CryptoAead subsystem's host ops.
use trout_runtime::standard_io;

io_shims!(
    trout_rt_crypto_aead_input => standard_io::dispatch_input_crypto_aead,
    trout_rt_crypto_aead_output => standard_io::dispatch_output_crypto_aead
);
