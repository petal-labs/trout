//! Conformance vectors for the kernel's propositional, equality and order rules.
use trout_kernel::{alethe::parse_sexprs, check_alethe_proof};

// Refute the premises together with the negation of each conclusion literal.
// This makes the step under test necessary to derive the final empty clause.
fn proves(premise: &str, rule: &str, clause: &str) -> bool {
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
    check_alethe_proof(&proof).is_ok()
}

fn check_steps(cases: &[(&str, &str, &str)]) {
    for &(premise, rule, conclusion) in cases {
        assert!(
            proves(premise, rule, conclusion),
            "{rule} should justify {conclusion}"
        );
        assert!(
            !proves(premise, rule, "(cl unrelated)"),
            "{rule} requires its stated conclusion"
        );
    }
}

#[test]
fn propositional_axioms() {
    check_steps(&[
        ("", "true", "(cl true)"),
        ("", "false", "(cl (not false))"),
        ("", "not_not", "(cl (not (not (not a))) a)"),
        ("", "and_pos :args (1)", "(cl (not (and a b)) b)"),
        ("", "and_pos", "(cl (not (and a b)) a)"),
        ("", "and_neg", "(cl (and a b) (not a) (not b))"),
        ("", "or_pos", "(cl (not (or a b)) a b)"),
        ("", "or_neg", "(cl (or a b) (not b))"),
        ("", "implies_pos", "(cl (not (=> a b)) (not a) b)"),
        ("", "implies_neg1", "(cl (=> a b) a)"),
        ("", "implies_neg2", "(cl (=> a b) (not b))"),
        ("", "equiv_pos1", "(cl (not (= a b)) a (not b))"),
        ("", "equiv_pos2", "(cl (not (= a b)) (not a) b)"),
        ("", "equiv_neg1", "(cl (= a b) (not a) (not b))"),
        ("", "equiv_neg2", "(cl (= a b) a b)"),
        ("", "tautology", "(cl a (not a))"),
    ]);
}

#[test]
fn elimination_and_equality() {
    check_steps(&[
        ("(not (not a))", "not_not :premises (h)", "(cl a)"),
        ("(and a b)", "and :premises (h) :args (0)", "(cl a)"),
        ("(and a b)", "and_elim :premises (h)", "(cl b)"),
        ("(or a b)", "or :premises (h)", "(cl a b)"),
        ("(not (or a b))", "not_or :premises (h)", "(cl (not b))"),
        (
            "(not (or a b))",
            "not_or :premises (h) :args (0)",
            "(cl (not a))",
        ),
        ("(=> a b)", "implies :premises (h)", "(cl (not a) b)"),
        ("(not (=> a b))", "not_implies1 :premises (h)", "(cl a)"),
        (
            "(not (=> a b))",
            "not_implies2 :premises (h)",
            "(cl (not b))",
        ),
        ("(= a b)", "equiv1 :premises (h)", "(cl (not a) b)"),
        ("(= a b)", "equiv2 :premises (h)", "(cl a (not b))"),
        ("(not (= a b))", "not_equiv1 :premises (h)", "(cl a b)"),
        (
            "(not (= a b))",
            "not_equiv2 :premises (h)",
            "(cl (not a) (not b))",
        ),
        ("(cl a a)", "contraction :premises (h)", "(cl a)"),
        ("(cl a b)", "reordering :premises (h)", "(cl b a)"),
        ("", "refl", "(cl (= a a))"),
        ("", "eq_reflexive", "(cl (= a a))"),
        ("(= a b)", "symm :premises (h)", "(cl (= b a))"),
        (
            "",
            "eq_transitive",
            "(cl (not (= a b)) (not (= c b)) (= a c))",
        ),
        ("", "eq_congruent", "(cl (not (= b a)) (= (f a x) (f b x)))"),
        (
            "",
            "eq_congruent_pred",
            "(cl (not (= a b)) (not (p a)) (p b))",
        ),
        ("", "la_totality", "(cl (<= a b) (<= b a))"),
        (
            "",
            "la_disequality",
            "(cl (= a b) (not (<= a b)) (not (<= b a)))",
        ),
    ]);
}

#[test]
fn rewrites_preserve_equalities_and_order_under_their_premises() {
    check_steps(&[
        (
            "(= x y)",
            "rare_rewrite :premises (h)",
            "(cl (= (f x) (f y)))",
        ),
        (
            "(= y x)",
            "rare_rewrite :premises (h)",
            "(cl (= (f x) (f y)))",
        ),
        ("", "eq_simplify", "(cl (= (= x x) true))"),
        ("", "eq_simplify", "(cl (= (= 3/2 1.25) false))"),
        ("", "eq_simplify", "(cl (= (= x y) (= y x)))"),
        ("", "bool_simplify", "(cl (= (ite false a b) b))"),
        (
            "",
            "bool_simplify",
            "(cl (= (=> (and a b) c) (or (not a) (not b) c)))",
        ),
        ("", "poly_norm", "(cl (= (- x y z) (+ x (- y) (- z))))"),
        ("", "comp_simplify", "(cl (= (= x y) (not (not (= y x)))))"),
        (
            "",
            "la_mult_pos",
            "(cl (=> (and (> 2 0) (< x y)) (< (* 2 x) (* 2 y))))",
        ),
        (
            "",
            "la_mult_neg",
            "(cl (=> (and (< -2 0) (< x y)) (> (* -2 x) (* -2 y))))",
        ),
    ]);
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
        let err = check_alethe_proof(certificate).unwrap_err();
        assert_eq!(
            err.reason,
            trout_kernel::UnknownReason::CertificateInvalid,
            "{certificate}"
        );
    }
}

#[test]
fn rational_weights_are_exact_and_malformed_weights_fail_closed() {
    let cert = |weights| {
        format!(
            "(assume a (<= x 2)) (assume b (>= x 3))
        (step s (cl) :rule la_generic :premises (a b) :args ({weights}))"
        )
    };
    for weights in ["3/2 1.5", "0.5 (/ 1 2)", "(- (- 2)) 2"] {
        assert!(check_alethe_proof(&cert(weights)).is_ok(), "{weights}");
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
        assert!(check_alethe_proof(&cert(weights)).is_err(), "{weights}");
    }
}
