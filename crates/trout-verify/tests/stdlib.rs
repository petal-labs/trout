use std::{fs, path::Path};
use trout_check::{CheckOptions, VerifierPolicy, check_workspace, stdlib};
use trout_syntax::parse_source;
use trout_verify::{VerificationSummary, verify_workspace};

#[test]
fn loop_induction_bounds_and_decrease_are_independent_obligations() {
    let src = "fn count(n: i64) -> i64 req n >= 0 ens ret == n {
        let mut i = 0
        while i < n inv i >= 0 && i <= n dec n - i { i += 1 }
        i
    }";
    for (program, valid) in [
        (src.into(), true),
        (src.replace("i += 1", "i += 2"), false),
        (src.replace("dec n - i", "dec i"), false),
        (src.replace("let mut i = 0", "let mut i = -1"), false),
    ] {
        let reports = verify_workspace(
            &[parse_source(&program).unwrap()],
            &[],
            &VerifierPolicy::default(),
        );
        let report = &reports[0];
        assert_eq!(report.overall.is_proven(), valid, "{report:?}");
        if valid {
            for kind in [
                "loop_initiation",
                "loop_preservation",
                "loop_decrease",
                "postcondition_proven",
            ] {
                assert!(
                    report
                        .obligations
                        .iter()
                        .any(|o| o.kind == kind && o.status.is_proven()),
                    "{kind}: {report:?}"
                );
            }
        }
    }
}

#[test]
fn bounded_forall_is_instantiated_only_within_its_domain() {
    let src = "fn at(xs: Slice[i64], j: i64) -> i64
        req j >= 0 && j < xs.len
        req forall k in 0..xs.len => xs[k] >= 2
        ens ret >= 2 { xs[j] }";
    for (program, valid) in [
        (src.into(), true),
        (src.replace("0..xs.len", "1..xs.len"), false),
        (src.replace("xs[j] }", "xs[j + 1] }"), false),
    ] {
        let reports = verify_workspace(
            &[parse_source(&program).unwrap()],
            &[],
            &VerifierPolicy::default(),
        );
        assert_eq!(reports[0].overall.is_proven(), valid, "{reports:?}");
        if valid {
            assert!(
                reports[0]
                    .obligations
                    .iter()
                    .any(|o| o.kind == "index_bounds")
            );
        }
    }
}

#[test]
fn range_loops_and_generic_method_calls_verify_at_their_actual_arguments() {
    let src = "struct Pick { value: i64 }
    impl Pick { fn identity[T](self, x: T) -> T ens ret == x { x } }
    fn identity[T](x: T) -> T ens ret == x { x }
    fn use_it(p: Pick, n: i64) -> i64 req n >= 0 ens ret == n {
        let mut count = 0
        for j in 0..n inv count == j { count += 1 }
        p.identity[i64](identity[i64](count))
    }";
    for (program, valid) in [
        (src.into(), true),
        (src.replace("count += 1", "count += 2"), false),
    ] {
        let reports = verify_workspace(
            &[parse_source(&program).unwrap()],
            &[],
            &VerifierPolicy::default(),
        );
        assert_eq!(
            reports.iter().all(|r| r.overall.is_proven()),
            valid,
            "{reports:?}"
        );
    }
}

#[test]
fn for_paths_include_empty_ranges_break_continue_and_early_returns() {
    let src = "fn through(n: i64) -> i64 req n >= 0 && n <= 12 ens ret >= 0 && ret <= n {
        let mut count = 0
        for i in 0..n inv count == i {
            if i == 5 { break }
            if i == 4 { return count }
            count += 1
            if i == 3 { continue }
        }
        count
    }";
    let report = verify_workspace(
        &[parse_source(src).unwrap()],
        &[],
        &VerifierPolicy::default(),
    );
    assert!(report[0].overall.is_proven(), "{report:?}");
}

#[test]
fn fixed_array_bounds_and_quantified_postconditions() {
    for (post, valid) in [("xs[k] >= 1", true), ("xs[k] > 1", false)] {
        let source = format!(
            "fn check(xs: [i64; 4]) -> i64 req forall j in 0..4 => xs[j] >= 1
            ens forall k in 1..4 => {post} {{ xs[3] }}"
        );
        let report = verify_workspace(
            &[parse_source(&source).unwrap()],
            &[],
            &VerifierPolicy::default(),
        );
        assert_eq!(report[0].overall.is_proven(), valid, "{report:?}");
    }
}

#[test]
fn generic_calls_must_establish_the_actual_precondition() {
    let src = "fn get[T](x: T, i: i64) -> T req i >= 1 ens ret == x { x }
    fn bad(a: i64) -> i64 ens ret == a { get[i64](a, 0) }";
    let report = verify_workspace(
        &[parse_source(src).unwrap()],
        &[],
        &VerifierPolicy::default(),
    );
    assert!(!report[1].overall.is_proven(), "{report:?}");
    assert!(
        report[1]
            .obligations
            .iter()
            .any(|o| o.kind == "call_precondition" && !o.status.is_proven())
    );
}

#[test]
fn changed_aliases_floats_and_overflow_do_not_support_integer_proofs() {
    for src in [
        "fn alias(xs: MutSlice[i64], ys: Slice[i64]) -> i64 req xs.len > 0 req ys.len > 0 req forall k in 0..ys.len => ys[k] >= 1 ens ret >= 1 { xs[0] = 0\n ys[0] }",
        "fn float(xs: Slice[f64]) -> i64 req xs.len > 0 req xs[0] > 0 ens xs[0] >= 1 { 0 }",
        "fn increment(n: i64) -> i64 ens ret > n { let mut i = n\n for j in 0..1 inv i == n + j { i += 1 }\n i }",
    ] {
        let report = verify_workspace(
            &[parse_source(src).unwrap()],
            &[],
            &VerifierPolicy::default(),
        );
        assert!(!report[0].overall.is_proven(), "unsound proof for {src}");
    }
}

#[test]
fn generic_specialization_rejects_an_incompatible_explicit_argument() {
    let source = "fn id[T](v:T)->T ens ret == v { v }
        fn bad(n:i64)->i64 ens ret == n { id[f64](n) }";
    let reports = verify_workspace(
        &[parse_source(source).unwrap()],
        &[],
        &VerifierPolicy::default(),
    );
    assert!(!reports[1].overall.is_proven());
}

#[test]
fn shipped_stdlib_meets_its_strict_proof_floor() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../std");
    let mut paths: Vec<_> = fs::read_dir(root)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|path| path.extension().is_some_and(|ext| ext == "tr"))
        .collect();
    paths.sort();

    let inputs = paths
        .into_iter()
        .map(|path| {
            let source = fs::read_to_string(&path).unwrap();
            let ast = parse_source(&source)
                .unwrap_or_else(|err| panic!("{}: {}", path.display(), err.message));
            (path, source, ast)
        })
        .collect();
    let files: Vec<_> = stdlib::link(inputs)
        .unwrap()
        .into_iter()
        .map(|(_, _, ast)| ast)
        .collect();
    let checked = check_workspace(
        &files,
        &[],
        CheckOptions {
            strict_verify: true,
        },
    );
    assert!(checked.diagnostics.is_empty(), "{:?}", checked.diagnostics);

    let reports = verify_workspace(&files, &[], &VerifierPolicy::default());
    for report in &reports {
        assert!(report.overall.is_proven(), "{report:#?}");
        // A runtime-checked obligation counts as proven, so assert it separately:
        // shipped std must stay fully proven.
        assert!(report.fully_proven(), "{report:#?}");
        assert_eq!(
            report.proven_obligations(),
            report.total_obligations(),
            "{report:#?}"
        );
    }
    let summary = VerificationSummary::from_reports(&reports);
    // High-water marks from `trout verify --strict --json std/*.tr`.
    assert!(summary.proven_symbols >= 50, "{summary:?}");
    assert!(summary.total_obligations >= 111, "{summary:?}");
}
