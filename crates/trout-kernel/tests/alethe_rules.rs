//! Conformance vectors for the kernel's Tier 0 rule subset and certificate syntax.
use trout_kernel::{FunSort, Signature, Sort, alethe::parse_sexprs, check_alethe_proof};

/// A signature with the given constants and functions.
fn signature(consts: &[(&str, Sort)], funs: &[(&str, &[Sort], Sort)]) -> Signature {
    let mut sig = Signature::default();
    for (name, sort) in consts {
        sig.consts.insert(name.to_string(), sort.clone());
    }
    for (name, args, ret) in funs {
        let fun = FunSort {
            args: args.to_vec(),
            ret: ret.clone(),
        };
        sig.funs.insert(name.to_string(), fun);
    }
    sig
}

/// Propositional variables `a`, `b`, `c` and the literal `unrelated`.
fn bools() -> Signature {
    signature(
        &[
            ("a", Sort::Bool),
            ("b", Sort::Bool),
            ("c", Sort::Bool),
            ("unrelated", Sort::Bool),
        ],
        &[],
    )
}

// Refute the premises together with the negation of each conclusion literal.
// This makes the step under test necessary to derive the final empty clause.
fn proves(sig: &Signature, premise: &str, rule: &str, clause: &str) -> bool {
    let mut proof = String::new();
    if !premise.is_empty() {
        proof.push_str(&format!("(assume h {premise})\n"));
    }
    proof.push_str(&format!("(step s {clause} :rule {rule})\n"));
    let conclusion = parse_sexprs(clause).unwrap();
    let mut ids = String::from("s");
    for (index, lit) in conclusion[0].as_list().unwrap()[1..].iter().enumerate() {
        let id = format!("n{index}");
        let opposite = if let Some(inner) = lit
            .as_list()
            .filter(|xs| xs.len() == 2 && xs[0].as_atom() == Some("not"))
        {
            inner[1].canonical()
        } else {
            format!("(not {})", lit.canonical())
        };
        proof.push_str(&format!("(assume {id} {opposite})\n"));
        ids.push_str(&format!(" {id}"));
    }
    proof.push_str(&format!(
        "(step done (cl) :rule resolution :premises ({ids}))"
    ));
    check_alethe_proof(&proof, sig).is_ok()
}

fn check_steps(sig: &Signature, cases: &[(&str, &str, &str)]) {
    for &(premise, rule, conclusion) in cases {
        assert!(
            proves(sig, premise, rule, conclusion),
            "{rule} should justify {conclusion}"
        );
        assert!(
            !proves(sig, premise, rule, "(cl unrelated)"),
            "{rule} requires its stated conclusion"
        );
    }
}

#[test]
fn refl_axiom() {
    let mut sig = bools();
    sig.consts.insert("x".into(), Sort::Int);
    check_steps(
        &sig,
        &[("", "refl", "(cl (= a a))"), ("", "refl", "(cl (= x x))")],
    );
    assert!(!proves(&sig, "", "refl", "(cl (= a b))"));
}

#[test]
fn malformed_certificate_commands_and_attributes_are_rejected() {
    for certificate in [
        "",
        "; comment only\n",
        "atom",
        "()",
        "(",
        ")",
        "(unknown)",
        "(assume h)",
        "(assume () p)",
        "(anchor)",
        "(anchor :step h)",
        "(step s (cl))",
        "(step () (cl) :rule true)",
        "(step s (cl) :rule)",
        "(step s (cl) () true)",
        "(step s (cl) :extra ())",
        "(step s (cl) :rule ())",
        "(step s (cl) :premises id)",
        "(step s (cl) :premises (()))",
        "(step s (cl) :discharge id)",
        "(step s (cl) :discharge (()))",
        "(step s (cl) :args id)",
        "(step s (cl) :rule subproof)",
        "(anchor :step a) (step b (cl) :rule subproof)",
        "(anchor :step a) (step a (cl) :rule subproof)",
        "(step s (cl) :rule resolution :premises (missing))",
        "(assume h |symbol with spaces|)",
        "(assume s \"string with \"\"quote\"\")",
    ] {
        let err = check_alethe_proof(certificate, &Signature::default()).unwrap_err();
        assert_eq!(
            err.reason,
            trout_kernel::UnknownReason::CertificateInvalid,
            "{certificate}"
        );
    }
}

#[test]
fn rational_weights_are_exact_and_malformed_weights_fail_closed() {
    let sig = signature(&[("x", Sort::Int)], &[]);
    let cert = |weights| {
        format!(
            "(assume a (<= x 2)) (assume b (>= x 3))
        (step s (cl) :rule la_generic :premises (a b) :args ({weights}))"
        )
    };
    for weights in ["3/2 1.5", "0.5 (/ 1 2)", "(- (- 2)) 2"] {
        assert!(
            check_alethe_proof(&cert(weights), &sig).is_ok(),
            "{weights}"
        );
    }
    for weights in [
        "1 0",
        "1/0 1",
        "a/2 1",
        "1/b 1",
        "1.q 1",
        "(/ 1 0) 1",
        "() 1",
        "1",
    ] {
        assert!(
            check_alethe_proof(&cert(weights), &sig).is_err(),
            "{weights}"
        );
    }
}

#[test]
fn only_the_tier0_rule_set_is_accepted() {
    let sig = signature(&[("x", Sort::Int)], &[]);
    for rule in [
        "equiv_pos",
        "rare_rewrite",
        "trans",
        "symm",
        "cong",
        "and_pos",
        "eq_resolve",
        "la_totality",
        "arith_poly_norm_rel",
        "th_resolution",
        "pool_capacity",
        "subproof",
        "contraction",
    ] {
        let cert = format!("(assume a (= x x)) (step t1 (cl) :rule {rule} :premises (a))");
        let err = check_alethe_proof(&cert, &sig).unwrap_err();
        assert_eq!(
            err.reason,
            trout_kernel::UnknownReason::CertificateInvalid,
            "{rule}"
        );
        assert!(
            err.message
                .contains(&format!("undocumented Alethe rule `{rule}`")),
            "{rule}: {}",
            err.message
        );
    }
    let la_generic = "(assume a (<= x 2)) (assume b (>= x 3))
        (step s (cl) :rule la_generic :premises (a b) :args (1 1))";
    check_alethe_proof(la_generic, &sig).expect("la_generic certificate");
    let refl = "(assume h (not (= x x))) (step r (= x x) :rule refl)
        (step done (cl) :rule resolution :premises (h r))";
    check_alethe_proof(refl, &sig).expect("refl + resolution certificate");
}

fn removed_form_signature() -> Signature {
    signature(
        &[("x", Sort::Int), ("p", Sort::Bool), ("q", Sort::Bool)],
        &[],
    )
}

/// Requires `cert` to be rejected as `CertificateInvalid` with a message containing `cut`, the
/// fixed text that names the specific removed form, so an unrelated failure cannot satisfy it.
fn assert_certificate_invalid(cert: &str, cut: &str) {
    let err = check_alethe_proof(cert, &removed_form_signature())
        .expect_err("a form the Tier 0 prover never writes must be rejected");
    assert_eq!(err.reason, trout_kernel::UnknownReason::CertificateInvalid);
    assert!(
        err.message.contains(cut),
        "rejected, but not by the check that removes this form"
    );
}

#[test]
fn string_step_arg_is_rejected() {
    // `refl` ignores `:args`, so only the sort checker can reject the string.
    assert_certificate_invalid(
        r#"(assume h (not (= x x)))
        (step r (= x x) :rule refl :args ("w"))
        (step done (cl) :rule resolution :premises (h r))"#,
        "ill-sorted term",
    );
}

#[test]
fn clause_form_la_generic_is_rejected() {
    assert_certificate_invalid(
        "(assume a (<= x 0)) (assume b (> x 0))
        (step t (cl (not (<= x 0)) (not (> x 0))) :rule la_generic :args (1 1))
        (step r1 (cl (not (> x 0))) :rule resolution :premises (t a))
        (step done (cl) :rule resolution :premises (r1 b))",
        "requires at least one premise",
    );
}

#[test]
fn la_generic_without_weights_is_rejected() {
    assert_certificate_invalid(
        "(assume a (<= x 0)) (assume b (>= x 1))
        (step s (cl) :rule la_generic :premises (a b))",
        "one weight per premise",
    );
}

#[test]
fn la_generic_weight_count_mismatch_is_rejected() {
    assert_certificate_invalid(
        "(assume a (<= x 0)) (assume b (>= x 1))
        (step s (cl) :rule la_generic :premises (a b) :args (1))",
        "one weight per premise",
    );
}

#[test]
fn resolution_with_explicit_pivot_is_rejected() {
    assert_certificate_invalid(
        "(assume a p) (assume b (not p))
        (step s (cl) :rule resolution :premises (a b) :args (p true))",
        "takes no `:args`",
    );
}

#[test]
fn resolution_with_three_premises_is_rejected() {
    assert_certificate_invalid(
        "(assume c (cl (not p) q)) (assume a p) (assume b (not q))
        (step s (cl) :rule resolution :premises (c a b))",
        "exactly 2 premises",
    );
}

#[test]
fn resolution_with_one_premise_is_rejected() {
    assert_certificate_invalid(
        "(assume a p) (step s (cl p) :rule resolution :premises (a))",
        "exactly 2 premises",
    );
}

#[test]
fn tier0_shapes_still_accepted() {
    let sig = removed_form_signature();
    for cert in [
        "(assume h (not (= x x))) (step r (= x x) :rule refl)
        (step done (cl) :rule resolution :premises (h r))",
        "(assume a (<= x 0)) (assume b (>= x 1))
        (step s (cl) :rule la_generic :premises (a b) :args (1 1))",
        "(assume h1 (not (in_range 0 1 0 5)))
        (step t1 (cl) :rule bounds_elim :premises (h1) :args (0 1 0 5))",
    ] {
        check_alethe_proof(cert, &sig).expect("Tier 0 shape must stay accepted");
    }
}
