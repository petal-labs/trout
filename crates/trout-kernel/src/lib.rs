//! Trout Trusted Computing Base (`trout-kernel`): zero external dependencies, zero `unsafe`.

pub mod alethe;
pub mod json;
pub mod sha256;
pub mod sorts;
pub mod verdict;

pub use alethe::{CheckedCertificate, KernelError, SExpr, check_alethe_proof, parse_sexprs};
pub use json::JsonVal;
pub use sha256::{Sha256, sha256_hex, sha256_prefixed};
pub use sorts::{FunSort, Signature, Sort};
pub use verdict::{
    KERNEL_VERSION, ProofCacheKeyInput, ProofCert, ProofStatus, ProofTier, UnknownReason,
    ValidatedCounterexample, compute_proof_cache_key,
};

#[cfg(test)]
mod tests {
    use super::*;

    /// The constants the certificates below use.
    fn sig() -> Signature {
        let mut sig = Signature::default();
        for p in ["p", "q"] {
            sig.consts.insert(p.into(), Sort::Bool);
        }
        for x in ["x", "n", "p_rem"] {
            sig.consts.insert(x.into(), Sort::Int);
        }
        sig
    }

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
        let checked = check_alethe_proof(cert, &sig()).expect("valid Farkas proof must pass");
        assert_eq!(checked.step_count, 1);
        assert_eq!(checked.assumption_count, 2);
        assert!(checked.cert_hash.starts_with("sha256:"));
    }

    #[test]
    fn checked_certificate_lists_top_level_assumptions() {
        let cert = r#"
            (assume h1 (<= x 10))
            (assume h2 (>= x 11))
            (step t1 (cl) :rule la_generic :premises (h1 h2) :args (1 1))
        "#;
        let checked = check_alethe_proof(cert, &sig()).expect("valid Farkas proof must pass");
        let expected = parse_sexprs("(<= x 10) (>= x 11)").expect("formulas parse");
        assert_eq!(checked.assumptions, expected);
        assert_eq!(checked.assumptions.len(), checked.assumption_count);
    }

    #[test]
    fn alethe_kernel_rejects_hole_and_trust_steps() {
        let hole_cert = r#"
            (assume h1 (<= x 10))
            (step t1 (cl) :rule hole :premises (h1))
        "#;
        let err = check_alethe_proof(hole_cert, &sig()).unwrap_err();
        assert_eq!(err.reason, UnknownReason::CertificateHoleRejected);

        for rule in ["trust", "trust_f", "oracle", "sorry", "admit"] {
            let cert = format!("(assume h1 (<= x 10))\n(step t1 (cl) :rule {rule} :premises (h1))");
            let err = check_alethe_proof(&cert, &sig()).unwrap_err();
            assert_eq!(err.reason, UnknownReason::CertificateHoleRejected, "{rule}");
        }
    }

    #[test]
    fn alethe_kernel_rejects_unsound_farkas_weights() {
        // x <= 10 /\ x >= 5 is satisfiable (not a contradiction!)
        let bogus = r#"
            (assume h1 (<= x 10))
            (assume h2 (>= x 5))
            (step t1 (cl) :rule la_generic :premises (h1 h2) :args (1 1))
        "#;
        let err = check_alethe_proof(bogus, &sig()).unwrap_err();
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
        assert!(check_alethe_proof(&valid, &sig()).is_ok());

        let invalid = format!(
            "(assume h1 (not (in_range -1000001000000 9223372036854775808 {} {})))\n\
             (step t1 (cl) :rule bounds_elim :premises (h1) :args (-1000001000000 9223372036854775808 {} {}))",
            i64::MIN,
            i64::MAX,
            i64::MIN,
            i64::MAX
        );
        assert_eq!(
            check_alethe_proof(&invalid, &sig()).unwrap_err().reason,
            UnknownReason::CertificateInvalid
        );
    }

    #[test]
    fn alethe_kernel_verifies_clause_form_farkas_with_pivoted_resolution() {
        // Clause tautology form of `la_generic` with rational weights, closed by
        // explicit-pivot `resolution`.
        let clause_form = r#"
          (assume a0 (>= p_rem (+ (* n 8) 23)))
          (assume a1 (< p_rem (+ (* n 8) 23)))
          (step t1 (cl (not (>= p_rem (+ (* n 8) 23))) (not (< p_rem (+ (* n 8) 23)))) :rule la_generic :args ((- (/ 1 2)) (/ 1 2)))
          (step t2 (cl) :rule resolution :premises (t1 a0 a1) :args ((>= p_rem (+ (* n 8) 23)) false (< p_rem (+ (* n 8) 23)) false))
        "#;
        let checked =
            check_alethe_proof(clause_form, &sig()).expect("clause-form proof must verify");
        assert_eq!(checked.assumption_count, 2);
        assert_eq!(checked.step_count, 2);

        // Invalid rational Farkas weights in clause form MUST be rejected.
        let bad_farkas = r#"
          (assume a0 (<= x 10))
          (assume a1 (>= x 5))
          (step t1 (cl (not (<= x 10)) (not (>= x 5))) :rule la_generic :args ((/ 1 2) (- (/ 1 2))))
          (step t2 (cl) :rule resolution :premises (t1 a0 a1))
        "#;
        assert_eq!(
            check_alethe_proof(bad_farkas, &sig()).unwrap_err().reason,
            UnknownReason::CertificateInvalid
        );
    }

    #[test]
    fn alethe_kernel_rejects_cvc5_only_syntax() {
        for cert in [
            // `anchor`/`subproof` scoping.
            "(assume a0 p) (assume a1 (not p)) (anchor :step t2) (assume h q)
             (step t1 (cl) :rule resolution :premises (a0 a1))
             (step t2 (cl (not q)) :rule subproof :discharge (h))",
            // `(! term :named @p)` sharing.
            "(assume a0 (! p :named @p_1)) (assume a1 (not @p_1))
             (step t1 (cl) :rule resolution :premises (a0 a1))",
            // The top-level `( ... )` wrapper.
            "((assume a0 p) (assume a1 (not p)) (step t1 (cl) :rule resolution :premises (a0 a1)))",
        ] {
            let err = check_alethe_proof(cert, &sig()).expect_err("cvc5-only syntax");
            assert_eq!(err.reason, UnknownReason::CertificateInvalid, "{cert}");
        }
    }
}
