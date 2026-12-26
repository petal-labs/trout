mod wasm_support;

use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Instant;
use std::{fs, path::PathBuf, process::Command};
use trout_check::TargetProfile;

fn temp_dir(label: &str) -> PathBuf {
    static NEXT: AtomicUsize = AtomicUsize::new(0);
    let dir = std::env::temp_dir().join(format!(
        "trout_std_regex_{label}_{}_{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

fn trout_bin() -> &'static str {
    env!("CARGO_BIN_EXE_trout")
}

const COMPREHENSIVE_CLIENT: &str = r#"use std::regex

fn must_compile(mut p: @stack, pat: Str) -> regex::Regex @p ! Alloc(p) {
    match regex::compile(mut p, pat) {
        Ok(r) => r,
        Err(_) => {
            assert(false)
            match regex::compile(mut p, "a") {
                Ok(r) => r,
                Err(_) => {
                    assert(false)
                    loop_never(mut p)
                },
            }
        },
    }
}

fn loop_never(mut p: @stack) -> regex::Regex @p ! Alloc(p) {
    match regex::compile(mut p, "") {
        Ok(r) => r,
        Err(_) => {
            assert(false)
            loop_never(mut p)
        },
    }
}

fn main() -> i64 ! IO {
    pool p = StackPool::fixed(131072)

    // 1. Literals, dot, character classes, escapes
    let r_lit = must_compile(mut p, "hello")
    if !r_lit.is_match("xxhelloyy") || r_lit.is_match("xxHELLOyy") { return 1 }
    let m1 = match r_lit.find("xxhelloyy") { Some(v) => v, None => return 2 }
    let m1_str = m1.as_str()
    if m1.start != 2 || m1.end != 7 || !m1_str.eq("hello") || m1.len() != 5 || m1.is_empty() { return 3 }

    let r_dot = must_compile(mut p, "a.b")
    let r_dot_s = must_compile(mut p, "(?s)a.b")
    if r_dot.is_match("a\nb") || !r_dot_s.is_match("a\nb") { return 4 }

    let r_cls = must_compile(mut p, "[a-z0-9_]+")
    let m_cls = match regex::find(r_cls, "!!foo_42!!") { Some(v) => v, None => return 5 }
    if !m_cls.text.eq("foo_42") { return 6 }

    let r_neg = must_compile(mut p, "[^0-9]+")
    let m_neg = match regex::find(r_neg, "123猫abc456") { Some(v) => v, None => return 7 }
    if !m_neg.text.eq("猫abc") { return 8 }

    let r_esc = must_compile(mut p, "\\d+\\s+\\w+\\D\\W\\S\\x41\\n\\r\\t\\u{00E9}\\u{1F41F}")
    if !regex::is_match(r_esc, "99  bar_1x!zA\n\r\té🐟") { return 9 }
    let r_cls_mix = must_compile(mut p, "[\\d\\p{Lu}_-]+")
    let m_mix = match regex::find(r_cls_mix, "abc_9Z-!x") { Some(v) => v, None => return 10 }
    if !m_mix.text.eq("_9Z-") { return 11 }

    // 2. Unicode general categories backed by std::unicode
    let r_l = must_compile(mut p, "\\p{L}+")
    let m_l = match regex::find(r_l, "123猫Éαβ_45") { Some(v) => v, None => return 12 }
    if !m_l.text.eq("猫Éαβ") { return 13 }

    let r_nd = must_compile(mut p, "\\p{Nd}+")
    let m_nd = match regex::find(r_nd, "½Ⅳ٠١٢०१23") { Some(v) => v, None => return 14 }
    if !m_nd.text.eq("٠١٢०१23") { return 15 }

    let r_zs = must_compile(mut p, "\\p{Zs}+")
    if regex::is_match(r_zs, "\t\n\r") { return 16 }
    let m_zs = match regex::find(r_zs, "x 　y") { Some(v) => v, None => return 17 }
    if m_zs.start != 1 || m_zs.end != 6 { return 18 }

    let r_not_p = must_compile(mut p, "\\p{P}+")
    let m_p = match regex::find(r_not_p, "abc—!?,def") { Some(v) => v, None => return 19 }
    if !m_p.text.eq("—!?,") { return 20 }

    let r_neg_u = must_compile(mut p, "\\P{L}+")
    let m_nu = match regex::find(r_neg_u, "猫123!α") { Some(v) => v, None => return 21 }
    if !m_nu.text.eq("123!") { return 22 }

    // 3. Greedy, lazy, and bounded quantifiers
    let r_g = must_compile(mut p, "<.+>")
    let r_lz = must_compile(mut p, "<.+?>")
    if !match regex::find(r_g, "<a><b>") { Some(m) => m.text.eq("<a><b>"), None => false } { return 23 }
    if !match regex::find(r_lz, "<a><b>") { Some(m) => m.text.eq("<a>"), None => false } { return 24 }

    let r_q1 = must_compile(mut p, "a{2,4}")
    let r_q2 = must_compile(mut p, "a{2,4}?")
    let r_q3 = must_compile(mut p, "a{0,2}")
    let r_q4 = must_compile(mut p, "a{0,2}?")
    if !match regex::find(r_q1, "aaaaa") { Some(m) => m.text.eq("aaaa"), None => false } { return 25 }
    if !match regex::find(r_q2, "aaaaa") { Some(m) => m.text.eq("aa"), None => false } { return 26 }
    if !match regex::find(r_q3, "aaa") { Some(m) => m.text.eq("aa"), None => false } { return 27 }
    if !match regex::find(r_q4, "aaa") { Some(m) => m.text.eq(""), None => false } { return 28 }

    // 4. Anchors, assertions, find_from full-text context, and inline flags
    let r_ml = must_compile(mut p, "(?m)^bar$")
    let m_ml = match regex::find_from(r_ml, "foo\nbar\nbaz", 4) { Some(v) => v, None => return 29 }
    if m_ml.start != 4 || m_ml.end != 7 { return 30 }

    let r_az = must_compile(mut p, "\\Abar")
    if match regex::find_from(r_az, "foobar", 3) { Some(_) => true, None => false } { return 31 }

    let r_wb = must_compile(mut p, "\\bbar\\b")
    if match regex::find_from(r_wb, "foobar", 3) { Some(_) => true, None => false } { return 32 }
    if !match regex::find_from(r_wb, "foo bar", 4) { Some(m) => m.start == 4 && m.end == 7, None => false } { return 33 }

    let r_nwb = must_compile(mut p, "\\Bbar\\B")
    if !regex::is_match(r_nwb, "xbarx") || regex::is_match(r_nwb, " bar ") { return 34 }

    let r_flags = must_compile(mut p, "(?i)foo(?-i)Bar(?i:baz)Qux")
    if !regex::is_match(r_flags, "FOOBarBAZQux") { return 35 }
    if regex::is_match(r_flags, "FOObarBAZQux") { return 36 }
    if regex::is_match(r_flags, "FOOBarBAZqux") { return 37 }

    let r_ci_cls = must_compile(mut p, "(?i)[a-c]+")
    if !match regex::find(r_ci_cls, "12AbC34") { Some(m) => m.text.eq("AbC"), None => false } { return 38 }
    let r_ci_k = must_compile(mut p, "(?i)k")
    if !regex::is_match(r_ci_k, "K") { return 39 }

    // 5. Leftmost-first alternation
    let r_alt = must_compile(mut p, "a|ab")
    if !match regex::find(r_alt, "ab") { Some(m) => m.text.eq("a"), None => false } { return 40 }
    let r_alt2 = must_compile(mut p, "ab|a")
    if !match regex::find(r_alt2, "ab") { Some(m) => m.text.eq("ab"), None => false } { return 41 }

    // 6. Captures (10+ groups to exercise ${10} and $1..$9)
    let r_ten = must_compile(mut p, "(a)(b)(c)(d)(e)(f)(g)(h)(i)(j)")
    let c10 = match regex::captures(mut p, r_ten, "xxabcdefghijyy") {
        Ok(Some(c)) => c,
        _ => return 42,
    }
    if c10.group_count() != 11 { return 43 }
    if !match c10.group(10) { Some(m) => m.text.eq("j"), None => false } { return 44 }
    let rep10 = match regex::replace(mut p, r_ten, "xxabcdefghijyy", "${10}-${1}0-$2-$$-$0") {
        Ok(s) => s,
        Err(_) => return 45,
    }
    if !rep10.eq("xxj-a0-b-$-abcdefghijyy") { return 46 }

    // Optional group and non-capturing group
    let r_opt = must_compile(mut p, "(?:id=)(\\d+)(?::([a-z]+))?")
    let c_opt = match r_opt.captures(mut p, "id=42") { Ok(Some(c)) => c, _ => return 47 }
    if c_opt.group_count() != 3 { return 48 }
    if !match c_opt.group(1) { Some(m) => m.text.eq("42"), None => false } { return 49 }
    if match c_opt.group(2) { None => false, Some(_) => true } { return 50 }
    let rep_opt = match r_opt.replace_all(mut p, "id=42 id=7:ok", "[$1:$2]") { Ok(s) => s, Err(_) => return 51 }
    if !rep_opt.eq("[42:] [7:ok]") { return 52 }

    // 7. Empty-match progression on UTF-8 for find_all, replace_all, and split
    let r_empty = must_compile(mut p, "")
    let e_all = match regex::find_all(mut p, r_empty, "é猫") { Ok(v) => v, Err(_) => return 53 }
    if e_all.len != 3 { return 54 }
    let e_rep = match regex::replace_all(mut p, r_empty, "é猫", "|") { Ok(s) => s, Err(_) => return 55 }
    if !e_rep.eq("|é|猫|") { return 56 }
    let e_sp = match regex::split(mut p, r_empty, "é猫") { Ok(v) => v, Err(_) => return 57 }
    if e_sp.len != 4 { return 58 }
    if !match core::get(e_sp, 1) { Some(s) => s.eq("é"), None => false } { return 59 }
    if !match core::get(e_sp, 2) { Some(s) => s.eq("猫"), None => false } { return 60 }

    // Split with non-empty delimiter
    let r_sp = must_compile(mut p, "\\s*,\\s*")
    let sp = match r_sp.split(mut p, "a, b ,c,") { Ok(v) => v, Err(_) => return 61 }
    if sp.len != 4 { return 62 }
    if !match core::get(sp, 0) { Some(s) => s.eq("a"), None => false } { return 63 }
    if !match core::get(sp, 1) { Some(s) => s.eq("b"), None => false } { return 64 }
    if !match core::get(sp, 2) { Some(s) => s.eq("c"), None => false } { return 65 }
    if !match core::get(sp, 3) { Some(s) => s.eq(""), None => false } { return 66 }

    // 8. RegexSet single-pass multi-pattern matching
    let pats: Slice[Str] = ["^GET ", "/api/v\\d+", "\\.json$", "admin", "\\p{Nd}{4}"]
    let set = match regex::compile_set(mut p, pats) { Ok(s) => s, Err(_) => return 67 }
    if set.len() != 5 || set.is_empty() { return 68 }
    let hits = match regex::matches(mut p, set, "GET /api/v2/items/2026.json") { Ok(v) => v, Err(_) => return 69 }
    if hits.len != 4 { return 70 }
    if !match core::get(hits, 0) { Some(v) => v == 0, None => false } { return 71 }
    if !match core::get(hits, 1) { Some(v) => v == 1, None => false } { return 72 }
    if !match core::get(hits, 2) { Some(v) => v == 2, None => false } { return 73 }
    if !match core::get(hits, 3) { Some(v) => v == 4, None => false } { return 74 }
    if !set.is_match("admin panel") || set.is_match("nothing matches here") { return 75 }

    // Empty and single-pattern RegexSet
    let empty_pats: Slice[Str] = []
    let empty_set = match regex::compile_set(mut p, empty_pats) { Ok(s) => s, Err(_) => return 76 }
    if !empty_set.is_empty() || empty_set.is_match("anything") { return 77 }
    let one_pat: Slice[Str] = ["foo"]
    let one_set = match regex::compile_set(mut p, one_pat) { Ok(s) => s, Err(_) => return 78 }
    let one_hits = match one_set.matches(mut p, "xfooy") { Ok(v) => v, Err(_) => return 79 }
    if one_hits.len != 1 || !match core::get(one_hits, 0) { Some(v) => v == 0, None => false } { return 80 }

    println("regex-ok")
    0
}
"#;

#[test]
fn regex_comprehensive_parity_across_mir_cranelift_llvm_and_wasm() {
    let dir = temp_dir("parity");
    let src = dir.join("main.tr");
    fs::write(&src, COMPREHENSIVE_CLIENT).unwrap();
    fs::write(
        dir.join("trout.toml"),
        "[package]\nname = \"regex_client\"\nentry = \"main.tr\"\n",
    )
    .unwrap();

    // 1. MIR interpreter
    let project = trout_check::resolve_project(&dir).unwrap();
    let files: Vec<_> = project.files.into_iter().map(|(_, _, ast)| ast).collect();
    let mir = trout_mir::lower_to_mir("regex_client", &files, &Default::default()).unwrap();
    let mir_out = trout_mir::interp::run_mir_fn_with_files(
        &mir,
        "trout_main",
        &[],
        50_000_000,
        &mut Default::default(),
    )
    .unwrap();
    assert_eq!(
        mir_out.ret_i64, 0,
        "MIR interpreter returned non-zero: {}",
        mir_out.ret_i64
    );
    assert_eq!(mir_out.stdout_bytes, b"regex-ok\n");

    // 2. Native Cranelift and LLVM (-O3 via --release)
    for (label, flags) in [
        ("cranelift", vec!["--backend", "cranelift"]),
        ("llvm_release", vec!["--release"]),
    ] {
        let exe = dir.join(label);
        let mut build = Command::new(trout_bin());
        build
            .arg("build")
            .arg("--bin")
            .args(&flags)
            .arg("-o")
            .arg(&exe)
            .arg(&src);
        let out = build.output().unwrap();
        assert!(
            out.status.success(),
            "{label} build failed:\nstdout: {}\nstderr: {}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        let run = Command::new(&exe).output().unwrap();
        assert!(
            run.status.success(),
            "{label} run failed with {:?}:\nstdout: {}\nstderr: {}",
            run.status.code(),
            String::from_utf8_lossy(&run.stdout),
            String::from_utf8_lossy(&run.stderr)
        );
        assert_eq!(run.stdout, b"regex-ok\n", "{label}");
    }

    // 3. WebAssembly LLVM IR emission for both freestanding and WASI targets
    for (target, triple) in [
        (TargetProfile::WASM32_UNKNOWN, "wasm32-unknown-unknown"),
        (TargetProfile::WASM32_WASIP1, "wasm32-wasip1"),
    ] {
        let ir = trout_llvm::emit_llvm_ir_for_target(&mir, target);
        assert!(
            ir.contains(&format!("target triple = \"{triple}\"")),
            "missing target triple {triple}"
        );
        assert!(
            ir.contains("std__regex__compile_with"),
            "expected compiled regex symbols in {triple} IR"
        );
        if wasm_support::available(target) && wasm_support::runtime_available(target) {
            let run = Command::new(trout_bin())
                .args(["run", "--target", target.triple])
                .arg(&src)
                .output()
                .unwrap();
            assert!(
                run.status.success(),
                "{triple} run failed:\nstdout: {}\nstderr: {}",
                String::from_utf8_lossy(&run.stdout),
                String::from_utf8_lossy(&run.stderr)
            );
            assert_eq!(run.stdout, b"regex-ok\n", "{triple}");
        }
    }

    fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn regex_redos_linear_time_and_no_exponential_blowup() {
    let dir = temp_dir("redos");
    let src = dir.join("main.tr");
    // Build a?^100 a^100 pattern (300 chars) and 150-char 'a' inputs.
    let pat_an = format!("{}{}", "a?".repeat(100), "a".repeat(100));
    let a100 = "a".repeat(100);
    let a99 = "a".repeat(99);
    let a150 = "a".repeat(150);
    let a150_bang = format!("{}!", "a".repeat(150));

    let code = format!(
        r#"use std::regex

fn main() -> i64 ! IO {{
    pool p = StackPool::fixed(131072)
    let r1 = match regex::compile(mut p, "(a+)+b") {{ Ok(r) => r, Err(_) => return 1 }}
    let r2 = match regex::compile(mut p, "(a|aa)+b") {{ Ok(r) => r, Err(_) => return 2 }}
    let r3 = match regex::compile(mut p, "^([a-zA-Z]+)*$") {{ Ok(r) => r, Err(_) => return 3 }}
    let r4 = match regex::compile(mut p, "{pat_an}") {{ Ok(r) => r, Err(_) => return 4 }}
    let r5 = match regex::compile(mut p, "(a*)*b") {{ Ok(r) => r, Err(_) => return 5 }}
    let r6 = match regex::compile(mut p, "((a?)*)+b") {{ Ok(r) => r, Err(_) => return 6 }}

    if regex::is_match(r1, "{a150}") {{ return 10 }}
    if regex::is_match(r2, "{a150}") {{ return 11 }}
    if regex::is_match(r3, "{a150_bang}") {{ return 12 }}
    if !regex::is_match(r4, "{a100}") {{ return 13 }}
    if regex::is_match(r4, "{a99}") {{ return 14 }}
    if regex::is_match(r5, "{a150}") {{ return 15 }}
    if regex::is_match(r6, "{a150}") {{ return 16 }}

    let m4 = match regex::find(r4, "{a100}") {{ Some(m) => m, None => return 17 }}
    if m4.start != 0 || m4.end != 100 {{ return 18 }}
    if match regex::find(r1, "{a150}") {{ Some(_) => true, None => false }} {{ return 19 }}
    let c1 = match regex::captures(mut p, r1, "{a150}") {{ Ok(opt) => opt, Err(_) => return 20 }}
    if match c1 {{ Some(_) => true, None => false }} {{ return 21 }}

    println("redos-linear-ok")
    0
}}
"#
    );
    fs::write(&src, code).unwrap();

    for (label, flags) in [
        ("cranelift", vec!["--backend", "cranelift"]),
        ("llvm_release", vec!["--release"]),
    ] {
        let exe = dir.join(label);
        let build = Command::new(trout_bin())
            .arg("build")
            .arg("--bin")
            .args(&flags)
            .arg("-o")
            .arg(&exe)
            .arg(&src)
            .output()
            .unwrap();
        assert!(
            build.status.success(),
            "{label} build failed: {}",
            String::from_utf8_lossy(&build.stderr)
        );
        let t0 = Instant::now();
        let run = Command::new(&exe).output().unwrap();
        let elapsed = t0.elapsed();
        assert!(
            run.status.success(),
            "{label} exited with {:?}: {}",
            run.status.code(),
            String::from_utf8_lossy(&run.stderr)
        );
        assert_eq!(run.stdout, b"redos-linear-ok\n", "{label}");
        assert!(
            elapsed.as_secs_f64() < 5.0,
            "{label} ReDoS test took too long: {elapsed:?}"
        );
    }

    fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn regex_typed_errors_budgets_and_zero_pool_exhaustion() {
    let dir = temp_dir("errors");
    let src = dir.join("main.tr");
    let code = r#"use std::regex

fn is_too_large(r: Result[regex::Regex, regex::RegexError]) -> bool {
    match r { Err(regex::ProgramTooLarge) => true, _ => false }
}

fn is_unsupported(r: Result[regex::Regex, regex::RegexError]) -> bool {
    match r { Err(regex::UnsupportedFeature) => true, _ => false }
}

fn is_syntax(r: Result[regex::Regex, regex::RegexError]) -> bool {
    match r { Err(regex::SyntaxError) => true, _ => false }
}

fn is_nesting(r: Result[regex::Regex, regex::RegexError]) -> bool {
    match r { Err(regex::NestingTooDeep) => true, _ => false }
}

fn is_pool_full(r: Result[regex::Regex, regex::RegexError]) -> bool {
    match r { Err(regex::RegexPoolFull) => true, _ => false }
}

fn main() -> i64 ! IO {
    // Zero-byte pool verifies all compile-time rejections happen before pool allocation.
    pool empty = StackPool::fixed(0)
    pool p = StackPool::fixed(16384)

    // Oversized repetition quantifiers & program budget
    if !is_too_large(regex::compile(mut empty, "a{1000000}")) { return 1 }
    if !is_too_large(regex::compile(mut empty, "(a{100}){100}")) { return 2 }
    if !is_too_large(regex::compile(mut empty, "a{99999999999999999999}")) { return 3 }
    if !is_too_large(regex::compile(mut empty, "a{1000000,}")) { return 4 }
    if !is_too_large(regex::compile(mut empty, "a{0,1000000}")) { return 5 }

    let tight = regex::Options {
        case_insensitive: false,
        multi_line: false,
        dot_matches_new_line: false,
        max_program_size: 4,
        max_nesting_depth: 64,
    }
    if !is_too_large(regex::compile_with(mut empty, "abcdef", tight)) { return 6 }
    let set_pats: Slice[Str] = ["abc", "def"]
    if !match regex::compile_set_with(mut empty, set_pats, tight) { Err(regex::ProgramTooLarge) => true, _ => false } { return 7 }

    // Nesting depth budget
    let shallow = regex::Options {
        case_insensitive: false,
        multi_line: false,
        dot_matches_new_line: false,
        max_program_size: 4096,
        max_nesting_depth: 2,
    }
    if !is_nesting(regex::compile_with(mut empty, "(((a)))", shallow)) { return 8 }

    // Unsupported linear-time-violating features
    if !is_unsupported(regex::compile(mut empty, "(a)\\1")) { return 9 }
    if !is_unsupported(regex::compile(mut empty, "(a)\\9")) { return 10 }
    if !is_unsupported(regex::compile(mut empty, "\\k<foo>")) { return 11 }
    if !is_unsupported(regex::compile(mut empty, "a(?=b)")) { return 12 }
    if !is_unsupported(regex::compile(mut empty, "a(?!b)")) { return 13 }
    if !is_unsupported(regex::compile(mut empty, "(?<=a)b")) { return 14 }
    if !is_unsupported(regex::compile(mut empty, "(?<!a)b")) { return 15 }
    if !is_unsupported(regex::compile(mut empty, "(?>a+)b")) { return 16 }
    if !is_unsupported(regex::compile(mut empty, "a*+")) { return 17 }
    if !is_unsupported(regex::compile(mut empty, "a++")) { return 18 }
    if !is_unsupported(regex::compile(mut empty, "a?+")) { return 19 }
    if !is_unsupported(regex::compile(mut empty, "a{1,2}+")) { return 20 }

    // Malformed syntax
    if !is_syntax(regex::compile(mut empty, "(abc")) { return 21 }
    if !is_syntax(regex::compile(mut empty, "abc)")) { return 22 }
    if !is_syntax(regex::compile(mut empty, "[abc")) { return 23 }
    if !is_syntax(regex::compile(mut empty, "[z-a]")) { return 24 }
    if !is_syntax(regex::compile(mut empty, "[\\d-z]")) { return 25 }
    if !is_syntax(regex::compile(mut empty, "[a-\\d]")) { return 26 }
    if !is_syntax(regex::compile(mut empty, "*abc")) { return 27 }
    if !is_syntax(regex::compile(mut empty, "+abc")) { return 28 }
    if !is_syntax(regex::compile(mut empty, "?abc")) { return 29 }
    if !is_syntax(regex::compile(mut empty, "a**")) { return 30 }
    if !is_syntax(regex::compile(mut empty, "a{5,2}")) { return 31 }
    if !is_syntax(regex::compile(mut empty, "a{,3}")) { return 32 }
    if !is_syntax(regex::compile(mut empty, "a{abc}")) { return 33 }
    if !is_syntax(regex::compile(mut empty, "(?i)*")) { return 34 }
    if !is_syntax(regex::compile(mut empty, "(?-)")) { return 35 }
    if !is_syntax(regex::compile(mut empty, "(?z)")) { return 36 }
    if !is_syntax(regex::compile(mut empty, "\\")) { return 37 }
    if !is_syntax(regex::compile(mut empty, "\\x1")) { return 38 }
    if !is_syntax(regex::compile(mut empty, "\\u{110000}")) { return 39 }
    if !is_syntax(regex::compile(mut empty, "\\u{D800}")) { return 40 }
    if !is_syntax(regex::compile(mut empty, "\\p{NoSuchCategory}")) { return 41 }
    if !is_syntax(regex::compile(mut empty, "\\p{L")) { return 42 }

    // Pool exhaustion on valid compile & allocating operations
    if !is_pool_full(regex::compile(mut empty, "hello")) { return 43 }
    let r = match regex::compile(mut p, "(a)+") { Ok(v) => v, Err(_) => return 44 }
    if !match regex::find_all(mut empty, r, "a a") { Err(regex::RegexPoolFull) => true, _ => false } { return 45 }
    if !match regex::captures(mut empty, r, "aaa") { Err(regex::RegexPoolFull) => true, _ => false } { return 46 }
    if !match regex::replace(mut empty, r, "aaa", "b") { Err(regex::RegexPoolFull) => true, _ => false } { return 47 }
    if !match regex::split(mut empty, r, "xay") { Err(regex::RegexPoolFull) => true, _ => false } { return 48 }
    let set = match regex::compile_set(mut p, set_pats) { Ok(v) => v, Err(_) => return 49 }
    if !match regex::matches(mut empty, set, "abcdef") { Err(regex::RegexPoolFull) => true, _ => false } { return 50 }

    // Ensure valid pool was NOT exhausted by rejected patterns
    let before = p.remaining()
    if !is_too_large(regex::compile(mut p, "a{1000000}")) { return 51 }
    if !is_unsupported(regex::compile(mut p, "(a)\\1")) { return 52 }
    if !is_syntax(regex::compile(mut p, "(unclosed")) { return 53 }
    if p.remaining() != before { return 54 }

    println("errors-ok")
    0
}
"#;
    fs::write(&src, code).unwrap();

    for (label, flags) in [
        ("cranelift", vec!["--backend", "cranelift"]),
        ("llvm_release", vec!["--release"]),
    ] {
        let exe = dir.join(label);
        let build = Command::new(trout_bin())
            .arg("build")
            .arg("--bin")
            .args(&flags)
            .arg("-o")
            .arg(&exe)
            .arg(&src)
            .output()
            .unwrap();
        assert!(
            build.status.success(),
            "{label} build failed: {}",
            String::from_utf8_lossy(&build.stderr)
        );
        let run = Command::new(&exe).output().unwrap();
        assert!(
            run.status.success(),
            "{label} exited with {:?}: {}",
            run.status.code(),
            String::from_utf8_lossy(&run.stderr)
        );
        assert_eq!(run.stdout, b"errors-ok\n", "{label}");
    }

    fs::remove_dir_all(&dir).unwrap();
}
