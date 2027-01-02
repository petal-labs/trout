//! An unprovable plain index in a contract-free function is checked at runtime
//! (trap 105) instead of being reported unknown (#212). Every other case keeps
//! today's verdict.
use trout_check::VerifierPolicy;
use trout_kernel::ProofStatus;
use trout_syntax::parse_source;
use trout_verify::{RUNTIME_CHECKED_KIND, VerificationReport, verify_workspace};

const SUM_TABLE_BODY: &str = "{
    let mut c: u32 = 0
    for i in 0..xs.len {
        c = c ^ t[(xs[i] as i64) & 15]
    }
    c
}";

fn reports(src: &str) -> Vec<VerificationReport> {
    verify_workspace(
        &[parse_source(src).unwrap()],
        &[],
        &VerifierPolicy::default(),
    )
}

fn verify(src: &str, symbol: &str) -> VerificationReport {
    reports(src)
        .into_iter()
        .find(|r| r.symbol == symbol)
        .unwrap_or_else(|| panic!("no report for {symbol}"))
}

fn sum_table(contract: &str) -> String {
    format!("fn sum_table(t: Slice[u32], xs: Slice[u8]) -> u32\n{contract}\n{SUM_TABLE_BODY}")
}

fn has_unknown_index(r: &VerificationReport) -> bool {
    r.obligations.iter().any(|o| {
        o.code == "V0402"
            && o.kind == "index_bounds"
            && matches!(o.status, ProofStatus::Unknown { .. })
    })
}

#[test]
fn sum_table_is_runtime_checked() {
    let r = verify(&sum_table(""), "sum_table");
    assert!(r.overall.is_proven(), "{r:?}");
    assert_eq!(r.runtime_checked_obligations(), 1, "{r:?}");
    assert!(!r.fully_proven(), "{r:?}");
    let checked: Vec<_> = r
        .obligations
        .iter()
        .filter(|o| o.is_runtime_checked())
        .collect();
    assert_eq!(checked.len(), 1, "{r:?}");
    let o = checked[0];
    assert_eq!(o.code, "V0104");
    assert_eq!(o.kind, RUNTIME_CHECKED_KIND);
    assert!(
        o.message
            .ends_with("index bounds checked at runtime (trap 105)"),
        "{}",
        o.message
    );
}

#[test]
fn sum_local_unchanged() {
    let src = "fn sum_local(xs: Slice[u8]) -> u32 {
    let t: Slice[u32] = [1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16]
    let mut c: u32 = 0
    for i in 0..xs.len {
        c = c ^ t[(xs[i] as i64) & 15]
    }
    c
}";
    let r = verify(src, "sum_local");
    assert!(r.fully_proven(), "{r:?}");
    assert_eq!(r.total_obligations(), 4, "{r:?}");
}

#[test]
fn required_length_is_fully_proven() {
    let r = verify(&sum_table("    req t.len >= 16"), "sum_table");
    assert!(r.fully_proven(), "{r:?}");
}

#[test]
fn contract_keeps_unknown() {
    let r = verify(&sum_table("    req xs.len >= 0"), "sum_table");
    assert!(matches!(r.overall, ProofStatus::Unknown { .. }), "{r:?}");
    assert!(has_unknown_index(&r), "{r:?}");
}

#[test]
fn index_in_contract_keeps_unknown() {
    let r = verify(
        "fn f(xs: Slice[i64], t: Slice[i64]) -> i64 req xs[0] >= 0 { t[xs[0]] }",
        "f",
    );
    assert!(!r.overall.is_proven(), "{r:?}");
}

// The callee's `req` indexes `xs`. Contracts are erased at run time, so no
// check runs there: the contract-free caller must not call it runtime-checked.
#[test]
fn callee_req_index_is_not_runtime_checked() {
    let src = "fn h(xs: Slice[i64], i: i64) -> i64 req xs[i] >= 0 { 0 }
fn hc(xs: Slice[i64], i: i64) -> i64 { h(xs, i) }";
    let r = verify(src, "hc");
    assert!(!r.overall.is_proven(), "{r:?}");
    assert_eq!(r.runtime_checked_obligations(), 0, "{r:?}");
}

// No `req`/`ens`: the loop's `inv`/`dec` alone keep the strict verdict.
#[test]
fn loop_inv_dec_alone_disables_the_rule() {
    let src = "fn g(xs: Slice[i64], ys: Slice[i64], k: i64) -> i64 {
    let mut i: i64 = 0
    while i < xs.len
        inv i >= 0
        dec xs.len - i
    {
        if ys[k] == 0 {
            return 1
        }
        i += 1
    }
    return 0
}";
    let r = verify(src, "g");
    assert!(!r.overall.is_proven(), "{r:?}");
    assert!(matches!(r.overall, ProofStatus::Unknown { .. }), "{r:?}");
    assert!(has_unknown_index(&r), "{r:?}");
    assert_eq!(r.runtime_checked_obligations(), 0, "{r:?}");
}

#[test]
fn always_out_of_range_stays_unknown() {
    let src = "fn bad(xs: Slice[i64]) -> i64 {
    let ys: Slice[i64] = [1, 2, 3]
    ys[5]
}
fn bad2(xs: Slice[i64]) -> i64 {
    xs[xs.len]
}";
    for symbol in ["bad", "bad2"] {
        let r = verify(src, symbol);
        assert!(!r.overall.is_proven(), "{r:?}");
        assert!(
            r.obligations.iter().any(|o| o.code == "V0402"
                && o.kind == "index_bounds"
                && o.message
                    .contains("index is outside the sequence on every path that reaches it")),
            "{r:?}"
        );
        assert_eq!(r.runtime_checked_obligations(), 0, "{r:?}");
    }
}

#[test]
fn mutslice_store_is_runtime_checked() {
    let r = verify(
        "fn put(xs: MutSlice[i64], i: i64) {\n    xs[i] = 0\n}",
        "put",
    );
    assert!(r.overall.is_proven(), "{r:?}");
    assert_eq!(r.runtime_checked_obligations(), 1, "{r:?}");
}

#[test]
fn bytes_index_in_full_mode() {
    let r = verify(
        "fn f(t: Slice[u32], d: Bytes) -> u32 {
    let mut c: u32 = 0
    for i in 0..d.len {
        c = c ^ t[(d[i] as i64) & 15]
    }
    c
}",
        "f",
    );
    assert!(r.overall.is_proven(), "{r:?}");
    let index: Vec<_> = r
        .obligations
        .iter()
        .filter(|o| o.kind == "index_bounds")
        .collect();
    // `d[i]` is proven by the loop range; only `t[...]` falls back to the runtime check.
    assert_eq!(index.len(), 1, "{r:?}");
    assert!(index[0].status.is_proven(), "{r:?}");
    assert_eq!(r.runtime_checked_obligations(), 1, "{r:?}");
}

#[test]
fn fixed_array_stays_unknown() {
    let r = verify("fn arr2(a: [i64; 4], k: i64) -> i64 {\n    a[k]\n}", "arr2");
    assert!(!r.overall.is_proven(), "{r:?}");
    assert_eq!(r.runtime_checked_obligations(), 0, "{r:?}");
}

#[test]
fn bytes_only_function_unchanged() {
    // Baseline at f8090c4 (base-probes.txt): `g -> checked (0 obligations)`, i.e. the
    // overall status is proven without a certificate and no obligation is generated.
    let r = verify("fn g(d: Bytes, i: i64) -> u8 {\n    d[i]\n}", "g");
    assert_eq!(
        r.overall,
        ProofStatus::proven_without_certificate(),
        "{r:?}"
    );
    assert_eq!(r.total_obligations(), 0, "{r:?}");
}

// A contract-free function promises no termination, so an unannotated `while`
// needs no measure (#212). Loops with a measure keep today's obligations.
const FIND_BODY: &str = "{
    let mut i: i64 = 0
    while i < xs.len {
        if xs[i] == want {
            return i
        }
        i += 1
    }
    return -1
}";

fn find(contract: &str) -> String {
    format!("fn find(xs: Slice[i64], want: i64) -> i64\n{contract}\n{FIND_BODY}")
}

#[test]
fn find_is_proven() {
    let r = verify(&find(""), "find");
    assert!(r.overall.is_proven(), "{r:?}");
    assert!(!r.obligations.iter().any(|o| o.code == "V0402"), "{r:?}");
}

// `j` is declared before the outer loop on purpose: this covers the
// outer-scope case. A body-local `let` that an inner loop modifies is covered
// by `nested_while_inner_let_is_proven` below.
#[test]
fn nested_while_is_proven() {
    let src = "fn nested(xs: Slice[i64], want: i64) -> i64 {
    let mut i: i64 = 0
    let mut j: i64 = 0
    while i < xs.len {
        j = 0
        while j < xs.len {
            if xs[i] +% xs[j] == want { return i }
            j += 1
        }
        i += 1
    }
    -1
}";
    let r = verify(src, "nested");
    assert!(r.overall.is_proven(), "{r:?}");
}

#[test]
fn ens_without_dec_stays_unknown() {
    let r = verify(&find("    ens ret >= -1"), "find");
    assert!(!r.overall.is_proven(), "{r:?}");
    assert!(matches!(r.overall, ProofStatus::Unknown { .. }), "{r:?}");
    assert!(r.obligations.iter().any(|o| o.code == "V0402"), "{r:?}");
}

#[test]
fn annotated_find_unchanged() {
    let src = "fn find(xs: Slice[i64], want: i64) -> i64
    ens ret >= -1
    ens ret < xs.len
{
    let mut i: i64 = 0
    while i < xs.len
        inv i >= 0
        dec xs.len - i
    {
        if xs[i] == want {
            return i
        }
        i += 1
    }
    return -1
}";
    let r = verify(src, "find");
    assert!(r.fully_proven(), "{r:?}");
    assert_eq!(r.total_obligations(), 11, "{r:?}");
}

#[test]
fn for_loop_counts_unchanged() {
    let src = "fn find(xs: Slice[i64], want: i64) -> i64 {
    for i in 0..xs.len {
        if xs[i] == want {
            return i
        }
    }
    return -1
}";
    let r = verify(src, "find");
    assert!(r.fully_proven(), "{r:?}");
    assert_eq!(r.total_obligations(), 3, "{r:?}");
}

// A variable declared inside a loop body is fresh on every iteration, so the
// loop-entry reset leaves it alone and its `let` binds it (#212).
#[test]
fn nested_while_inner_let_is_proven() {
    let src = "fn nested(xs: Slice[i64], want: i64) -> i64 {
    let mut i: i64 = 0
    while i < xs.len {
        let mut j: i64 = 0
        while j < xs.len {
            if xs[i] +% xs[j] == want { return i }
            j += 1
        }
        i += 1
    }
    -1
}";
    let r = verify(src, "nested");
    assert!(r.overall.is_proven(), "{r:?}");
}

#[test]
fn loop_local_let_with_contracts_unchanged() {
    let src = "fn total(xs: Slice[i64]) -> i64
    ens ret >= 0
{
    let mut c: i64 = 0
    let mut i: i64 = 0
    while i < xs.len
        inv i >= 0
        inv c >= 0
        inv c <= i
        dec xs.len - i
    {
        let x = xs[i]
        if x > 0 { c = c + 1 }
        i += 1
    }
    c
}";
    let r = verify(src, "total");
    assert!(r.fully_proven(), "{r:?}");
    assert_eq!(r.total_obligations(), 17, "{r:?}");
}

/// #415: the rest of the body needs no model for the index to have its runtime check.
#[test]
fn unmodeled_code_keeps_the_runtime_check() {
    let src = r#"
fn second(words: Slice[Str]) -> Option[Str] {
    if words.len < 2 {
        return None
    }
    Some(words[1])
}

fn first_is(words: Slice[Str]) -> bool {
    words[0].eq("add")
}

fn single(words: Slice[i64]) -> bool {
    words.len == 1 && words[0] == 3
}

fn breaks(words: Slice[i64], t: Slice[i64]) -> i64 {
    let mut last: i64 = 0
    for i in 0..words.len {
        match core::get(t, i) {
            Some(v) => {
                last = v
                if v == 3 {
                    break
                }
            }
            None => {
                continue
            }
        }
    }
    words[last]
}
"#;
    for (symbol, checked) in [("second", 0), ("first_is", 1), ("single", 1), ("breaks", 3)] {
        let r = verify(src, symbol);
        assert!(r.overall.is_proven(), "{r:?}");
        assert_eq!(r.runtime_checked_obligations(), checked, "{r:?}");
    }
}

#[test]
fn unmodeled_code_does_not_hide_an_index_that_always_fails() {
    let src = r#"
fn empty_only(words: Slice[Str]) -> Option[Str] {
    if words.len >= 1 {
        return None
    }
    Some(words[0])
}

fn past(words: Slice[Str]) -> Option[Str] {
    Some(words[words.len])
}
"#;
    for symbol in ["empty_only", "past"] {
        let r = verify(src, symbol);
        assert!(has_unknown_index(&r), "{r:?}");
        assert_eq!(r.runtime_checked_obligations(), 0, "{r:?}");
    }
}

#[test]
fn unmodeled_code_stays_strict_with_a_contract() {
    let src = r#"
fn bare(words: Slice[i64]) -> Option[i64]
  ens true
{
    Some(words[1])
}

fn annotated(words: Slice[i64], k: i64) -> Option[i64] {
    let mut i: i64 = 0
    while i < words.len
      inv i >= 0
      dec words.len - i
    {
        i += 1
    }
    Some(words[k])
}
"#;
    for symbol in ["bare", "annotated"] {
        let r = verify(src, symbol);
        assert!(!r.overall.is_proven(), "{r:?}");
    }
}

/// An index is only rejected when it fails on all paths, not on one of them.
#[test]
fn an_index_that_fails_on_one_path_is_runtime_checked() {
    let src = "fn f(xs: Slice[i64]) -> i64 {
    let mut i: i64 = 0
    if xs.len == 0 {
        i = 1
    }
    xs[i]
}";
    let r = verify(src, "f");
    assert!(r.overall.is_proven(), "{r:?}");
    assert_eq!(r.runtime_checked_obligations(), 1, "{r:?}");
}
