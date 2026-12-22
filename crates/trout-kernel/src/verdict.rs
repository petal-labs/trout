//! Three-valued verification verdicts, cache keying, and deterministic kernel metadata.

use crate::sha256::Sha256;
use std::collections::BTreeMap;

/// Monotonic version of the Trout deterministic proof checker kernel.
pub const KERNEL_VERSION: &str = "trout-kernel-0.1.0";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ProofTier {
    Tier0Builtin,
    Tier1AletheKernel,
}

impl ProofTier {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Tier0Builtin => "tier0_builtin",
            Self::Tier1AletheKernel => "tier1_alethe_kernel",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum UnknownReason {
    RlimitExceeded,
    UnsupportedTheory,
    CertificateHoleRejected,
    CertificateInvalid,
    CounterexampleSpurious,
}

impl UnknownReason {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::RlimitExceeded => "rlimit_exceeded",
            Self::UnsupportedTheory => "unsupported_theory",
            Self::CertificateHoleRejected => "certificate_hole_rejected",
            Self::CertificateInvalid => "certificate_invalid",
            Self::CounterexampleSpurious => "counterexample_spurious",
        }
    }
}

/// Concrete counterexample witness that MUST be independently validated before emitting `Refuted`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ValidatedCounterexample {
    pub validated: bool,
    pub inputs: BTreeMap<String, String>,
    pub observed: BTreeMap<String, String>,
    pub expected: BTreeMap<String, String>,
}

/// Strict 3-valued verification verdict (Spec v0.1 §5.2).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProofStatus {
    Proven {
        cert_hash: String,
        tier: ProofTier,
        cache_key: String,
    },
    Refuted {
        counterexample: ValidatedCounterexample,
    },
    Unknown {
        reason: UnknownReason,
        detail: String,
    },
}

impl ProofStatus {
    pub const fn tag(&self) -> &'static str {
        match self {
            Self::Proven { .. } => "proven",
            Self::Refuted { .. } => "refuted",
            Self::Unknown { .. } => "unknown",
        }
    }

    pub const fn is_proven(&self) -> bool {
        matches!(self, Self::Proven { .. })
    }
}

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
