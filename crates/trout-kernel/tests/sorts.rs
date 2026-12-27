//! Certificates are checked against the obligation's signature: every clause must be
//! well-sorted before any rule sees it.
use trout_kernel::{FunSort, Signature, Sort, UnknownReason, check_alethe_proof};

/// 21 steps, no assumptions: Int numerals used as Boolean literals let `equiv_neg1`,
/// `equiv_neg2` and `resolution` derive `(= 0 1) ∨ (= 1 2) ∨ (= 0 2)`, which `la_generic`
/// then refutes, so the certificate "proves" false outright. The kernel no longer accepts the
/// `equiv_neg*` rules, but the sort check must still reject the forgery before any rule runs.
const FORGERY: &str = include_str!("fixtures/numeral_bool_forgery.alethe");

fn sig(consts: &[(&str, Sort)]) -> Signature {
    Signature {
        consts: consts
            .iter()
            .map(|(name, sort)| (name.to_string(), sort.clone()))
            .collect(),
        ..Signature::default()
    }
}

fn assert_invalid(cert: &str, sig: &Signature, term: &str) {
    let err = check_alethe_proof(cert, sig).expect_err("certificate must be rejected");
    assert_eq!(
        err.reason,
        UnknownReason::CertificateInvalid,
        "{}",
        err.message
    );
    assert!(
        err.message.contains(&format!("ill-sorted term `{term}`")),
        "message must name the ill-sorted term `{term}`: {}",
        err.message
    );
}

#[test]
fn numeral_as_formula_forgery_is_rejected() {
    assert_invalid(FORGERY, &Signature::default(), "(not 0)");
    assert_invalid(FORGERY, &sig(&[("x", Sort::Int)]), "(not 0)");
}

#[test]
fn declared_int_const_as_formula_is_rejected() {
    // Rename every numeral token 0, 1, 2 to the constants x, y, z, keeping the
    // `la_generic` weights.
    let mut cert = String::new();
    let mut token = String::new();
    for c in FORGERY.chars().chain(std::iter::once('\n')) {
        if c.is_ascii_alphanumeric() || c == '_' {
            token.push(c);
            continue;
        }
        cert.push_str(match token.as_str() {
            "0" => "x",
            "1" => "y",
            "2" => "z",
            other => other,
        });
        token.clear();
        cert.push(c);
    }
    let cert = cert.replace("la_generic :args (y)", "la_generic :args (1)");
    assert!(cert.contains("(step a (cl (= x y) (not x) (not y)) :rule equiv_neg1)"));
    assert!(cert.contains("(step b (cl (= x y) x y) :rule equiv_neg2)"));
    assert!(cert.contains(":rule la_generic :args (1))"));
    let ints = sig(&[("x", Sort::Int), ("y", Sort::Int), ("z", Sort::Int)]);
    assert_invalid(&cert, &ints, "(not x)");
}

#[test]
fn bool_symbol_in_arithmetic_is_rejected() {
    let cert = r#"
        (assume h1 (<= (+ x p) 0))
        (assume h2 (>= (+ x p) 1))
        (step t1 (cl) :rule la_generic :premises (h1 h2) :args (1 1))
    "#;
    let mixed = sig(&[("x", Sort::Int), ("p", Sort::Bool)]);
    assert_invalid(cert, &mixed, "(+ x p)");
    // The same certificate is fine once `p` is an Int.
    let ints = sig(&[("x", Sort::Int), ("p", Sort::Int)]);
    assert!(check_alethe_proof(cert, &ints).is_ok());
}

#[test]
fn undeclared_symbol_is_rejected() {
    let cert = r#"
        (assume h1 (<= x 10))
        (assume h2 (>= y 11))
        (step t1 (cl) :rule la_generic :premises (h1 h2) :args (1 1))
    "#;
    assert_invalid(cert, &sig(&[("x", Sort::Int)]), "y");
    // `:args` terms are sort-checked too.
    let weights = r#"
        (assume h1 (<= x 10))
        (assume h2 (>= x 11))
        (step t1 (cl) :rule la_generic :premises (h1 h2) :args (1 q))
    "#;
    assert_invalid(weights, &sig(&[("x", Sort::Int)]), "q");
}

#[test]
fn mismatched_equality_sorts_rejected() {
    let cert = r#"
        (assume h1 (= x true))
        (assume h2 (not (= x true)))
        (step t1 (cl) :rule resolution :premises (h1 h2))
    "#;
    assert_invalid(cert, &sig(&[("x", Sort::Int)]), "(= x true)");
}

#[test]
fn bool_equality_is_allowed() {
    let cert = r#"
        (assume h1 (= p q))
        (assume h2 (not (= p q)))
        (step t1 (cl) :rule resolution :premises (h1 h2))
    "#;
    let bools = sig(&[("p", Sort::Bool), ("q", Sort::Bool)]);
    assert!(check_alethe_proof(cert, &bools).is_ok());
}

#[test]
fn ite_requires_bool_condition_and_matching_branches() {
    let cert = |cond: &str, other: &str| {
        format!(
            "(assume h1 (<= (ite {cond} x {other}) 0))\n\
             (assume h2 (not (<= (ite {cond} x {other}) 0)))\n\
             (step t1 (cl) :rule resolution :premises (h1 h2))"
        )
    };
    let s = sig(&[("x", Sort::Int), ("y", Sort::Int), ("p", Sort::Bool)]);
    assert!(check_alethe_proof(&cert("p", "y"), &s).is_ok());
    assert_invalid(&cert("x", "y"), &s, "(ite x x y)");
    assert_invalid(&cert("p", "p"), &s, "(ite p x p)");
}

#[test]
fn named_sharing_is_not_expanded() {
    // The kernel does not read `(! term :named @p)`: `!` is a reserved head, so the whole
    // annotation is ill-sorted wherever it appears.
    let cert = r#"
        (assume h1 (! (+ x 1) :named @p_1))
        (step t1 (cl) :rule resolution :premises (h1 h1))
    "#;
    assert_invalid(cert, &sig(&[("x", Sort::Int)]), "(! (+ x 1) :named @p_1)");
}

#[test]
fn let_choice_and_unexpanded_skolems_are_rejected() {
    let s = sig(&[("x", Sort::Int), ("p", Sort::Bool)]);
    for (formula, term) in [
        ("(let ((y x)) (<= y 0))", "(let ((y x)) (<= y 0))"),
        (
            "(<= (choice ((y Int)) (<= y 0)) 0)",
            "(choice ((y Int)) (<= y 0))",
        ),
        ("(<= @purify_0 0)", "@purify_0"),
    ] {
        let cert = format!(
            "(assume h1 {formula})\n(assume h2 (not {formula}))\n\
             (step t1 (cl) :rule resolution :premises (h1 h2))"
        );
        assert_invalid(&cert, &s, term);
    }
}

#[test]
fn uninterpreted_function_application_is_sort_checked() {
    let user = Sort::Uninterpreted("UserId".into());
    let text = Sort::Uninterpreted("Str".into());
    let mut s = sig(&[
        ("uid", user.clone()),
        ("prof", text.clone()),
        ("n", Sort::Int),
    ]);
    s.funs.insert(
        "model_prof".into(),
        FunSort {
            args: vec![user],
            ret: text,
        },
    );
    let cert = |formula: &str| {
        format!(
            "(assume a0 {formula})\n(assume a1 (not {formula}))\n\
             (step t1 (cl) :rule resolution :premises (a0 a1))"
        )
    };
    assert!(check_alethe_proof(&cert("(= prof (model_prof uid))"), &s).is_ok());
    assert_invalid(&cert("(= prof (model_prof n))"), &s, "(model_prof n)");
    assert_invalid(
        &cert("(= n (model_prof uid))"),
        &s,
        "(= n (model_prof uid))",
    );
    assert_invalid(&cert("(<= prof 0)"), &s, "(<= prof 0)");
}

#[test]
fn signature_may_not_redeclare_builtins() {
    let cert = "(assume h1 (not true))\n(step t1 (cl) :rule resolution :premises (h1 h1))";
    for name in ["true", "not", "=", "cl", "7"] {
        let err = check_alethe_proof(cert, &sig(&[(name, Sort::Int)])).unwrap_err();
        assert_eq!(err.reason, UnknownReason::CertificateInvalid);
        assert!(
            err.message.contains(&format!("`{name}`")),
            "{}",
            err.message
        );
    }
}

#[test]
fn in_range_is_a_builtin_interval_predicate() {
    // `bounds_elim` matches `in_range` by name, so a signature may not give it another meaning.
    let cert = "(assume h1 (not (in_range 0 1 0 5)))\n\
                (step t1 (cl) :rule bounds_elim :premises (h1) :args (0 1 0 5))";
    let mut declared = Signature::default();
    declared.funs.insert(
        "in_range".into(),
        FunSort {
            args: vec![Sort::Int; 4],
            ret: Sort::Bool,
        },
    );
    let err = check_alethe_proof(cert, &declared).unwrap_err();
    assert_eq!(err.reason, UnknownReason::CertificateInvalid);
    assert_eq!(
        err.message,
        "signature declares `in_range`, which is a built-in"
    );
    check_alethe_proof(cert, &Signature::default()).expect("built-in `in_range`");
    let three_args = "(assume h1 (not (in_range 0 1 0)))\n\
                      (step t1 (cl) :rule bounds_elim :premises (h1) :args (0 1 0 5))";
    assert_invalid(three_args, &Signature::default(), "(in_range 0 1 0)");
    let s = sig(&[("p", Sort::Bool)]);
    let bool_arg = "(assume h1 (not (in_range 0 1 p 5)))\n\
                    (step t1 (cl) :rule bounds_elim :premises (h1) :args (0 1 0 5))";
    assert_invalid(bool_arg, &s, "(in_range 0 1 p 5)");
}

#[test]
fn declared_name_is_never_read_as_a_numeral() {
    // `+5` is an SMT-LIB symbol, but `i128::from_str` reads it as 5: `(<= (/ +5 1) 0)` is
    // satisfiable with `+5 := -1`, yet was refuted as `5 <= 0`.
    let cert = "(assume h (<= (/ +5 1) 0))\n(step t (cl) :rule la_generic :premises (h) :args (1))";
    let err = check_alethe_proof(cert, &sig(&[("+5", Sort::Real)])).unwrap_err();
    assert_eq!(err.reason, UnknownReason::CertificateInvalid);
    // Undeclared, `+5` is neither a numeral nor a symbol.
    assert_invalid(cert, &Signature::default(), "+5");
}

#[test]
fn only_plain_symbols_are_declarable() {
    let cert = "(assume h (<= x 0))\n(assume g (not (<= x 0)))\n\
                (step t (cl) :rule resolution :premises (h g))";
    for name in [
        "+5", "-3", "1/2", ".5", "-.5", "+.5", ".+5", "-1.5", "5x", ":kw", "a:b", "\"s\"", "a b",
        "a\tb", "|x|", "(x)", "a;b", "",
    ] {
        let s = sig(&[("x", Sort::Int), (name, Sort::Int)]);
        let err = check_alethe_proof(cert, &s).unwrap_err();
        assert_eq!(err.reason, UnknownReason::CertificateInvalid, "{name:?}");
        assert!(
            err.message.starts_with("signature declares"),
            "{name:?}: {}",
            err.message
        );
    }
    for name in ["y", "p_rem", "@ssa1", "x0", "a.b", "a-1", "<x>"] {
        let s = sig(&[("x", Sort::Int), (name, Sort::Int)]);
        assert!(check_alethe_proof(cert, &s).is_ok(), "{name:?}");
    }
}
