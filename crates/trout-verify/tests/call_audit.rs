use trout_check::VerifierPolicy;
use trout_kernel::ProofStatus;
use trout_syntax::parse_source;
use trout_verify::{VerificationReport, verify_workspace};

fn verify(src: &str) -> Vec<VerificationReport> {
    verify_workspace(
        &[parse_source(src).unwrap()],
        &[],
        &VerifierPolicy::default(),
    )
}

fn report<'a>(reports: &'a [VerificationReport], name: &str) -> &'a VerificationReport {
    reports.iter().find(|r| r.symbol == name).unwrap()
}

fn refuted(reports: &[VerificationReport], name: &str) {
    let r = report(reports, name);
    assert!(
        matches!(&r.overall, ProofStatus::Refuted { counterexample } if counterexample.validated),
        "{r:?}"
    );
    assert!(
        r.obligations
            .iter()
            .any(|o| o.code == "V0101" && o.status == r.overall),
        "{r:?}"
    );
}

fn proven(reports: &[VerificationReport], name: &str) {
    let r = report(reports, name);
    assert!(
        r.overall.is_proven() && r.obligations.iter().any(|o| o.kind == "call_precondition"),
        "{r:?}"
    );
}

#[test]
fn static_call_spellings_preserve_the_contract() {
    let reports = verify(
        "spec Budget { pub fn spend(left: i64) -> i64 req left >= 1 }
        impl Budget { pub fn spend(left: i64) -> i64 { left - 1 } }
        fn debit(n: i64) -> i64 req n > 0 { n - 1 }
        fn bare() -> i64 { debit(0) }
        fn qualified() -> i64 { Budget::spend(0) }
        fn guarded(n: i64) -> i64 req n > 0 { Budget::spend(n) }",
    );
    refuted(&reports, "bare");
    refuted(&reports, "qualified");
    proven(&reports, "guarded");

    let spec_only = verify(
        "spec Budget { pub fn spend(left: i64) -> i64 req left >= 1 }
        fn client() -> i64 { Budget::spend(0) }",
    );
    refuted(&spec_only, "client");
}

#[test]
fn function_arguments_check_the_value_passed_by_the_callback_invoker() {
    let reports = verify(
        "spec Budget { pub fn spend(left: i64) -> i64 req left >= 1 }
        impl Budget { pub fn spend(left: i64) -> i64 { left - 1 } }
        fn apply(f: fn(i64) -> i64, n: i64) -> i64 { f(n - 1) }
        fn forward(g: fn(i64) -> i64, n: i64) -> i64 { apply(g, n) }
        fn bad() -> i64 { apply(Budget::spend, 1) }
        fn forwarded() -> i64 { forward(Budget::spend, 1) }
        fn ok() -> i64 { apply(Budget::spend, 2) }",
    );
    refuted(&reports, "bad");
    refuted(&reports, "forwarded");
    proven(&reports, "ok");
}

#[test]
fn user_methods_named_like_pool_builtins_are_still_checked() {
    let reports = verify(
        "struct Budget { amount: i64 }
        impl Budget { fn remaining(self) -> i64 req self.amount > 0 { self.amount - 1 } }
        fn bad() -> i64 { let b = Budget { amount: 0 }\n b.remaining() }
        fn ok() -> i64 { let b = Budget { amount: 1 }\n b.remaining() }",
    );
    refuted(&reports, "bad");
    proven(&reports, "ok");
}

#[test]
fn ordinary_postconditions_cannot_select_the_rollback_proof_by_identifier() {
    let reports = verify(
        "fn spend(n: i64) -> i64 req n >= 1 { n - 1 }
        fn bad_call(dep_edges: i64) -> i64 ens ret == dep_edges { spend(0) }
        fn wrong(dep_edges: i64) -> i64 ens ret == dep_edges { 5 }
        fn correct(dep_edges: i64) -> i64 ens ret == dep_edges { dep_edges }",
    );
    for name in ["bad_call", "wrong"] {
        let r = report(&reports, name);
        assert!(!r.overall.is_proven(), "{r:?}");
    }
    assert!(report(&reports, "correct").overall.is_proven());
}

#[test]
fn capacity_checks_use_the_actual_pool_length_and_bound() {
    let reports = verify("fn reserve(mut p: @stack) -> i64 ! Alloc(p) req p.remaining() >= 128 { 0 }
        fn fill(mut p: @stack, n: i64) -> i64 ! Alloc(p)
            req p.remaining() >= layout_of[i64](n) { 0 }
        fn small() -> i64 { pool a = StackPool::fixed(256)\n pool p = StackPool::fixed(32)\n reserve(mut p) }
        fn exact() -> i64 { pool p = StackPool::fixed(128)\n reserve(mut p) }
        fn short() -> i64 { pool p = StackPool::fixed(54)\n fill(mut p, 4) }
        fn enough() -> i64 { pool p = StackPool::fixed(55)\n fill(mut p, 4) }");
    refuted(&reports, "small");
    refuted(&reports, "short");
    proven(&reports, "exact");
    proven(&reports, "enough");
}

#[test]
fn local_aliases_and_effectful_callbacks_do_not_erase_requirements() {
    let reports = verify(
        "fn spend(n: i64) -> i64 req n > 0 { n - 1 }
        fn invoke(f: fn(i64) -> i64) ! IO { println(f(0)) }
        fn bad() ! IO { invoke(spend) }
        fn alias() -> i64 { if true { let f = spend\n f(0) } else { 0 } }
        fn skipped() -> i64 { if false { spend(0) } else { 0 } }",
    );
    refuted(&reports, "bad");
    refuted(&reports, "alias");
    proven(&reports, "skipped");
}

#[test]
fn inline_clauses_do_not_disappear_behind_a_named_spec() {
    let reports = verify(
        "spec Budget { pub fn spend(n: i64) -> i64 ens ret == n - 1 }
        impl Budget { pub fn spend(n: i64) -> i64 req n >= 1 { n - 1 } }
        fn bad() -> i64 { Budget::spend(0) }
        fn ok() -> i64 { Budget::spend(1) }
        spec Count { pub fn value() -> i64 ens ret >= 0 }
        impl Count { pub fn value() -> i64 ens ret == 5 { 4 } }",
    );
    refuted(&reports, "bad");
    proven(&reports, "ok");
    assert!(!report(&reports, "Count::value").overall.is_proven());
}

#[test]
fn invalid_arguments_cannot_be_proved_by_overflow_or_a_different_variable() {
    let reports = verify(
        "struct X { n: i64 }
        fn spend(left: i64) -> i64 req left >= 1 { left - 1 }
        fn unrelated(x: X, x__n: i64) -> i64 req x__n >= 1 { spend(x.n) }
        fn related(x: X, x__n: i64) -> i64 req x.n >= 1 { spend(x.n) }
        fn overflow() -> i64 { let x = 9223372036854775807\n spend(x + 1) }
        fn safe() -> i64 { let x = 9223372036854775806\n spend(x + 1) }",
    );
    for name in ["unrelated", "overflow"] {
        let r = report(&reports, name);
        assert!(!r.overall.is_proven(), "{r:?}");
    }
    proven(&reports, "related");
    proven(&reports, "safe");
}

#[test]
fn pool_guards_and_allocations_are_specific_to_a_path_and_pool() {
    let reports = verify(
        "spec Size { pub fn book(mut p: @stack) -> i64 ! Alloc(p) req p.remaining() >= 128 }
        impl Size { pub fn book(mut p: @stack) -> i64 ! Alloc(p) { 0 } }
        fn guarded(mut p: @stack) -> i64 ! Alloc(p) {
            if p.remaining() < 128 { return 0 }
            Size::book(mut p)
        }
        fn weak() -> i64 {
            pool p = StackPool::fixed(64)
            if p.remaining() < 10 { return 0 }
            Size::book(mut p)
        }
        fn consumed() -> i64 {
            pool p = StackPool::fixed(140)
            let xs = p.alloc_slice[i64](4, 0)
            Size::book(mut p)
        }
        fn twice() -> i64 {
            pool p = StackPool::fixed(64)
            let a = p.alloc_slice[i64](4, 0)
            let b = p.alloc_slice[i64](4, 0)
            b.len
        }
        fn negative() -> i64 {
            pool p = StackPool::fixed(64)
            let xs = p.alloc_slice[i64](-9, 0)
            xs.len
        }
        fn exact() -> i64 { pool p = StackPool::fixed(128)\n Size::book(mut p) }",
    );
    for name in ["weak", "consumed", "twice"] {
        refuted(&reports, name);
    }
    assert!(!report(&reports, "negative").overall.is_proven());
    proven(&reports, "guarded");
    proven(&reports, "exact");
}

#[test]
fn indirect_calls_and_loop_iterations_cannot_drop_obligations() {
    let reports = verify(
        "fn spend(n: i64) -> i64 req n >= 1 { n }
        fn choose() -> fn(i64) -> i64 { spend }
        fn returned() -> i64 { let f = choose()\n f(0) }
        fn branch() -> i64 { let f = if true { spend } else { spend }\n f(0) }
        fn block() -> i64 { let f = { spend }\n f(0) }
        fn repeat() -> i64 ens ret >= 0 {
            pool p = StackPool::fixed(64)
            for i in 0..2 { let xs = p.alloc_slice[i64](4, 0) }
            0
        }",
    );
    for name in ["returned", "branch", "block", "repeat"] {
        let r = report(&reports, name);
        assert!(!r.overall.is_proven(), "{r:?}");
    }
}

#[test]
fn argument_arithmetic_is_checked_for_generics_and_negation() {
    let reports = verify(
        "fn spend(n: i64) -> i64 req n >= 1 { n }
        fn generic[T](n: i64) -> i64 req n >= 1 { n }
        fn overflow() -> i64 { let n = 9223372036854775807\n generic[i64](n + 1) }
        fn neg_min() -> i64 { let n = -9223372036854775807 - 1\n spend(-n) }
        fn safe() -> i64 { let n = -9223372036854775807\n generic[i64](-n) }",
    );
    for name in ["overflow", "neg_min"] {
        let r = report(&reports, name);
        assert!(!r.overall.is_proven(), "{r:?}");
    }
    proven(&reports, "safe");
}

#[test]
fn a_value_parameter_and_a_contracted_function_can_share_a_name() {
    let reports = verify(
        "struct Mark { n: i64 }
        fn fill(n: i64) -> i64 req n > 0 { n - 1 }
        spec Bound { pub fn fill(n: i64) -> i64 req n > 0 }
        impl Bound { pub fn fill(n: i64) -> i64 { n - 1 } }
        fn apply(f: fn(i64) -> i64) -> i64 { f(0) }
        fn consume(m: Mark) -> i64 { m.n }
        fn values(fill: Mark, n: i64) { for i in 0..n { let _ = consume(fill) } }
        fn direct() -> i64 { fill(0) }
        fn qualified(fill: i64) -> i64 { apply(Bound::fill) }
        fn callback() -> i64 { apply(fill) }
        fn alias() -> i64 { let g = fill\n apply(g) }
        fn rebound(fill: Mark) -> i64 { if true { let fill = Bound::fill\n fill(0) } else { 0 } }",
    );
    assert!(report(&reports, "values").obligations.is_empty());
    for bad in ["direct", "callback", "alias"] {
        refuted(&reports, bad);
    }
    let qualified = report(&reports, "qualified");
    assert!(
        qualified
            .obligations
            .iter()
            .any(|o| o.kind == "call_precondition" && !o.status.is_proven())
    );
    assert!(!report(&reports, "rebound").overall.is_proven());
}
