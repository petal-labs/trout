//! Independent reference vectors for `std::math::powi` / `powf` (issue #281, epic #280).
//!
//! The fixture (`fixtures/math_pow/vectors.txt`) holds exact-rational reference results rounded
//! once to nearest-even; regenerate with `fixtures/math_pow/generate.py`. The default test runs
//! the ten-pair smoke set (20 checks) on MIR, Cranelift and LLVM release. The full 4,010-pair
//! grid (8,020 results per backend) is an opt-in diagnostic:
//!
//! ```sh
//! TROUT_MATH_POW_FULL=1 cargo test -p trout-cli --test math_pow_281 -- --ignored --nocapture
//! ```
//!
//! The diagnostic reports actual deviations and does not bless incorrect results. Accuracy
//! assertions are switched on per family (`ENFORCE_*`) once #283 / #284 correct or confirm it.

use std::fs;
use std::path::PathBuf;
use std::process::{Command, Output};
use std::sync::atomic::{AtomicUsize, Ordering};

/// A family is enforced once its correction lands: powi in #283, powf in #284.
const ENFORCE_POWI: bool = true;
const ENFORCE_POWF: bool = true;
const MAX_ULP: u64 = 1;
const STEP_LIMIT: usize = 4_000_000_000;

const FIXTURE: &str = include_str!("fixtures/math_pow/vectors.txt");
const EDGE_FIXTURE: &str = include_str!("fixtures/math_pow/powi_edges.txt");

/// The ten pairs from the issue, a subset of the grid or exact-small cases.
const SMOKE: [(u64, i64, u64); 10] = [
    (0x4024000000000000, -10, 0x3ddb7cdfd9d7bdbb),
    (0x4024000000000000, -100, 0x2b2bff2ee48e0530),
    (0x4024000000000000, -199, 0x169e9e369aa2b597),
    (0x3ff199999999999a, 100, 0x40caea4e6126bb95),
    (0x3ff3333333333333, 100, 0x4193beceda168ae7),
    (0x3ff3333333333333, 190, 0x430f7bd95cf9e225),
    (0x3feccccccccccccd, -3, 0x3ff5f2a7db7a8e92),
    (0x3fd3333333333333, 11, 0x3ebdb867dcfe5e3f),
    (0x4008000000000000, 4, 0x4054400000000000),
    (0x3ff199999999999a, 1, 0x3ff199999999999a),
];

#[derive(Clone, Copy, Debug)]
struct Vector {
    base: u64,
    exp: i64,
    expected: u64,
}

fn parse_fixture() -> Vec<Vector> {
    parse_vectors(FIXTURE)
}

fn parse_vectors(text: &str) -> Vec<Vector> {
    text.lines()
        .filter(|l| !l.starts_with('#') && !l.trim().is_empty())
        .map(|l| {
            let mut it = l.split_whitespace();
            Vector {
                base: u64::from_str_radix(it.next().unwrap(), 16).unwrap(),
                exp: it.next().unwrap().parse().unwrap(),
                expected: u64::from_str_radix(it.next().unwrap(), 16).unwrap(),
            }
        })
        .collect()
}

/// Verdict for one result against its reference bits.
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
        // NaN payload policy: exact bits, since Trout canonicalizes NaNs.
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

struct Project(PathBuf);

impl Project {
    fn new() -> Self {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let dir = std::env::temp_dir().join(format!(
            "trout_issue_281_{}_{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(dir.join("src")).unwrap();
        fs::write(
            dir.join("trout.toml"),
            "[package]\nname = \"issue281\"\nentry = \"src/main.tr\"\n",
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

/// One `println(core::bits(...))` per vector and operation: powi first, then powf.
fn program(vectors: &[Vector], with_powf: bool) -> String {
    let mut s = String::from("use std::math\n\nfn main() -> i64 ! IO {\n");
    for v in vectors {
        let base = format!("core::from_bits({})", v.base as i64);
        s += &format!("    println(core::bits(math::powi({base}, {})))\n", v.exp);
    }
    for v in vectors.iter().filter(|_| with_powf) {
        let base = format!("core::from_bits({})", v.base as i64);
        s += &format!("    println(core::bits(math::powf({base}, {}.0)))\n", v.exp);
    }
    s += "    0\n}\n";
    s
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
    let mir = trout_mir::lower_to_mir("issue281", &files, &Default::default()).unwrap();
    let mut runtime = trout_runtime::SimRuntime::seeded(281);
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

/// Results per backend, in `program` order. Wasm backends are not executed here (no pinned
/// engine in this harness); they are reported as untested rather than silently passing.
fn run_backends(vectors: &[Vector], with_powf: bool) -> Vec<(&'static str, Vec<Option<u64>>)> {
    let rows = vectors.len() * if with_powf { 2 } else { 1 };
    let p = Project::new();
    fs::write(p.0.join("src/main.tr"), program(vectors, with_powf)).unwrap();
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
        rows,
    );
    let ll = run_native(
        &p,
        "llvm-O3",
        &["build", "--bin", "--release", "-o", "app_ll", "src/main.tr"],
        "app_ll",
        rows,
    );
    let mir = run_mir(&p, rows);
    vec![("mir", mir), ("cranelift", cl), ("llvm-O3", ll)]
}

struct Report {
    max_ulp: [u64; 2],
    inexact: [Vec<Vector>; 2],
    failures: [Vec<(Vector, Option<u64>, Verdict)>; 2],
    missing: usize,
}

fn evaluate(vectors: &[Vector], results: &[Option<u64>]) -> Report {
    let mut r = Report {
        max_ulp: [0; 2],
        inexact: [Vec::new(), Vec::new()],
        failures: [Vec::new(), Vec::new()],
        missing: 0,
    };
    for (i, got) in results.iter().enumerate() {
        let fam = i / vectors.len();
        let v = vectors[i % vectors.len()];
        let Some(actual) = *got else {
            r.missing += 1;
            r.failures[fam].push((v, None, Verdict::WrongClass));
            continue;
        };
        match judge(actual, v.expected, MAX_ULP) {
            Verdict::Ok { ulp } => {
                r.max_ulp[fam] = r.max_ulp[fam].max(ulp);
                if ulp > 0 {
                    r.inexact[fam].push(v);
                }
            }
            verdict => {
                if let Verdict::TooFar { ulp } = verdict {
                    r.max_ulp[fam] = r.max_ulp[fam].max(ulp);
                }
                r.failures[fam].push((v, Some(actual), verdict));
            }
        }
    }
    r
}

fn check_backends(vectors: &[Vector], print: bool, with_powf: bool) {
    let backends = run_backends(vectors, with_powf);
    let first = &backends[0].1;
    for (name, res) in &backends {
        let report = evaluate(vectors, res);
        assert_eq!(report.missing, 0, "{name}: missing result rows");
        assert_eq!(res, first, "backend disagreement: {name} vs mir");
        if print {
            for (fam, label) in
                ["powi", "powf"]
                    .iter()
                    .enumerate()
                    .take(if with_powf { 2 } else { 1 })
            {
                let worst = report.failures[fam]
                    .iter()
                    .min_by_key(|(v, ..)| v.exp.abs());
                eprintln!(
                    "{name:10} {label}: {} not correctly rounded (first: {:?})",
                    report.inexact[fam].len(),
                    report.inexact[fam]
                        .first()
                        .map(|v| (format!("{:016x}", v.base), v.exp))
                );
                eprintln!(
                    "{name:10} {label}: max {:>4} ulp, {:>4}/{} outside {MAX_ULP} ulp, smallest failing: {:?}",
                    report.max_ulp[fam],
                    report.failures[fam].len(),
                    vectors.len(),
                    worst.map(|(v, a, _)| (
                        format!("{:016x}", v.base),
                        v.exp,
                        format!("{:016x}", v.expected),
                        a.map(|a| format!("{a:016x}"))
                    ))
                );
            }
        }
        if ENFORCE_POWI {
            assert!(report.failures[0].is_empty(), "{name}: powi failures");
        }
        if ENFORCE_POWF && with_powf {
            assert!(report.failures[1].is_empty(), "{name}: powf failures");
        }
    }
    eprintln!(
        "untested targets: wasm32-wasip1, wasm32-unknown-unknown (no pinned engine in harness)"
    );
}

#[test]
fn fixture_covers_smoke_and_full_grid() {
    let v = parse_fixture();
    assert_eq!(v.len(), 4010);
    for (base, exp, expected) in SMOKE {
        let row = v.iter().find(|r| r.base == base && r.exp == exp);
        if let Some(row) = row {
            assert_eq!(row.expected, expected, "{base:x}^{exp}");
        }
    }
    // Each grid base/exponent is a single-rounded exact power: identities hold exactly.
    for r in &v {
        if r.exp == 1 {
            assert_eq!(r.expected, r.base);
        }
        if r.exp == 0 {
            assert_eq!(f64::from_bits(r.expected), 1.0);
        }
    }
}

#[test]
fn judge_detects_defects_and_accepts_one_ulp() {
    let one = 1.0f64.to_bits();
    assert_eq!(judge(one + 1, one, 1), Verdict::Ok { ulp: 1 });
    assert_eq!(judge(one - 1, one, 1), Verdict::Ok { ulp: 1 });
    assert_eq!(judge(one + 2, one, 1), Verdict::TooFar { ulp: 2 });
    let neg = (-1.0f64).to_bits();
    assert_eq!(judge(neg - 2, neg, 1), Verdict::TooFar { ulp: 2 });
    assert_eq!(judge(1 << 63, 0, 1), Verdict::WrongZeroSign);
    assert_eq!(judge(0, 1 << 63, 1), Verdict::WrongZeroSign);
    let nan = 0x7ff8_0000_0000_0000u64;
    assert_eq!(judge(nan | 1, nan, 1), Verdict::WrongNan);
    assert_eq!(judge(one, nan, 1), Verdict::WrongNan);
    let inf = f64::INFINITY.to_bits();
    assert_eq!(judge(inf, inf, 1), Verdict::Ok { ulp: 0 });
    assert_eq!(judge(inf | (1 << 63), inf, 1), Verdict::WrongInfinity);
    assert_eq!(judge(f64::MAX.to_bits(), inf, 1), Verdict::WrongClass);
    // Ordered-bit distance is continuous across zero.
    assert_eq!(judge(1, 1 << 63 | 1, 1), Verdict::TooFar { ulp: 3 });
}

#[test]
fn missing_rows_are_detected() {
    let v = parse_fixture();
    let mut res: Vec<Option<u64>> = v.iter().chain(v.iter()).map(|r| Some(r.expected)).collect();
    assert_eq!(evaluate(&v, &res).missing, 0);
    res[7] = None;
    assert_eq!(evaluate(&v, &res).missing, 1);
    res.truncate(10);
    let padded = parse_output("", v.len() * 2);
    assert_eq!(evaluate(&v, &padded).missing, v.len() * 2);
}

#[test]
fn powi_powf_smoke_reference_vectors() {
    let vectors: Vec<Vector> = SMOKE
        .iter()
        .map(|&(base, exp, expected)| Vector {
            base,
            exp,
            expected,
        })
        .collect();
    check_backends(&vectors, true, true);
}

#[test]
#[ignore = "full 4,010-pair diagnostic; set TROUT_MATH_POW_FULL=1"]
fn powi_powf_full_reference_grid() {
    if std::env::var("TROUT_MATH_POW_FULL").is_err() {
        eprintln!("skipped: TROUT_MATH_POW_FULL not set");
        return;
    }
    check_backends(&parse_fixture(), true, true);
}

#[test]
fn powi_edge_vectors_are_exact_on_all_backends() {
    let edges = parse_vectors(EDGE_FIXTURE);
    assert!(edges.len() > 4000);
    check_backends(&edges, true, false);
}

const POWF_FRACTIONAL: &str = include_str!("fixtures/math_pow/powf_fractional.txt");

/// MPFR-referenced `powf` rows with fractional, huge and boundary exponents (#284).
#[test]
fn powf_fractional_vectors_match_reference_on_all_backends() {
    let rows: Vec<(u64, u64, u64)> = POWF_FRACTIONAL
        .lines()
        .filter(|l| !l.starts_with('#') && !l.trim().is_empty())
        .map(|l| {
            let mut it = l
                .split_whitespace()
                .map(|t| u64::from_str_radix(t, 16).unwrap());
            (it.next().unwrap(), it.next().unwrap(), it.next().unwrap())
        })
        .collect();
    assert!(rows.len() > 1500);
    let mut src = String::from("use std::math\n\nfn main() -> i64 ! IO {\n");
    for (b, e, _) in &rows {
        src += &format!(
            "    println(core::bits(math::powf(core::from_bits({}), core::from_bits({}))))\n",
            *b as i64, *e as i64
        );
    }
    src += "    0\n}\n";
    let p = Project::new();
    fs::write(p.0.join("src/main.tr"), src).unwrap();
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
    let mir = run_mir(&p, n);
    assert_eq!(mir, cl, "cranelift disagrees with mir");
    assert_eq!(mir, ll, "llvm-O3 disagrees with mir");
    let (mut max, mut inexact, mut bad) = (0, 0, Vec::new());
    for ((b, e, want), got) in rows.iter().zip(&mir) {
        let got = got.expect("missing result row");
        match judge(got, *want, MAX_ULP) {
            Verdict::Ok { ulp } => {
                max = max.max(ulp);
                inexact += usize::from(ulp > 0);
            }
            v => bad.push((
                format!("{b:016x}"),
                format!("{e:016x}"),
                format!("{want:016x}"),
                format!("{got:016x}"),
                v,
            )),
        }
    }
    eprintln!("powf fractional: max {max} ulp, {inexact}/{n} not correctly rounded");
    assert!(
        bad.is_empty(),
        "{} rows outside contract, first: {:?}",
        bad.len(),
        bad.first()
    );
}
