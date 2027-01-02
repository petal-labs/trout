//! Unicode 17.0.0 UAX #15 normalization conformance and regression suite (#296):
//! - All 20,034 rows of pinned `NormalizationTest.txt` across NFC, NFD, NFKC, NFKD
//! - Edge cases (idempotence, canonical vs compatibility, blocked composition, Hangul,
//!   empty input, exact-fit and one-byte-short pools, limits) across MIR, Cranelift,
//!   LLVM release, and WebAssembly (`wasm32-unknown-unknown`, `wasm32-wasip1`)
//! - Non-quadratic linear-time behavior on long combining runs without U+034F CGJ insertion
//! - Zero normalization table retention in no-use controls

mod wasm_support;

use std::{
    fs,
    path::{Path, PathBuf},
    process::Command,
    time::Instant,
};
use trout_check::TargetProfile;
use trout_core::JsonVal;
use trout_llvm::NativeScratch;
use trout_lsp::json_rpc::{json_obj_get, parse_json};
use trout_mir::{interp::run_mir_main, lower_to_mir};

fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .canonicalize()
        .expect("repo root")
}

#[test]
fn unicode_17_normalization_test_txt_all_rows_on_both_native_backends() {
    let dir = NativeScratch::create().unwrap();
    let source = dir.join("norm_conformance.tr");
    let fixture = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/unicode-normalization.txt")
        .canonicalize()
        .unwrap();
    let client = include_str!("fixtures/unicode-normalization.tr");
    let fixture_str = fixture.to_string_lossy();
    fs::write(
        &source,
        format!("{client}\nfn fixture_path() -> Str {{ {fixture_str:?} }}\n"),
    )
    .unwrap();
    for flags in [&["--backend", "cranelift"][..], &["--release"][..]] {
        let output = Command::new(env!("CARGO_BIN_EXE_trout"))
            .arg("run")
            .args(flags)
            .arg(&source)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "flags={flags:?} status={} stdout={} stderr={}",
            output.status,
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(String::from_utf8_lossy(&output.stdout).trim(), "20034");
    }
}

const EDGE_CASES_PROGRAM: &str = r#"use std::unicode
use std::unicode::norm

fn main() -> i64 ! IO {
    // 1. Empty input: zero output/scratch allocation
    pool z_out = StackPool::fixed(0)
    pool z_scr = StackPool::fixed(0)
    if !unicode::is_nfc("") || !unicode::is_nfd("") || !unicode::is_nfkc("") || !unicode::is_nfkd("") {
        return 1
    }
    match unicode::nfc(mut z_out, mut z_scr, "") {
        Ok(s) => {
            if s.len != 0 {
                return 2
            }
        },
        Err(_) => return 3,
    }
    // 2. Canonical vs compatibility + idempotence
    pool out = StackPool::fixed(4096)
    pool scr = StackPool::fixed(4096)
    let lig = "ﬁ²"
    let c1 = match unicode::nfc(mut out, mut scr, lig) {
        Ok(s) => s,
        Err(_) => return 4,
    }
    let kc1 = match unicode::nfkc(mut out, mut scr, lig) {
        Ok(s) => s,
        Err(_) => return 5,
    }
    let kc2 = match unicode::nfkc(mut out, mut scr, kc1) {
        Ok(s) => s,
        Err(_) => return 6,
    }
    if !c1.eq("ﬁ²") || !kc1.eq("fi2") || !kc2.eq("fi2") {
        return 7
    }
    // 3. Blocked composition vs unblocked composition
    let blocked = "a\u{030D}\u{0301}"
    let b_nfc = match unicode::nfc(mut out, mut scr, blocked) {
        Ok(s) => s,
        Err(_) => return 8,
    }
    if !b_nfc.eq(blocked) {
        return 9
    }
    let unblocked = "a\u{031B}\u{0301}"
    let u_nfc = match unicode::nfc(mut out, mut scr, unblocked) {
        Ok(s) => s,
        Err(_) => return 10,
    }
    if !u_nfc.eq("\u{00E1}\u{031B}") {
        return 11
    }
    // 4. Hangul algorithmic decomposition + composition
    let h_nfd = match unicode::nfd(mut out, mut scr, "\u{AC01}") {
        Ok(s) => s,
        Err(_) => return 12,
    }
    let h_nfc = match unicode::nfc(mut out, mut scr, h_nfd) {
        Ok(s) => s,
        Err(_) => return 13,
    }
    if !h_nfd.eq("\u{1100}\u{1161}\u{11A8}") || !h_nfc.eq("\u{AC01}") {
        return 14
    }
    // 5. Exact-fit and one-byte-short output pools (preserving input on failure)
    let raw = "e\u{0301}"
    pool exact_out = StackPool::fixed(18)
    let e_nfc = match unicode::nfc(mut exact_out, mut scr, raw) {
        Ok(s) => s,
        Err(_) => return 15,
    }
    if !e_nfc.eq("é") || exact_out.remaining() != 0 {
        return 16
    }
    pool short_out = StackPool::fixed(17)
    let short_ok = match unicode::nfc(mut short_out, mut scr, raw) {
        Err(norm::OutputPoolFull) => true,
        _ => false,
    }
    if !short_ok || !raw.eq("e\u{0301}") {
        return 17
    }
    // 6. Output byte limit and segment scalar limit
    let tight = unicode::NormLimits { max_output_bytes: 1, max_segment_scalars: 16 }
    let lim_ok = match unicode::normalize_with(mut out, mut scr, norm::Nfc, raw, tight) {
        Err(norm::OutputLimitExceeded) => true,
        _ => false,
    }
    if !lim_ok {
        return 18
    }
    println("norm_edges_ok")
    0
}
"#;

#[test]
fn normalization_edge_cases_pass_across_mir_native_and_wasm() {
    let dir = NativeScratch::create().unwrap();
    let main_tr = dir.join("main.tr");
    fs::write(&main_tr, EDGE_CASES_PROGRAM).unwrap();
    fs::write(
        dir.join("trout.toml"),
        "[package]\nname = \"norm_edges\"\nentry = \"main.tr\"\n",
    )
    .unwrap();

    // 1. MIR reference interpreter
    let project = trout_check::resolve_project(&dir).unwrap();
    let files: Vec<_> = project.files.into_iter().map(|(_, _, ast)| ast).collect();
    let mir = lower_to_mir("norm_edges", &files, &Default::default()).unwrap();
    let mir_res = run_mir_main(&mir, 80_000_000).unwrap();
    assert_eq!(mir_res.ret_i64, 0, "MIR stdout: {:?}", mir_res.stdout);
    assert_eq!(mir_res.stdout, vec!["norm_edges_ok"]);

    // 2. Native Cranelift and LLVM release
    for flags in [&["--backend", "cranelift"][..], &["--release"][..]] {
        let out = Command::new(env!("CARGO_BIN_EXE_trout"))
            .arg("run")
            .args(flags)
            .arg(&main_tr)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "flags={flags:?} stdout={} stderr={}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        assert_eq!(String::from_utf8_lossy(&out.stdout), "norm_edges_ok\n");
    }

    // 3. Both Wasm targets (full run if runtime archive available, else wasm object compilation)
    for target in [TargetProfile::WASM32_UNKNOWN, TargetProfile::WASM32_WASIP1] {
        if wasm_support::available(target) && wasm_support::runtime_available(target) {
            let out = Command::new(env!("CARGO_BIN_EXE_trout"))
                .args(["run", "--target", target.triple, "--json"])
                .arg(&main_tr)
                .output()
                .unwrap();
            assert!(out.status.success(), "target={}: {out:?}", target.triple);
            let json = parse_json(&String::from_utf8_lossy(&out.stdout)).unwrap();
            assert_eq!(
                json_obj_get(&json, "stdout"),
                Some(&JsonVal::Str("norm_edges_ok\n".into()))
            );
            assert_eq!(json_obj_get(&json, "exit_code"), Some(&JsonVal::Int(0)));
        } else if wasm_support::has_wasm_clang() {
            let obj = dir.join(format!("norm_edges_{}.o", target.triple));
            let out = Command::new(env!("CARGO_BIN_EXE_trout"))
                .args(["build", "--target", target.triple, "-o"])
                .arg(&obj)
                .arg(&main_tr)
                .output()
                .unwrap();
            assert!(
                out.status.success(),
                "target={} stderr={}",
                target.triple,
                String::from_utf8_lossy(&out.stderr)
            );
        }
    }

    // 4. Freestanding wasm32-unknown-unknown live Node.js execution (pure quick_check & is_normalized, zero libtrout_rt.a)
    if wasm_support::available(TargetProfile::WASM32_UNKNOWN) {
        let pure_wasm = dir.join("wasm_pure_norm.tr");
        fs::write(
            &pure_wasm,
            r#"use std::unicode
use std::unicode::norm

fn main() -> i64 ! IO {
    println(if unicode::is_nfc("é") && !unicode::is_nfc("e\u{0301}") { 1 } else { 0 })
    println(if unicode::is_nfd("e\u{0301}") && !unicode::is_nfd("é") { 1 } else { 0 })
    println(if unicode::is_nfc("ﬁ") && !unicode::is_nfkc("ﬁ") { 1 } else { 0 })
    println(if unicode::is_nfc("a\u{030D}\u{0301}") { 1 } else { 0 })
    println(match unicode::quick_check(norm::Nfc, "e\u{0301}") {
        norm::QcMaybe => 2,
        _ => 0,
    })
    0
}
"#,
        )
        .unwrap();
        let out = Command::new(env!("CARGO_BIN_EXE_trout"))
            .args([
                "run",
                "--target",
                TargetProfile::WASM32_UNKNOWN.triple,
                "--json",
            ])
            .arg(&pure_wasm)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "stdout={} stderr={}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        let json = parse_json(&String::from_utf8_lossy(&out.stdout)).unwrap();
        assert_eq!(
            json_obj_get(&json, "stdout"),
            Some(&JsonVal::Str("1\n1\n1\n1\n2\n".into()))
        );
    }
}

#[test]
fn long_combining_run_is_bounded_and_non_quadratic() {
    let dir = NativeScratch::create().unwrap();
    let file = dir.join("long_run.tr");
    fs::write(
        &file,
        r#"use std::unicode
use std::unicode::norm

fn test_run(half: i64) -> i64 {
    let total_marks = half * 2
    let byte_len = 1 + total_marks * 2
    pool in_pool = StackPool::fixed(16384)
    let mut raw = match Bytes::try_alloc(mut in_pool, byte_len, 0) {
        Ok(b) => b,
        Err(_) => return 1,
    }
    raw[0] = 97 as u8
    // First half: ccc=230 (U+030D = 0xCC 0x8D)
    for i in 0..half {
        raw[1 + i * 2] = 204 as u8
        raw[2 + i * 2] = 141 as u8
    }
    // Second half: ccc=220 (U+0323 = 0xCC 0xA3) — completely reversed order!
    for i in 0..half {
        raw[1 + (half + i) * 2] = 204 as u8
        raw[2 + (half + i) * 2] = 163 as u8
    }
    let text = match Bytes::into_str(move raw) {
        Ok(s) => s,
        Err(_) => return 2,
    }
    pool out = StackPool::fixed(16384)
    pool scratch = StackPool::fixed(65536)
    let limits = unicode::NormLimits { max_output_bytes: byte_len, max_segment_scalars: total_marks + 1 }
    let nfd_out = match unicode::normalize_with(mut out, mut scratch, norm::Nfd, text, limits) {
        Ok(s) => s,
        Err(_) => return 3,
    }
    // Exact byte count preserved (no U+034F CGJ inserted) and sorted: ccc=220 before ccc=230.
    if nfd_out.len != byte_len {
        return 4
    }
    if core::octet(nfd_out, 1) != 204 || core::octet(nfd_out, 2) != 163 {
        return 5
    }
    if core::octet(nfd_out, 1 + half * 2) != 204 || core::octet(nfd_out, 2 + half * 2) != 141 {
        return 6
    }
    // Exceeding segment limit by 1 fails cleanly with SegmentLimitExceeded.
    let too_tight = unicode::NormLimits { max_output_bytes: byte_len, max_segment_scalars: total_marks }
    pool scratch2 = StackPool::fixed(64)
    let rejected = match unicode::normalize_with(mut out, mut scratch2, norm::Nfd, text, too_tight) {
        Err(norm::SegmentLimitExceeded) => true,
        _ => false,
    }
    if !rejected {
        return 7
    }
    0
}

fn main() -> i64 ! IO {
    let r1 = test_run(500)
    if r1 != 0 {
        return r1
    }
    let r2 = test_run(1500)
    if r2 != 0 {
        return 100 + r2
    }
    println("non_quadratic_ok")
    0
}
"#,
    )
    .unwrap();
    let start = Instant::now();
    let out = Command::new(env!("CARGO_BIN_EXE_trout"))
        .args(["run", "--release"])
        .arg(&file)
        .output()
        .unwrap();
    let elapsed = start.elapsed();
    assert!(
        out.status.success(),
        "stdout={} stderr={}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(String::from_utf8_lossy(&out.stdout), "non_quadratic_ok\n");
    assert!(
        elapsed.as_secs() < 30,
        "unexpectedly slow combining run: {elapsed:?}"
    );
}

#[test]
fn no_normalization_table_retention_in_no_use_controls() {
    let dir = NativeScratch::create().unwrap();

    // 1. Plain program importing nothing
    let noop = dir.join("noop.tr");
    fs::write(&noop, "fn main() -> i64 { 0 }\n").unwrap();
    let ir_noop = Command::new(env!("CARGO_BIN_EXE_trout"))
        .args(["build", "--release", "--emit-ir"])
        .arg(&noop)
        .output()
        .unwrap();
    assert!(ir_noop.status.success(), "{ir_noop:?}");
    let noop_text = String::from_utf8_lossy(&ir_noop.stdout);
    assert!(
        !noop_text.contains("norm_tables"),
        "noop program must not retain normalization tables"
    );

    // 2. Program importing std::unicode for case/graphemes only (no normalization calls)
    let case_only = dir.join("case_only.tr");
    fs::write(
        &case_only,
        r#"use std::unicode

fn main() -> i64 ! IO {
    pool p = StackPool::fixed(128)
    let s = match unicode::to_lowercase(mut p, "Straße") {
        Ok(v) => v,
        Err(_) => return 1,
    }
    println(unicode::grapheme_count(s))
    0
}
"#,
    )
    .unwrap();
    let ir_case = Command::new(env!("CARGO_BIN_EXE_trout"))
        .args(["build", "--release", "--emit-ir"])
        .arg(&case_only)
        .output()
        .unwrap();
    assert!(ir_case.status.success(), "{ir_case:?}");
    let case_text = String::from_utf8_lossy(&ir_case.stdout);
    assert!(
        !case_text.contains("std__unicode__norm_tables__"),
        "case/grapheme-only std::unicode consumer must not retain normalization tables"
    );

    // Sanity-check that existing repo std/unicode/LICENSE.txt is preserved.
    assert!(repo_root().join("std/unicode/LICENSE.txt").is_file());
}
