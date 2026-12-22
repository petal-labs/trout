//! Trout Trusted Computing Base (`trout-kernel`): zero external dependencies, zero `unsafe`.

pub mod alethe;
pub mod json;
pub mod sha256;
pub mod verdict;

pub use alethe::{CheckedCertificate, KernelError, SExpr, check_alethe_proof};
pub use json::JsonVal;
pub use sha256::{Sha256, sha256_hex, sha256_prefixed};
pub use verdict::{
    KERNEL_VERSION, ProofCacheKeyInput, ProofStatus, ProofTier, UnknownReason,
    ValidatedCounterexample, compute_proof_cache_key,
};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sha256_matches_nist_vectors() {
        assert_eq!(
            sha256_hex(b""),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        assert_eq!(
            sha256_hex(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        assert_eq!(
            sha256_hex(b"abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq"),
            "248d6a61d20638b8e5c026930c3e6039a33ce45964ff2167f6ecedd419db06c1"
        );
    }

    #[test]
    fn alethe_kernel_verifies_linear_arithmetic_farkas_proof() {
        // Prove: (x <= 10) /\ (x >= 11) => false
        let cert = r#"
            (assume h1 (<= x 10))
            (assume h2 (>= x 11))
            (step t1 (cl) :rule la_generic :premises (h1 h2) :args (1 1))
        "#;
        let checked = check_alethe_proof(cert).expect("valid Farkas proof must pass");
        assert_eq!(checked.step_count, 1);
        assert_eq!(checked.assumption_count, 2);
        assert!(checked.cert_hash.starts_with("sha256:"));
    }

    #[test]
    fn alethe_kernel_rejects_hole_and_trust_steps() {
        let hole_cert = r#"
            (assume h1 (<= x 10))
            (step t1 (cl) :rule hole :premises (h1))
        "#;
        let err = check_alethe_proof(hole_cert).unwrap_err();
        assert_eq!(err.reason, UnknownReason::CertificateHoleRejected);

        let trust_cert = r#"
            (assume h1 (<= x 10))
            (step t1 (cl) :rule trust :premises (h1))
        "#;
        let err2 = check_alethe_proof(trust_cert).unwrap_err();
        assert_eq!(err2.reason, UnknownReason::CertificateHoleRejected);
    }

    #[test]
    fn alethe_kernel_rejects_unsound_farkas_weights() {
        // x <= 10 /\ x >= 5 is satisfiable (not a contradiction!)
        let bogus = r#"
            (assume h1 (<= x 10))
            (assume h2 (>= x 5))
            (step t1 (cl) :rule la_generic :premises (h1 h2) :args (1 1))
        "#;
        let err = check_alethe_proof(bogus).unwrap_err();
        assert_eq!(err.reason, UnknownReason::CertificateInvalid);
    }

    #[test]
    fn alethe_kernel_verifies_bounds_elim_and_rejects_overflowing_interval() {
        // prefix_sums bound: [-10^12 - 10^6, 10^12 + 10^6] inside i64::MIN..i64::MAX
        let valid = format!(
            "(assume h1 (not (in_range -1000001000000 1000001000000 {} {})))\n\
             (step t1 (cl) :rule bounds_elim :premises (h1) :args (-1000001000000 1000001000000 {} {}))",
            i64::MIN,
            i64::MAX,
            i64::MIN,
            i64::MAX
        );
        assert!(check_alethe_proof(&valid).is_ok());

        let invalid = format!(
            "(assume h1 (not (in_range -1000001000000 9223372036854775808 {} {})))\n\
             (step t1 (cl) :rule bounds_elim :premises (h1) :args (-1000001000000 9223372036854775808 {} {}))",
            i64::MIN,
            i64::MAX,
            i64::MIN,
            i64::MAX
        );
        assert_eq!(
            check_alethe_proof(&invalid).unwrap_err().reason,
            UnknownReason::CertificateInvalid
        );
    }
}
