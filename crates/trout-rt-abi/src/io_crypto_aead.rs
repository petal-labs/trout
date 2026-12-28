//! `trout_rt_crypto_aead_input` and `trout_rt_crypto_aead_output`: the CryptoAead subsystem's host ops.
use trout_runtime::standard_io::Subsystem;

io_shims!(
    Subsystem::CryptoAead,
    trout_rt_crypto_aead_input,
    trout_rt_crypto_aead_output
);
