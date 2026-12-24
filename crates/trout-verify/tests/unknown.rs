//! Distinguish a checked proof, a replayed counterexample and a genuinely
//! unsupported obligation. A failing exit code alone cannot tell them apart.
use trout_check::VerifierPolicy;
use trout_kernel::{ProofStatus, UnknownReason, ValidatedCounterexample};
use trout_syntax::parse_source;
use trout_verify::{VerificationReport, verify_workspace};

const SPEND: &str = "fn spend(n: i64) -> i64 req n >= 1 ens ret >= 0 { n - 1 }";

fn verify(src: &str) -> VerificationReport {
    let src = format!("{SPEND}\n{src}");
    verify_workspace(
        &[parse_source(&src).unwrap()],
        &[],
        &VerifierPolicy::default(),
    )
    .pop()
    .unwrap()
}

fn refuted(src: &str, code: &str) -> ValidatedCounterexample {
    let report = verify(src);
    let ProofStatus::Refuted { counterexample } = &report.overall else {
        panic!("expected refutation of {src}\n{report:?}");
    };
    assert!(counterexample.validated);
    assert!(
        report
            .obligations
            .iter()
            .any(|o| o.code == code && o.status == report.overall),
        "{report:?}"
    );
    counterexample.clone()
}

fn proven(src: &str) {
    let r = verify(src);
    assert!(
        r.overall.is_proven()
            && r.obligations.iter().any(|o| matches!(
                o.kind,
                "call_precondition" | "pool_capacity_proven" | "postcondition_proven"
            )),
        "{src}\n{r:?}"
    );
}

#[test]
fn replay_uses_caller_inputs_and_the_actual_branch() {
    let ce = refuted(
        "fn caller(x: i64) -> i64 req x >= -2 {
        if x < 0 { spend(x + 1) } else { 0 }
    }",
        "V0101",
    );
    let x = ce.inputs["x"].parse::<i64>().unwrap();
    assert!((-2..0).contains(&x));
    assert_eq!(ce.inputs.len(), 1);
    let ce = refuted(
        "fn caller(x: i64) -> i64 req x >= 1 ens ret >= 1 { spend(x) }",
        "V0104",
    );
    assert_eq!(ce.inputs["x"], "1");
    assert_eq!(ce.observed["ret"], "0");
    proven("fn caller(x: i64) -> i64 req x >= 2 ens ret >= 1 { spend(x) }");
}

#[test]
fn pool_witness_respects_the_callers_lower_bound() {
    let src = "fn book(mut p: @stack) -> i64 ! Alloc(p) req p.remaining() >= 128 { 0 }
        fn caller(mut q: @stack) -> i64 ! Alloc(q) req q.remaining() >= 127 { book(mut q) }";
    let ce = refuted(src, "V0101");
    assert_eq!(ce.inputs["q.remaining"], "127");
    proven(&src.replace("127", "128"));
}

#[test]
fn machine_arithmetic_reports_executable_overflow() {
    let ce = refuted(
        "fn caller(n: i64) -> i64 req n >= 0 { spend(n + 1) }",
        "V0108",
    );
    assert_eq!(ce.inputs["n"], i64::MAX.to_string());
    refuted(
        "fn caller() -> i64 { let n = -9223372036854775807 - 1\n spend(-n) }",
        "V0108",
    );
    proven("fn caller(n: i64) -> i64 req n >= 0 && n < 9223372036854775807 { spend(n + 1) }");
}

#[test]
fn no_invented_witness_when_replay_is_inconclusive() {
    for src in [
        "fn caller(x: i64) -> i64 req x >= -5 && x <= 5 { if 2 * x == 1 { spend(0) } else { 1 } }",
        "fn caller(x: i64, y: i64) -> i64 { spend(x * y) }",
    ] {
        let r = verify(src);
        assert!(
            matches!(
                r.overall,
                ProofStatus::Unknown {
                    reason: UnknownReason::UnsupportedTheory,
                    ..
                }
            ),
            "{r:?}"
        );
    }
}

#[test]
fn fixed_ranges_preserve_values_and_exit_control() {
    refuted(
        "fn caller() -> i64 { let mut n = 1\n for i in 0..2 { spend(n)\n n -= 1 }\n 0 }",
        "V0101",
    );
    proven(
        "fn caller() -> i64 ens ret == 3 {
        let mut n = 0
        for i in 0..6 {
            if i == 2 { continue }
            if i == 4 { break }
            n += 1
        }
        n
    }",
    );
    proven("fn caller() -> i64 ens ret == 2 { for i in 0..4 { if i == 2 { return i } }\n 0 }");
    proven("fn caller() -> i64 ens ret == 1 { for i in 2..1 { spend(0) }\n 1 }");
    proven("fn caller() -> i64 ens ret == 1 { for i in 0..1000000000 { spend(1) }\n 1 }");
}

#[test]
fn allocations_in_fixed_ranges_consume_bytes_once_per_iteration() {
    let src = "fn caller() -> i64 ens ret == 0 {
        pool p = StackPool::fixed(109)
        for i in 0..2 { let xs = p.alloc_slice[i64](4, 0) }
        0
    }";
    let ce = refuted(src, "V0101");
    assert_eq!(ce.observed["available_bytes"], "54");
    proven(&src.replace("109", "110"));
    refuted(
        "fn caller() -> i64 { pool p = StackPool::fixed(64)\n let xs = p.alloc_slice[i64](-1, 0)\n xs.len }",
        "V0101",
    );
}

#[test]
fn scalar_match_checks_only_the_selected_arm() {
    refuted(
        "fn caller() -> i64 { match 1 { 1 => spend(0), _ => 0, } }",
        "V0101",
    );
    proven("fn caller() -> i64 { match true { true => spend(1), _ => spend(0), } }");
    proven("fn caller(x: i64) -> i64 req x >= 0 { match x { 0 => 0, _ => spend(x), } }");
    let ce = refuted(
        "fn caller(x: i64) -> i64 req x >= 0 { match x { 0 => spend(x), _ => 1, } }",
        "V0101",
    );
    assert_eq!(ce.inputs["x"], "0");
}

#[test]
fn known_call_targets_preserve_their_preconditions() {
    for body in [
        "let f = if true { spend } else { id }\n f(ARG)",
        "let f = { spend }\n f(ARG)",
        "let f = choose()\n f(ARG)",
        "let f = |x| spend(x)\n f(ARG)",
        "apply(|n| spend(n), ARG)",
        "let unused = (spend(ARG), 2)\n 0",
        "Budget { left: ARG }.debit()",
    ] {
        let src = format!(
            "fn id(n: i64) -> i64 {{ n }}
            fn choose() -> fn(i64) -> i64 {{ spend }}
            fn apply(f: fn(i64) -> i64, n: i64) -> i64 {{ f(n) }}
            struct Budget {{ left: i64 }}
            impl Budget {{ fn debit(self) -> i64 req self.left > 0 {{ self.left - 1 }} }}
            fn caller() -> i64 {{ {body} }}"
        );
        refuted(&src.replace("ARG", "0"), "V0101");
        proven(&src.replace("ARG", "1"));
    }
}

#[test]
fn function_value_resolution_never_skips_computation() {
    let r = verify(
        "fn choose() -> fn(i64) -> i64 req false { spend }
        fn caller() -> i64 { let f = choose()\n f(1) }",
    );
    assert!(matches!(r.overall, ProofStatus::Refuted { .. }), "{r:?}");
    for src in [
        "fn caller() -> i64 { let f = |x| spend(x - 1)\n f(1) }",
        "fn caller(b: bool) -> i64 { let f = if b { spend } else { spend }\n f(0) }",
        "fn caller() -> i64 { let f = { spend(0)\n spend }\n f(1) }",
    ] {
        let r = verify(src);
        assert!(!r.overall.is_proven(), "{r:?}");
    }
}

#[test]
fn exact_integer_arguments_and_index_bounds() {
    for (bad, good) in [
        ("0 as i64", "1 as i64"),
        ("1 / 2", "3 / 2"),
        ("6 % 3", "7 % 3"),
    ] {
        refuted(&format!("fn caller() -> i64 {{ spend({bad}) }}"), "V0101");
        proven(&format!("fn caller() -> i64 {{ spend({good}) }}"));
    }
    refuted("fn caller() -> i64 { spend(1 / 0) }", "V0108");
    let ce = refuted(
        "fn caller() -> i64 { let xs = [1, 2]\n spend(xs[2]) }",
        "V0101",
    );
    assert_eq!(ce.observed["index"], "2");
    proven("fn caller() -> i64 { let xs = [1, 2]\n spend(xs[1]) }");
    let r = verify("fn caller() -> i64 { spend(256 as u8) }");
    assert!(!r.overall.is_proven(), "{r:?}");
}

#[test]
fn fields_form_distinct_witnesses_and_track_mutable_calls() {
    let ce = refuted(
        "struct X { n: i64 }
        fn caller(x: X, x__n: i64) -> i64 req x__n > 0 { spend(x.n) }",
        "V0101",
    );
    assert!(ce.inputs["x.n"].parse::<i64>().unwrap() < 1);
    assert!(ce.inputs["x__n"].parse::<i64>().unwrap() > 0);
    let src = "struct Budget { amount: i64 }
        impl Budget { fn debit(mut self) -> i64 req self.amount >= 1 {
            self.amount -= 1
            self.amount
        } }
        fn caller() -> i64 ens ret == 0 {
            let mut b = Budget { amount: 1 }
            for i in 0..2 { b.debit() }
            b.amount
        }";
    refuted(src, "V0101");
    proven(&src.replace("amount: 1", "amount: 2"));
}

#[test]
fn scalar_postconditions_use_the_same_rules_as_calls() {
    for (body, expected) in [
        ("4 / 2", 2),
        ("2 as i64", 2),
        ("-5 / 2", -2),
        ("-5 % 2", -1),
    ] {
        proven(&format!(
            "fn test() -> i64 ens ret == {expected} {{ {body} }}"
        ));
        refuted(
            &format!("fn test() -> i64 ens ret == 0 {{ {body} }}"),
            "V0104",
        );
    }
    proven("fn test(b: bool) -> i64 ens ret >= 2 { match b { true => 2, false => 3, } }");
    refuted(
        "fn test(n:i64) -> i64 ens ret >= 1 {match n {0=>0, _=>3,}}",
        "V0104",
    );
    proven("fn test(n:i64) -> i64 req n >= 2 { spend(n / 2) }");
    refuted("fn test(n:i64) -> i64 req n >= 1 { spend(n / 2) }", "V0101");
    proven("fn test(n:i64) -> i64 req n <= -3 { spend(n / -3) }");
    refuted("fn test(n:i64) -> i64 { spend(n / 0) }", "V0108");
}

#[test]
fn replay_short_ranges_and_compound_assignments() {
    let ce = refuted(
        "fn caller(x:i64) -> i64 req x > 0 {
        for i in 0..x { spend(i) }
        0
    }",
        "V0101",
    );
    assert!(ce.inputs["x"].parse::<i64>().unwrap() > 0);
    let ce = refuted(
        "fn caller(n:i64) -> i64 req n >= 0 {
        let mut x = n
        x += 1
        spend(x)
    }",
        "V0108",
    );
    assert_eq!(ce.inputs["n"], i64::MAX.to_string());
    refuted(
        "fn caller() -> i64 ens ret == 2 { let mut x=0\n for i in 0..3 { x += 1 }\n x }",
        "V0104",
    );
}

#[test]
fn local_callback_witnesses_replay_at_the_actual_invocation() {
    for target in ["spend", "|x| spend(x)"] {
        let src = format!("fn caller(n:i64) -> i64 req n >= 0 {{ let f = {target}\n f(n) }}");
        assert_eq!(refuted(&src, "V0101").inputs["n"], "0");
        proven(&src.replace("n >= 0", "n >= 1"));
    }
}

#[test]
fn resource_limits_override_concrete_failures() {
    let r = verify("@rlimit(0)\nfn caller(n: i64) -> i64 { spend(0) }");
    assert!(
        matches!(
            r.overall,
            ProofStatus::Unknown {
                reason: UnknownReason::RlimitExceeded,
                ..
            }
        ),
        "{r:?}"
    );
}
