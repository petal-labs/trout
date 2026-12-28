//! `trout_rt_crypto_hash_input` and `trout_rt_crypto_hash_output`: the CryptoHash subsystem's host ops.
use trout_runtime::standard_io;

io_shims!(
    trout_rt_crypto_hash_input => standard_io::dispatch_input_crypto_hash,
    trout_rt_crypto_hash_output => standard_io::dispatch_output_crypto_hash
);
