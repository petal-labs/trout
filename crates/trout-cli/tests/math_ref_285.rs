//! Reference coverage for the existing `std::math` f64 API beyond powers (issue #285).
//!
//! `fixtures/math_ref/vectors.txt` is produced by `generate.py` (MPFR for approximate functions,
//! exact rules for rounding, sign, min/max, clamp and fused multiply-add). Every row is run on the
//! MIR interpreter, Cranelift and LLVM-O3; results must be bit-identical across backends and
//! within the one-ULP contract of the reference. Wasm backends are not executed here.

use std::collections::BTreeSet;
use std::fs;
use std::path::PathBuf;
use std::process::{Command, Output};
use std::sync::atomic::{AtomicUsize, Ordering};

const FIXTURE: &str = include_str!("fixtures/math_ref/vectors.txt");
const MATH_SOURCE: &str = include_str!("../../../std/math.tr");
const STEP_LIMIT: usize = 4_000_000_000;
const MAX_ULP: u64 = 1;
const NAN_BITS: u64 = 0x7ff8_0000_0000_0000;

/// Functions whose reference result is a 0/1 flag rather than f64 bits.
const PREDICATES: [&str; 5] = [
    "is_nan",
    "is_finite",
    "is_infinite",
    "is_normal",
    "is_subnormal",
];
/// `powi`/`powf` are covered by `math_pow_281.rs`.
const COVERED_ELSEWHERE: [&str; 2] = ["powf", "powi"];
/// Integer helpers are outside the f64 API.
const INTEGER_HELPERS: [&str; 5] = ["min_i64", "max_i64", "clamp_i64", "abs_i64", "gcd"];

/// Rows where the implementation intentionally differs from the reference, with the owner and
/// reason. Empty means every difference is a failure; do not widen tolerances here.
const KNOWN_DISCREPANCIES: [(&str, &str); 0] = [];

#[derive(Clone, Debug)]
struct Row {
    name: String,
    args: Vec<u64>,
    expected: u64,
}

fn parse(text: &str) -> Vec<Row> {
    text.lines()
        .filter(|l| !l.starts_with('#') && !l.trim().is_empty())
        .map(|l| {
            let mut it = l.split_whitespace();
            let name = it.next().unwrap().to_string();
            let mut nums: Vec<u64> = it.map(|t| u64::from_str_radix(t, 16).unwrap()).collect();
            let expected = nums.pop().unwrap();
            Row {
                name,
                args: nums,
                expected,
            }
        })
        .collect()
}

fn is_const(name: &str) -> bool {
    name.chars()
        .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == '_')
}

#[derive(Debug, PartialEq, Eq)]
enum Verdict {
    Ok { ulp: u64 },
    TooFar { ulp: u64 },
    WrongZeroSign,
    WrongInfinity,
    WrongNan,
    WrongClass,
}

fn is_nan(b: u64) -> bool {
    (b & 0x7ff0_0000_0000_0000) == 0x7ff0_0000_0000_0000 && (b & 0x000f_ffff_ffff_ffff) != 0
}
fn is_inf(b: u64) -> bool {
    (b & 0x7fff_ffff_ffff_ffff) == 0x7ff0_0000_0000_0000
}
fn is_zero(b: u64) -> bool {
    (b & 0x7fff_ffff_ffff_ffff) == 0
}
fn ordered(b: u64) -> u64 {
    if b >> 63 == 1 { !b } else { b | (1 << 63) }
}

fn judge(actual: u64, expected: u64, max_ulp: u64) -> Verdict {
    if is_nan(expected) || is_nan(actual) {
        return if actual == expected {
            Verdict::Ok { ulp: 0 }
        } else {
            Verdict::WrongNan
        };
    }
    if is_zero(expected) && is_zero(actual) {
        return if actual == expected {
            Verdict::Ok { ulp: 0 }
        } else {
            Verdict::WrongZeroSign
        };
    }
    if is_inf(expected) || is_inf(actual) {
        return if actual == expected {
            Verdict::Ok { ulp: 0 }
        } else if is_inf(expected) && is_inf(actual) {
            Verdict::WrongInfinity
        } else {
            Verdict::WrongClass
        };
    }
    let ulp = ordered(actual).abs_diff(ordered(expected));
    if ulp <= max_ulp {
        Verdict::Ok { ulp }
    } else {
        Verdict::TooFar { ulp }
    }
}

/// Only these approximate functions may differ from the correctly rounded reference, by at most
/// `MAX_ULP`; everything else (predicates, rounding, sign, scaling, stepping, `sqrt`, `mul_add`)
/// must match bit-for-bit.
fn tolerance(name: &str) -> u64 {
    const APPROXIMATE: [&str; 25] = [
        "asinh",
        "acosh",
        "atanh",
        "log",
        "sin_cos",
        "sin_cos_cos",
        "to_radians",
        "to_degrees",
        "cbrt",
        "hypot",
        "exp",
        "exp2",
        "expm1",
        "ln",
        "log2",
        "log10",
        "ln_1p",
        "sin",
        "cos",
        "tan",
        "asin",
        "acos",
        "atan",
        "atan2",
        "sinh",
    ];
    if APPROXIMATE.contains(&name) || matches!(name, "cosh" | "tanh") {
        MAX_ULP
    } else {
        0
    }
}

fn expression(row: &Row) -> String {
    if is_const(&row.name) {
        return format!("core::bits(math::{})", row.name);
    }
    let x = format!("core::from_bits({})", row.args[0] as i64);
    match row.name.as_str() {
        "sin_cos" => return format!("core::bits(sin_of_pair({x}))"),
        "sin_cos_cos" => return format!("core::bits(cos_of_pair({x}))"),
        "frexp" => return format!("core::bits(frexp_fraction({x}))"),
        "frexp_exp" => return format!("frexp_exponent({x})"),
        "ldexp" => return format!("core::bits(math::ldexp({x}, {}))", row.args[1] as i64),
        _ => {}
    }
    let args: Vec<String> = row
        .args
        .iter()
        .map(|a| format!("core::from_bits({})", *a as i64))
        .collect();
    let call = format!("math::{}({})", row.name, args.join(", "));
    if PREDICATES.contains(&row.name.as_str()) {
        format!("if {call} {{ 1 }} else {{ 0 }}")
    } else {
        format!("core::bits({call})")
    }
}

fn program(rows: &[Row]) -> String {
    let mut s = String::from(
        "use std::math\n\nfn frexp_fraction(x: f64) -> f64 {\n    let (f, _e) = math::frexp(x)\n    f\n}\n\nfn frexp_exponent(x: f64) -> i64 {\n    let (_f, e) = math::frexp(x)\n    e\n}\n\nfn sin_of_pair(x: f64) -> f64 {\n    let (s, _c) = math::sin_cos(x)\n    s\n}\n\nfn cos_of_pair(x: f64) -> f64 {\n    let (_s, c) = math::sin_cos(x)\n    c\n}\n\nfn main() -> i64 ! IO {\n",
    );
    for r in rows {
        s += &format!("    println({})\n", expression(r));
    }
    s += "    0\n}\n";
    s
}

struct Project(PathBuf);

impl Project {
    fn new() -> Self {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let dir = std::env::temp_dir().join(format!(
            "trout_issue_285_{}_{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(dir.join("src")).unwrap();
        fs::write(
            dir.join("trout.toml"),
            "[package]\nname = \"issue285\"\nentry = \"src/main.tr\"\n",
        )
        .unwrap();
        Self(dir)
    }

    fn cmd(&self, args: &[&str]) -> Output {
        Command::new(env!("CARGO_BIN_EXE_trout"))
            .current_dir(&self.0)
            .args(args)
            .env_remove("TROUT_STD_PATH")
            .output()
            .unwrap()
    }
}

impl Drop for Project {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn parse_output(stdout: &str, rows: usize) -> Vec<Option<u64>> {
    let mut out: Vec<Option<u64>> = stdout
        .lines()
        .map(|l| l.trim().parse::<i64>().ok().map(|v| v as u64))
        .collect();
    out.resize(rows, None);
    out
}

fn run_native(p: &Project, label: &str, args: &[&str], bin: &str, rows: usize) -> Vec<Option<u64>> {
    let build = p.cmd(args);
    assert!(
        build.status.success(),
        "{label} build failed:\n{}",
        String::from_utf8_lossy(&build.stderr)
    );
    let run = Command::new(p.0.join(bin)).output().unwrap();
    assert!(run.status.success(), "{label} run failed");
    parse_output(&String::from_utf8(run.stdout).unwrap(), rows)
}

fn run_mir(p: &Project, rows: usize) -> Vec<Option<u64>> {
    let project = trout_check::resolve_project(&p.0).unwrap();
    let files: Vec<_> = project.files.into_iter().map(|(_, _, ast)| ast).collect();
    let mir = trout_mir::lower_to_mir("issue285", &files, &Default::default()).unwrap();
    let mut runtime = trout_runtime::SimRuntime::seeded(285);
    let output = trout_mir::interp::run_mir_fn_with_files(
        &mir,
        "trout_main",
        &[],
        STEP_LIMIT,
        runtime.files_mut(),
    )
    .unwrap();
    parse_output(&String::from_utf8(output.stdout_bytes).unwrap(), rows)
}

fn run_backends(rows: &[Row]) -> Vec<(&'static str, Vec<Option<u64>>)> {
    let p = Project::new();
    fs::write(p.0.join("src/main.tr"), program(rows)).unwrap();
    let n = rows.len();
    let cl = run_native(
        &p,
        "cranelift",
        &[
            "build",
            "--bin",
            "--backend",
            "cranelift",
            "-o",
            "app_cl",
            "src/main.tr",
        ],
        "app_cl",
        n,
    );
    let ll = run_native(
        &p,
        "llvm-O3",
        &["build", "--bin", "--release", "-o", "app_ll", "src/main.tr"],
        "app_ll",
        n,
    );
    vec![("mir", run_mir(&p, n)), ("cranelift", cl), ("llvm-O3", ll)]
}

fn pub_names(kind: &str) -> BTreeSet<String> {
    let prefix = format!("pub {kind} ");
    MATH_SOURCE
        .lines()
        .filter_map(|l| l.strip_prefix(&prefix))
        .map(|rest| {
            rest.split(|c: char| !(c.is_alphanumeric() || c == '_'))
                .next()
                .unwrap()
                .to_string()
        })
        .collect()
}

fn fixture_names() -> BTreeSet<String> {
    parse(FIXTURE).into_iter().map(|r| r.name).collect()
}

/// Every public f64 function and constant in `std::math` needs reference coverage, either here or
/// (powers) in `math_pow_281.rs`. A new export without vectors fails this test.
#[test]
fn manifest_covers_every_public_math_export() {
    let covered = fixture_names();
    let mut missing = Vec::new();
    for name in pub_names("fn").into_iter().chain(pub_names("const")) {
        if COVERED_ELSEWHERE.contains(&name.as_str()) || INTEGER_HELPERS.contains(&name.as_str()) {
            continue;
        }
        if !covered.contains(&name) {
            missing.push(name);
        }
    }
    assert!(
        missing.is_empty(),
        "exports without reference vectors: {missing:?}"
    );
}

#[test]
fn fixture_is_dense_enough_per_function() {
    let rows = parse(FIXTURE);
    let mut counts = std::collections::BTreeMap::new();
    for r in &rows {
        *counts.entry(r.name.clone()).or_insert(0usize) += 1;
    }
    for (name, n) in &counts {
        if !is_const(name) {
            assert!(*n >= 100, "{name} has only {n} vectors");
        }
    }
    assert!(rows.len() > 18000);
}

#[test]
fn judge_detects_injected_faults() {
    let one = 1.0f64.to_bits();
    // sign flip on a finite value, a quadrant error (tan sign), 2 ULP drift, fused vs. unfused
    assert_eq!(
        judge((-1.0f64).to_bits(), one, 1),
        Verdict::TooFar {
            ulp: ordered(one).abs_diff(ordered((-1.0f64).to_bits()))
        }
    );
    assert!(matches!(judge(one + 2, one, 1), Verdict::TooFar { ulp: 2 }));
    assert_eq!(judge(one + 1, one, 1), Verdict::Ok { ulp: 1 });
    let fused = 1.0f64.mul_add(1.0, 0.0).to_bits();
    let (a, b) = (1.0 + f64::EPSILON, 1.0 - f64::EPSILON / 2.0);
    let exact = a.mul_add(b, -1.0).to_bits();
    let unfused = (a * b - 1.0).to_bits();
    assert_eq!(fused, one);
    assert_ne!(judge(unfused, exact, 0), Verdict::Ok { ulp: 0 });
    assert_eq!(
        judge((-0.0f64).to_bits(), 0.0f64.to_bits(), 1),
        Verdict::WrongZeroSign
    );
    assert_eq!(judge(0x7ff0_0000_0000_0001, NAN_BITS, 1), Verdict::WrongNan);
    assert_eq!(
        judge(f64::NEG_INFINITY.to_bits(), f64::INFINITY.to_bits(), 1),
        Verdict::WrongInfinity
    );
}

fn check(rows: &[Row]) {
    let results = run_backends(rows);
    let (mir, rest) = (&results[0].1, &results[1..]);
    for (label, other) in rest {
        let diff: Vec<_> = rows
            .iter()
            .zip(mir.iter().zip(other))
            .filter(|(_, (a, b))| a != b)
            .take(5)
            .map(|(r, (a, b))| format!("{} {:x?} mir={a:x?} {label}={b:x?}", r.name, r.args))
            .collect();
        assert!(diff.is_empty(), "{label} disagrees with mir: {diff:#?}");
    }
    let mut worst = std::collections::BTreeMap::<String, u64>::new();
    let mut bad = Vec::new();
    for (row, got) in rows.iter().zip(mir) {
        let got = got.expect("missing result row");
        let known = KNOWN_DISCREPANCIES
            .iter()
            .any(|(k, _)| *k == format!("{} {:x?}", row.name, row.args));
        match judge(got, row.expected, tolerance(&row.name)) {
            Verdict::Ok { ulp } => {
                let w = worst.entry(row.name.clone()).or_insert(0);
                *w = (*w).max(ulp);
            }
            v if !known => bad.push(format!(
                "{} args={:016x?} expected={:016x} got={got:016x} {v:?}",
                row.name, row.args, row.expected
            )),
            _ => {}
        }
    }
    eprintln!("max ULP per function: {worst:?}");
    assert!(
        bad.is_empty(),
        "{} discrepancies:\n{}",
        bad.len(),
        bad.join("\n")
    );
}

/// Bounded subset (every 8th row plus all constants) kept cheap for CI.
#[test]
fn math_reference_smoke_on_all_backends() {
    let rows: Vec<Row> = parse(FIXTURE)
        .into_iter()
        .enumerate()
        .filter(|(i, r)| is_const(&r.name) || i % 8 == 0)
        .map(|(_, r)| r)
        .collect();
    check(&rows);
}

#[test]
#[ignore = "full fixture; run with --ignored"]
fn math_reference_full_on_all_backends() {
    let started = std::time::Instant::now();
    let rows = parse(FIXTURE);
    eprintln!("{} vectors, {} fixture bytes", rows.len(), FIXTURE.len());
    check(&rows);
    eprintln!("elapsed {:?}", started.elapsed());
}
