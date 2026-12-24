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
    KERNEL_VERSION, ProofCacheKeyInput, ProofStatus, ProofTier, UnknownReason,
    ValidatedCounterexample, compute_proof_cache_key,
};

#[cfg(test)]
mod tests {
    use super::*;

    /// The constants and functions the certificates below use.
    fn sig() -> Signature {
        let mut sig = Signature::default();
        for p in ["p", "q", "r"] {
            sig.consts.insert(p.into(), Sort::Bool);
        }
        for x in ["x", "y", "z", "a", "b", "n", "p_rem"] {
            sig.consts.insert(x.into(), Sort::Int);
        }
        sig.funs.insert(
            "f".into(),
            FunSort {
                args: vec![Sort::Int],
                ret: Sort::Int,
            },
        );
        sig.funs.insert(
            "in_range".into(),
            FunSort {
                args: vec![Sort::Int; 4],
                ret: Sort::Bool,
            },
        );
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
    fn anchor_assumptions_are_not_top_level() {
        let cert = r#"
        (assume a0 p)
        (assume a1 (not p))
        (anchor :step t2)
        (assume h_sub q)
        (step t1 (cl) :rule resolution :premises (a0 a1))
        (step t2 (cl (not q)) :rule subproof :discharge (h_sub))
        (assume a2 q)
        (step t3 (cl) :rule resolution :premises (t2 a2))
        "#;
        let checked = check_alethe_proof(cert, &sig()).expect("anchor subproof must verify");
        let expected = parse_sexprs("p (not p) q").expect("formulas parse");
        assert_eq!(checked.assumptions, expected);
    }

    fn assert_invalid_naming(cert: &str, id: &str) {
        let err = check_alethe_proof(cert, &sig()).expect_err("certificate must be rejected");
        assert_eq!(err.reason, UnknownReason::CertificateInvalid);
        assert!(
            err.message.contains(&format!("`{id}`")),
            "message must name `{id}`: {}",
            err.message
        );
    }

    #[test]
    fn anchor_assumption_cannot_be_cited_after_subproof() {
        let cert = r#"
        (assume a0 (<= x 10))
        (anchor :step t2)
        (assume h (>= x 11))
        (step t1 (cl) :rule la_generic :premises (a0 h) :args (1 1))
        (step t2 (cl (not (>= x 11))) :rule subproof :discharge (h))
        (step t3 (cl) :rule la_generic :premises (a0 h) :args (1 1))
        "#;
        assert_invalid_naming(cert, "h");
    }

    #[test]
    fn inner_step_cannot_be_cited_after_subproof() {
        let cert = r#"
        (assume a0 (<= x 10))
        (anchor :step t2)
        (assume h (>= x 11))
        (step t1 (cl) :rule la_generic :premises (a0 h) :args (1 1))
        (step t2 (cl (not (>= x 11))) :rule subproof :discharge (h))
        (step t3 (cl) :rule contraction :premises (t1))
        "#;
        assert_invalid_naming(cert, "t1");
    }

    #[test]
    fn discharge_must_name_only_the_anchors_assumptions() {
        let cert = r#"
        (assume a0 p)
        (assume a1 (not p))
        (anchor :step t2)
        (assume h_sub q)
        (step t1 (cl) :rule resolution :premises (a0 a1))
        (step t2 (cl (not p)) :rule subproof :discharge (a0))
        (step t3 (cl) :rule resolution :premises (t2 a0))
        "#;
        assert_invalid_naming(cert, "a0");
    }

    #[test]
    fn discharge_must_cover_all_anchor_assumptions() {
        let cert = r#"
        (assume a0 p)
        (assume a1 (not p))
        (anchor :step t2)
        (assume h1 q)
        (assume h2 r)
        (step t1 (cl) :rule resolution :premises (a0 a1))
        (step t2 (cl (not q)) :rule subproof :discharge (h1))
        (assume a2 q)
        (step t3 (cl) :rule resolution :premises (t2 a2))
        "#;
        assert_invalid_naming(cert, "h2");
    }

    #[test]
    fn inner_step_cannot_reuse_anchor_assumption_id() {
        let cert = r#"
        (assume a0 p)
        (assume a1 (not p))
        (anchor :step t2)
        (assume h q)
        (step h (cl) :rule resolution :premises (a0 a1))
        (step t2 (cl (not q)) :rule subproof :discharge (h))
        (assume a2 q)
        (step t3 (cl) :rule resolution :premises (t2 a2))
        "#;
        assert_invalid_naming(cert, "h");
    }

    #[test]
    fn nested_subproof_id_cannot_be_cited_after_outer_anchor_closes() {
        let cert = r#"
        (assume a0 p)
        (assume a1 (not p))
        (anchor :step t4)
        (assume h1 q)
        (anchor :step t2)
        (assume h2 r)
        (step t1 (cl) :rule resolution :premises (a0 a1))
        (step t2 (cl (not r)) :rule subproof :discharge (h2))
        (step t3 (cl (not r)) :rule contraction :premises (t2))
        (step t4 (cl (not q) (not r)) :rule subproof :discharge (h1))
        (assume a3 r)
        (step t5 (cl) :rule resolution :premises (t2 a3))
        "#;
        assert_invalid_naming(cert, "t2");
    }

    #[test]
    fn discharge_cannot_name_an_enclosing_anchors_assumption() {
        let cert = r#"
        (assume a0 p)
        (assume a1 (not p))
        (anchor :step t4)
        (assume h1 q)
        (anchor :step t2)
        (assume h2 r)
        (step t1 (cl) :rule resolution :premises (a0 a1))
        (step t2 (cl (not q)) :rule subproof :discharge (h1))
        (step t3 (cl (not q)) :rule contraction :premises (t2))
        (step t4 (cl (not q)) :rule subproof :discharge (h1))
        (assume a2 q)
        (step t5 (cl) :rule resolution :premises (t4 a2))
        "#;
        assert_invalid_naming(cert, "h1");
    }

    #[test]
    fn valid_nested_subproof_still_accepted() {
        let cert = r#"
        (assume a0 p)
        (assume a1 (not p))
        (anchor :step t4)
        (assume h1 q)
        (anchor :step t2)
        (assume h2 r)
        (step t1 (cl) :rule resolution :premises (a0 a1))
        (step t2 (cl (not r)) :rule subproof :discharge (h2))
        (step t3 (cl (not r)) :rule contraction :premises (t2))
        (step t4 (cl (not q) (not r)) :rule subproof :discharge (h1))
        (assume a2 q)
        (assume a3 r)
        (step t5 (cl) :rule resolution :premises (t4 a2 a3))
        "#;
        let checked = check_alethe_proof(cert, &sig()).expect("nested subproof must verify");
        let expected = parse_sexprs("p (not p) q r").expect("formulas parse");
        assert_eq!(checked.assumptions, expected);
        assert_eq!(checked.step_count, 5);
    }

    #[test]
    fn named_assumptions_are_expanded() {
        let cert = r#"
        (
          (assume a0 (>= p_rem (! (+ (* n 8) 23) :named @p_1)))
          (assume a1 (< p_rem @p_1))
          (step t1 (cl (not (>= p_rem @p_1)) (not (< p_rem @p_1))) :rule la_generic :args ((- (/ 1 2)) (/ 1 2)))
          (step t2 (cl) :rule resolution :premises (t1 a0 a1) :args ((>= p_rem @p_1) false (< p_rem @p_1) false))
        )
        "#;
        let checked = check_alethe_proof(cert, &sig()).expect("cvc5-style LIA proof must verify");
        let expected = parse_sexprs("(>= p_rem (+ (* n 8) 23)) (< p_rem (+ (* n 8) 23))")
            .expect("formulas parse");
        assert_eq!(checked.assumptions, expected);
    }

    #[test]
    fn alethe_kernel_rejects_hole_and_trust_steps() {
        let hole_cert = r#"
            (assume h1 (<= x 10))
            (step t1 (cl) :rule hole :premises (h1))
        "#;
        let err = check_alethe_proof(hole_cert, &sig()).unwrap_err();
        assert_eq!(err.reason, UnknownReason::CertificateHoleRejected);

        let trust_cert = r#"
            (assume h1 (<= x 10))
            (step t1 (cl) :rule trust :premises (h1))
        "#;
        let err2 = check_alethe_proof(trust_cert, &sig()).unwrap_err();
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
    fn alethe_kernel_verifies_cvc5_style_named_sharing_clause_farkas_resolution_and_cong() {
        // Real cvc5-style wrapped proof with `(! ... :named @p_1)` DAG sharing,
        // rational clause-form `la_generic`, `not_and`, and explicit-pivot `resolution`.
        let cvc5_lia = r#"
        (
          (assume a0 (>= p_rem (! (+ (* n 8) 23) :named @p_1)))
          (assume a1 (< p_rem @p_1))
          (step t1 (cl (not (>= p_rem @p_1)) (not (< p_rem @p_1))) :rule la_generic :args ((- (/ 1 2)) (/ 1 2)))
          (step t2 (cl) :rule resolution :premises (t1 a0 a1) :args ((>= p_rem @p_1) false (< p_rem @p_1) false))
        )
        "#;
        let checked =
            check_alethe_proof(cvc5_lia, &sig()).expect("cvc5-style LIA proof must verify");
        assert_eq!(checked.assumption_count, 2);
        assert_eq!(checked.step_count, 2);

        // Congruence + transitivity + `not_and` + multi-clause resolution (`QF_UF`)
        let cvc5_uf = r#"
        (
          (assume a0 (= x y))
          (assume a1 (= (f y) z))
          (assume a2 (not (= (f x) z)))
          (step t1 (cl (= (f x) (f y))) :rule cong :premises (a0))
          (step t2 (cl (= (f x) z)) :rule trans :premises (t1 a1))
          (step t3 (cl) :rule resolution :premises (t2 a2))
        )
        "#;
        let checked_uf =
            check_alethe_proof(cvc5_uf, &sig()).expect("cvc5-style UF proof must verify");
        assert_eq!(checked_uf.step_count, 3);

        // Negative check: `trust_f` and invalid rational Farkas weights MUST be rejected!
        let bad_trust = "(assume a0 (<= x 5))\n(step t1 (cl) :rule trust_f :premises (a0))";
        assert_eq!(
            check_alethe_proof(bad_trust, &sig()).unwrap_err().reason,
            UnknownReason::CertificateHoleRejected
        );
        let bad_farkas = r#"
        (
          (assume a0 (<= x 10))
          (assume a1 (>= x 5))
          (step t1 (cl (not (<= x 10)) (not (>= x 5))) :rule la_generic :args ((/ 1 2) (- (/ 1 2))))
          (step t2 (cl) :rule resolution :premises (t1 a0 a1))
        )
        "#;
        assert_eq!(
            check_alethe_proof(bad_farkas, &sig()).unwrap_err().reason,
            UnknownReason::CertificateInvalid
        );
    }

    #[test]
    fn alethe_kernel_verifies_anchor_subproof_discharge() {
        let cert = r#"
        (assume a0 p)
        (assume a1 (not p))
        (anchor :step t2)
        (assume h_sub q)
        (step t1 (cl) :rule resolution :premises (a0 a1))
        (step t2 (cl (not q)) :rule subproof :discharge (h_sub))
        (assume a2 q)
        (step t3 (cl) :rule resolution :premises (t2 a2))
        "#;
        let checked = check_alethe_proof(cert, &sig()).expect("anchor subproof must verify");
        assert_eq!(checked.step_count, 3);
    }

    #[test]
    fn alethe_kernel_verifies_exact_poly_comp_and_bool_rewrites_and_rejects_bogus_ones() {
        let valid = r#"
        (assume a0 (<= x 5))
        (assume a1 (not (<= x 5)))
        (step t1 (cl (= (+ (* n 8) 23) (+ 23 (* 8 n)))) :rule poly_norm)
        (step t2 (cl (= (< a b) (not (>= a b)))) :rule comp_simplify)
        (step t3 (cl (= (and p (and q r)) (and r p q))) :rule bool_simplify)
        (step t4 (cl) :rule resolution :premises (a0 a1))
        "#;
        assert!(check_alethe_proof(valid, &sig()).is_ok());

        let bogus_poly = r#"
        (assume a0 p)
        (assume a1 (not p))
        (step t1 (cl (= (+ x 1) (+ x 2))) :rule poly_norm)
        (step t2 (cl) :rule resolution :premises (a0 a1))
        "#;
        assert_eq!(
            check_alethe_proof(bogus_poly, &sig()).unwrap_err().reason,
            UnknownReason::CertificateInvalid
        );

        let bogus_comp = r#"
        (assume a0 p)
        (assume a1 (not p))
        (step t1 (cl (= (<= x 5) (<= x 6))) :rule comp_simplify)
        (step t2 (cl) :rule resolution :premises (a0 a1))
        "#;
        assert_eq!(
            check_alethe_proof(bogus_comp, &sig()).unwrap_err().reason,
            UnknownReason::CertificateInvalid
        );

        let bogus_bool = r#"
        (assume a0 p)
        (assume a1 (not p))
        (step t1 (cl (= (and p q) (or p q))) :rule bool_simplify)
        (step t2 (cl) :rule resolution :premises (a0 a1))
        "#;
        assert_eq!(
            check_alethe_proof(bogus_bool, &sig()).unwrap_err().reason,
            UnknownReason::CertificateInvalid
        );
    }

    #[test]
    fn alethe_kernel_verifies_sound_rare_rewrite_and_rejects_forged_rare_rewrite() {
        // Sound cvc5 `--proof-granularity=dsl-rewrite` style `rare_rewrite` + `eq_resolve` + `la_rw_eq`
        let valid_rare = r#"
        (assume a0 (<= (+ (* 8 n) 23) p_rem))
        (assume a1 (not (<= (+ (* 8 n) 23) p_rem)))
        (step t1 (cl (= (<= (+ (* 8 n) 23) p_rem) (>= p_rem (+ 23 (* n 8)))))
            :rule rare_rewrite :args ("arith-elim-leq" (+ (* 8 n) 23) p_rem))
        (step t2 (cl (= (<= (* 2 x) (* 2 y)) (<= x y)))
            :rule rare_rewrite :args ("arith-poly-norm-rel"))
        (step t3 (cl (= (= a b) (and (<= a b) (<= b a))))
            :rule la_rw_eq)
        (step t4 (cl (>= p_rem (+ 23 (* n 8)))) :rule eq_resolve :premises (a0 t1))
        (step t5 (cl) :rule resolution :premises (a0 a1))
        "#;
        assert!(check_alethe_proof(valid_rare, &sig()).is_ok());

        // Negative soundness check: forged `rare_rewrite` claiming `x <= 5` equals `x <= 6`
        // MUST be rejected even when labeled with a valid-looking cvc5 RARE rule name!
        let forged_rare = r#"
        (assume a0 (<= x 5))
        (assume a1 (not (<= x 5)))
        (step t1 (cl (= (<= x 5) (<= x 6)))
            :rule rare_rewrite :args ("arith-elim-leq" x 5))
        (step t2 (cl) :rule resolution :premises (a0 a1))
        "#;
        assert_eq!(
            check_alethe_proof(forged_rare, &sig()).unwrap_err().reason,
            UnknownReason::CertificateInvalid
        );

        // Negative scalar flip in `rare_rewrite`: `(-x <= -y)` is NOT equivalent to `(x <= y)`!
        let forged_sign = r#"
        (assume a0 p)
        (assume a1 (not p))
        (step t1 (cl (= (<= (- x) (- y)) (<= x y)))
            :rule rare_rewrite :args ("arith-poly-norm-rel"))
        (step t2 (cl) :rule resolution :premises (a0 a1))
        "#;
        assert_eq!(
            check_alethe_proof(forged_sign, &sig()).unwrap_err().reason,
            UnknownReason::CertificateInvalid
        );

        // Sound `la_mult_neg` + slash-rational `1/1` weights in `la_generic`
        let valid_mult = r#"
        (assume a0 (>= x 10))
        (assume a1 (not (>= x 10)))
        (step t1 (cl (=> (and (< -1 0) (>= x 10)) (<= (* -1 x) (* -1 10)))) :rule la_mult_neg)
        (step t2 (cl (not (<= x 5)) (not (>= x 6))) :rule la_generic :args (1/1 1/1))
        (step t3 (cl) :rule resolution :premises (a0 a1))
        "#;
        assert!(check_alethe_proof(valid_mult, &sig()).is_ok());

        // Negative: `la_mult_neg` preserving `>=` instead of flipping to `<=` MUST fail!
        let bogus_mult = r#"
        (assume a0 p)
        (assume a1 (not p))
        (step t1 (cl (=> (and (< -1 0) (>= x 10)) (>= (* -1 x) (* -1 10)))) :rule la_mult_neg)
        (step t2 (cl) :rule resolution :premises (a0 a1))
        "#;
        assert_eq!(
            check_alethe_proof(bogus_mult, &sig()).unwrap_err().reason,
            UnknownReason::CertificateInvalid
        );
    }
}
