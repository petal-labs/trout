//! Content-addressed proof cache key computation.

use trout_core::Sha256;
use trout_kernel::KERNEL_VERSION;

/// Deterministic content-addressed proof cache key (Spec v0.1 §5.2).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProofCacheKeyInput<'a> {
    pub regenerated_vc_sexpr: &'a str,
    pub target_arith_profile: &'a str,
    pub transitive_def_hashes: &'a [String],
    pub verifier_policy: &'a str,
}

pub fn compute_proof_cache_key(input: &ProofCacheKeyInput<'_>) -> String {
    let mut h = Sha256::new();
    h.update(b"trout-vc-cache-v1\0");
    h.update(KERNEL_VERSION.as_bytes());
    h.update(b"\0");
    h.update(input.target_arith_profile.as_bytes());
    h.update(b"\0");
    h.update(input.verifier_policy.as_bytes());
    h.update(b"\0");
    for d in input.transitive_def_hashes {
        h.update(d.as_bytes());
        h.update(b"\0");
    }
    h.update(input.regenerated_vc_sexpr.as_bytes());
    format!("sha256:{}", h.finalize_hex())
}
