//! `trout_rt_crypto_hash_input` and `trout_rt_crypto_hash_output`: the CryptoHash subsystem's host ops.
use trout_runtime::standard_io::Subsystem;

io_shims!(
    Subsystem::CryptoHash,
    trout_rt_crypto_hash_input,
    trout_rt_crypto_hash_output
);
