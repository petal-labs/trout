//! Regression and capability tests for UI C3 (#186):
//! - Multi-column integer UI layout loops prove strictly under default `@rlimit`.
//! - `@rlimit(...)` predictably scales symbolic path/DNF/FM solver budgets (`V0401`).
//! - Remaining Tier 0 verifier boundaries (`f32`/`f64`, `Slice[f32]`, `slice[i].field`) produce
//!   clear `V0402` diagnostics pointing at the exact offending source span.

use trout_check::VerifierPolicy;
use trout_kernel::{ProofStatus, UnknownReason};
use trout_syntax::{SourceFileMap, parse_source};
use trout_verify::verify_workspace;

fn verify_src(src: &str, policy: &VerifierPolicy) -> Vec<trout_verify::VerificationReport> {
    let ast = parse_source(src).expect("parse Trout test source");
    verify_workspace(&[ast], &[], policy)
}

#[test]
fn multi_column_integer_ui_layout_loops_prove_strictly_under_default_rlimit() {
    let src = r#"
pub fn layout_rows_for(
    mut col_x: Slice[i64],
    mut col_y: Slice[i64],
    mut col_w: Slice[i64],
    mut col_h: Slice[i64],
    mut col_r: Slice[i64],
    mut col_bw: Slice[i64],
    mut col_fill: Slice[i64],
    mut col_clip: Slice[i64],
    n: i64,
    viewport_w: i64,
    viewport_h: i64,
    scroll_y: i64,
    row_h: i64,
) -> i64
  req n >= 0 && n <= 10000
  req n <= col_x.len && n <= col_y.len && n <= col_w.len && n <= col_h.len
  req n <= col_r.len && n <= col_bw.len && n <= col_fill.len && n <= col_clip.len
  req viewport_w >= 0 && viewport_w <= 1000000
  req viewport_h >= 0 && viewport_h <= 1000000
  req scroll_y >= 0 && scroll_y <= 1000000
  req row_h >= 1 && row_h <= 1000
  ens ret == n
{
    for i in 0..n
      inv 0 <= i && i <= n
    {
        col_x[i] = 16
        col_y[i] = (i *% row_h) -% scroll_y
        col_w[i] = viewport_w
        col_h[i] = row_h
        col_r[i] = 6
        col_bw[i] = 1
        col_fill[i] = 0x161b22ff
        col_clip[i] = viewport_h
    }
    n
}

pub fn layout_rows_while(
    mut col_x: Slice[i64],
    mut col_y: Slice[i64],
    mut col_w: Slice[i64],
    mut col_h: Slice[i64],
    mut col_r: Slice[i64],
    mut col_bw: Slice[i64],
    n: i64,
    viewport_w: i64,
    row_h: i64,
) -> i64
  req n >= 0 && n <= 10000
  req n <= col_x.len && n <= col_y.len && n <= col_w.len
  req n <= col_h.len && n <= col_r.len && n <= col_bw.len
  req viewport_w >= 0 && viewport_w <= 1000000
  req row_h >= 1 && row_h <= 1000
  ens ret == n
{
    let mut i: i64 = 0
    while i < n
      inv 0 <= i && i <= n
      dec n - i
    {
        col_x[i] = 0
        col_y[i] = i *% row_h
        col_w[i] = viewport_w
        col_h[i] = row_h
        col_r[i] = 4
        col_bw[i] = 1
        i += 1
    }
    i
}
"#;
    let reports = verify_src(src, &VerifierPolicy::default());
    assert_eq!(reports.len(), 2);
    for r in &reports {
        assert!(
            r.overall.is_proven(),
            "expected `{}` to prove strictly under default rlimit, got {:#?}",
            r.symbol,
            r
        );
        assert_eq!(r.unknown_obligations(), 0, "{r:#?}");
        assert_eq!(r.refuted_obligations(), 0, "{r:#?}");
        assert!(r.proven_obligations() >= 6, "{r:#?}");
    }
}

#[test]
fn rlimit_scales_path_budget_predictably() {
    // 4 sequential boolean-like branches -> 2^4 = 16 paths.
    // Under @rlimit(5_000), max_paths = 6 -> V0401 RlimitExceeded.
    // Under @rlimit(100_000), max_paths = 128 -> Proven.
    let src = r#"
@rlimit(5000)
pub fn tight_budget(a: i64, b: i64, c: i64, d: i64) -> i64
  req a >= 0 && b >= 0 && c >= 0 && d >= 0
  req a <= 100 && b <= 100 && c <= 100 && d <= 100
  ens ret >= 0 && ret <= 4
{
    let mut s: i64 = 0
    if a > 50 { s += 1 }
    if b > 50 { s += 1 }
    if c > 50 { s += 1 }
    if d > 50 { s += 1 }
    s
}

@rlimit(100000)
pub fn roomy_budget(a: i64, b: i64, c: i64, d: i64) -> i64
  req a >= 0 && b >= 0 && c >= 0 && d >= 0
  req a <= 100 && b <= 100 && c <= 100 && d <= 100
  ens ret >= 0 && ret <= 4
{
    let mut s: i64 = 0
    if a > 50 { s += 1 }
    if b > 50 { s += 1 }
    if c > 50 { s += 1 }
    if d > 50 { s += 1 }
    s
}
"#;
    let reports = verify_src(src, &VerifierPolicy::default());
    let tight = reports.iter().find(|r| r.symbol == "tight_budget").unwrap();
    assert!(
        matches!(
            &tight.overall,
            ProofStatus::Unknown {
                reason: UnknownReason::RlimitExceeded,
                ..
            }
        ),
        "expected tight_budget to hit RlimitExceeded, got {tight:#?}"
    );
    assert!(
        tight.obligations.iter().any(|o| o.code == "V0401"),
        "expected V0401 on tight_budget: {tight:#?}"
    );

    let roomy = reports.iter().find(|r| r.symbol == "roomy_budget").unwrap();
    assert!(
        roomy.overall.is_proven(),
        "expected roomy_budget to prove cleanly, got {roomy:#?}"
    );
}

#[test]
fn remaining_verifier_boundaries_emit_clear_diagnostics_with_exact_spans() {
    let src = r#"
pub struct Rect {
    x: i64,
    y: i64,
}

pub fn read_float_slice(xs: Slice[f32], i: i64) -> i64
  req i >= 0 && i < xs.len
  ens ret >= 0
{
    let _v = xs[i]
    0
}

pub fn read_struct_slice(rects: Slice[Rect], i: i64) -> i64
  req i >= 0 && i < rects.len
  ens ret >= 0
{
    let x = rects[i].x
    if x < 0 { 0 } else { x }
}

pub fn float_param(v: f64) -> i64
  ens ret == 0
{
    let _ = v
    0
}
"#;
    let map = SourceFileMap::new("boundaries.tr", src);
    let reports = verify_src(src, &VerifierPolicy::default());

    let float_slice = reports
        .iter()
        .find(|r| r.symbol == "read_float_slice")
        .unwrap();
    assert!(
        matches!(
            &float_slice.overall,
            ProofStatus::Unknown {
                reason: UnknownReason::UnsupportedTheory,
                detail
            } if detail.contains("f32") && detail.contains("floating-point slice")
        ),
        "expected clear f32 slice boundary diagnostic, got {float_slice:#?}"
    );
    let fs_ob = float_slice
        .obligations
        .iter()
        .find(|o| !o.status.is_proven())
        .unwrap();
    assert_eq!(fs_ob.code, "V0402");
    assert_eq!(map.line_col(fs_ob.span.start).line, 11);

    let struct_slice = reports
        .iter()
        .find(|r| r.symbol == "read_struct_slice")
        .unwrap();
    assert!(
        matches!(
            &struct_slice.overall,
            ProofStatus::Unknown {
                reason: UnknownReason::UnsupportedTheory,
                detail
            } if detail.contains("struct-element slice") && detail.contains("Structure-of-Arrays")
        ),
        "expected clear struct-slice boundary diagnostic, got {struct_slice:#?}"
    );
    let ss_ob = struct_slice
        .obligations
        .iter()
        .find(|o| !o.status.is_proven())
        .unwrap();
    assert_eq!(ss_ob.code, "V0402");
    assert_eq!(map.line_col(ss_ob.span.start).line, 19);

    let fparam = reports.iter().find(|r| r.symbol == "float_param").unwrap();
    assert!(
        matches!(
            &fparam.overall,
            ProofStatus::Unknown {
                reason: UnknownReason::UnsupportedTheory,
                detail
            } if detail.contains("f64") && detail.contains("floating-point")
        ),
        "expected clear f64 parameter boundary diagnostic, got {fparam:#?}"
    );
    let fp_ob = fparam
        .obligations
        .iter()
        .find(|o| !o.status.is_proven())
        .unwrap();
    assert_eq!(fp_ob.code, "V0402");
    assert_eq!(map.line_col(fp_ob.span.start).line, 23);
}
