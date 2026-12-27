//! Three-valued verification verdicts, cache keying, and deterministic kernel metadata.

use crate::sha256::Sha256;
use std::collections::BTreeMap;

/// Monotonic version of the Trout deterministic proof checker kernel.
pub const KERNEL_VERSION: &str = "trout-kernel-0.1.0";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ProofTier {
    Tier0Builtin,
}

impl ProofTier {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Tier0Builtin => "tier0_builtin",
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

/// Certificate attached to a proven verdict.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProofCert {
    pub hash: String,
    pub tier: ProofTier,
    pub cache_key: String,
}

/// Strict 3-valued verification verdict (Spec v0.1 §5.2).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProofStatus {
    /// Proven; `cert` is `None` when the proof carries no checkable certificate.
    Proven { cert: Option<ProofCert> },
    Refuted {
        counterexample: ValidatedCounterexample,
    },
    Unknown {
        reason: UnknownReason,
        detail: String,
    },
}

impl ProofStatus {
    /// A proven verdict backed by a certificate.
    pub fn proven(hash: impl Into<String>, tier: ProofTier, cache_key: impl Into<String>) -> Self {
        Self::Proven {
            cert: Some(ProofCert {
                hash: hash.into(),
                tier,
                cache_key: cache_key.into(),
            }),
        }
    }

    /// A proven verdict that carries no certificate.
    pub const fn proven_without_certificate() -> Self {
        Self::Proven { cert: None }
    }

    /// The certificate, if this is a proven verdict that carries one.
    pub const fn cert(&self) -> Option<&ProofCert> {
        match self {
            Self::Proven { cert } => cert.as_ref(),
            _ => None,
        }
    }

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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn proven_without_certificate_is_proven() {
        let s = ProofStatus::proven_without_certificate();
        assert!(s.is_proven());
        assert_eq!(s.tag(), "proven");
        assert!(s.cert().is_none());
    }

    #[test]
    fn proven_with_certificate_exposes_it() {
        let s = ProofStatus::proven("sha256:x", ProofTier::Tier0Builtin, "sha256:k");
        assert_eq!(s.cert().map(|c| c.hash.as_str()), Some("sha256:x"));
    }
}
