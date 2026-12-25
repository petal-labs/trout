use std::fs;
use std::process::Command;

fn trout_bin() -> &'static str {
    env!("CARGO_BIN_EXE_trout")
}

fn temp_dir(label: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "trout_issue111_{}_{}_{}",
        label,
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    fs::create_dir_all(&dir).unwrap();
    dir
}

const CHAR_UTF8_AND_STR_PROGRAM: &str = r#"use std::text
use std::str as s
use std::fmt
use std::json
use std::encoding

fn check_scalar_roundtrip(mut p: @stack, cp: u32, expected_len: i64) -> bool ! Alloc(p) {
    let ch = match text::char_from_u32(cp) {
        Some(v) => v,
        None => return false,
    }
    if ch.as_u32() != cp || ch.as_i64() != (cp as i64) { return false }
    if ch.utf8_len() != expected_len { return false }
    if ch.is_ascii() != (cp <= (127 as u32)) { return false }
    // Encode into a tight Bytes buffer and verify Bytes::into_str consumes 0 extra bytes.
    pool tight = StackPool::fixed(20)
    let mut buf = match Bytes::try_alloc(mut tight, expected_len, 0) {
        Ok(b) => b,
        Err(_) => return false,
    }
    let rem_after_alloc = tight.remaining()
    if rem_after_alloc != 20 - (16 + expected_len) { return false }
    // Verify encode_utf8 returns None if offset leaves insufficient room.
    if match text::encode_utf8(ch, mut buf, 1) { None => false, Some(_) => true } { return false }
    let written = match text::encode_utf8(ch, mut buf, 0) {
        Some(n) => n,
        None => return false,
    }
    if written != expected_len { return false }
    let frozen = match Bytes::into_str(move buf) {
        Ok(st) => st,
        Err(_) => return false,
    }
    if tight.remaining() != rem_after_alloc || frozen.len != expected_len { return false }
    let (decoded, next) = match s::next_char(frozen, 0) {
        Some(v) => v,
        None => return false,
    }
    if !decoded.eq(ch) || next != expected_len { return false }
    let (prev_ch, prev_at) = match s::prev_codepoint(frozen, expected_len) {
        Some(v) => v,
        None => return false,
    }
    prev_ch.eq(ch) && prev_at == 0
}

fn check_lossy_vec(mut p: @stack, input: Bytes, expected_scalars: Slice[i64]) -> bool ! Alloc(p) {
    let out = match s::from_utf8_lossy(mut p, input) {
        Ok(v) => v,
        Err(_) => return false,
    }
    if s::char_count(out) != expected_scalars.len { return false }
    let mut off = 0
    for i in 0..expected_scalars.len {
        let (ch, next) = match s::next_char(out, off) {
            Some(v) => v,
            None => return false,
        }
        let want = match core::get(expected_scalars, i) {
            Some(v) => v,
            None => return false,
        }
        if ch.as_i64() != want { return false }
        off = next
    }
    off == out.len
}

fn main() -> i64 {
    pool p = StackPool::fixed(16384)

    // 1. Unicode scalar edge values: 1-byte, 2-byte, 3-byte (around surrogates), 4-byte max.
    if !check_scalar_roundtrip(mut p, 0 as u32, 1) { return 1 }
    if !check_scalar_roundtrip(mut p, 127 as u32, 1) { return 2 }
    if !check_scalar_roundtrip(mut p, 128 as u32, 2) { return 3 }
    if !check_scalar_roundtrip(mut p, 2047 as u32, 2) { return 4 }
    if !check_scalar_roundtrip(mut p, 2048 as u32, 3) { return 5 }
    if !check_scalar_roundtrip(mut p, 55295 as u32, 3) { return 6 }
    if !check_scalar_roundtrip(mut p, 57344 as u32, 3) { return 7 }
    if !check_scalar_roundtrip(mut p, 65535 as u32, 3) { return 8 }
    if !check_scalar_roundtrip(mut p, 65536 as u32, 4) { return 9 }
    if !check_scalar_roundtrip(mut p, 1114111 as u32, 4) { return 10 }

    // Reject UTF-16 surrogates (0xD800..=0xDFFF) and > U+10FFFF.
    if text::is_valid_scalar(55296 as u32) || text::is_valid_scalar(56320 as u32) { return 11 }
    if text::is_valid_scalar(57343 as u32) || text::is_valid_scalar(1114112 as u32) { return 12 }
    if match s::char_from_u32(55296 as u32) { None => false, Some(_) => true } { return 13 }
    if match s::char_from_u32(57343 as u32) { None => false, Some(_) => true } { return 14 }
    if match s::char_from_u32(1114112 as u32) { None => false, Some(_) => true } { return 15 }
    let rep_ch = s::replacement_char()
    if rep_ch.as_u32() != (65533 as u32) { return 16 }

    // 2. WHATWG / Unicode Table 3-7 maximal-subpart from_utf8_lossy vectors.
    // a) Overlong 3-byte [0xE0, 0x80, 0xAF] -> 3x U+FFFD
    let mut v1 = match Bytes::try_alloc(mut p, 3, 0) { Ok(b) => b, Err(_) => return 20 }
    v1[0] = 224 as u8; v1[1] = 128 as u8; v1[2] = 175 as u8
    let e1: Slice[i64] = [65533, 65533, 65533]
    if !check_lossy_vec(mut p, v1, e1) { return 21 }

    // b) UTF-16 surrogate [0xED, 0xA0, 0x80] -> 3x U+FFFD
    let mut v2 = match Bytes::try_alloc(mut p, 3, 0) { Ok(b) => b, Err(_) => return 22 }
    v2[0] = 237 as u8; v2[1] = 160 as u8; v2[2] = 128 as u8
    if !check_lossy_vec(mut p, v2, e1) { return 23 }

    // c) Truncated 4-byte [0xF0, 0x90, 0x80] -> 1x U+FFFD (valid 3-byte prefix of 4-byte seq)
    let mut v3 = match Bytes::try_alloc(mut p, 3, 0) { Ok(b) => b, Err(_) => return 24 }
    v3[0] = 240 as u8; v3[1] = 144 as u8; v3[2] = 128 as u8
    let e3: Slice[i64] = [65533]
    if !check_lossy_vec(mut p, v3, e3) { return 25 }

    // d) Above U+10FFFF [0xF4, 0x90, 0x80, 0x80] -> 4x U+FFFD
    let mut v4 = match Bytes::try_alloc(mut p, 4, 0) { Ok(b) => b, Err(_) => return 26 }
    v4[0] = 244 as u8; v4[1] = 144 as u8; v4[2] = 128 as u8; v4[3] = 128 as u8
    let e4: Slice[i64] = [65533, 65533, 65533, 65533]
    if !check_lossy_vec(mut p, v4, e4) { return 27 }

    // e) Truncated 3-byte followed by ASCII [0xE1, 0x80, 0x41] -> 1x U+FFFD + 'A'
    let mut v5 = match Bytes::try_alloc(mut p, 3, 0) { Ok(b) => b, Err(_) => return 28 }
    v5[0] = 225 as u8; v5[1] = 128 as u8; v5[2] = 65 as u8
    let e5: Slice[i64] = [65533, 65]
    if !check_lossy_vec(mut p, v5, e5) { return 29 }

    // f) Overlong 2-byte [0xC0, 0xAF] -> 2x U+FFFD
    let mut v6 = match Bytes::try_alloc(mut p, 2, 0) { Ok(b) => b, Err(_) => return 30 }
    v6[0] = 192 as u8; v6[1] = 175 as u8
    let e6: Slice[i64] = [65533, 65533]
    if !check_lossy_vec(mut p, v6, e6) { return 31 }

    // 3. Boundary helpers, compare, find_from, count, is_ascii, split_once, rsplit_once, split_whitespace.
    let sample = "aé🐟z"
    if !s::is_char_boundary(sample, 0) || !s::is_char_boundary(sample, 1) { return 40 }
    if s::is_char_boundary(sample, 2) || !s::is_char_boundary(sample, 3) { return 41 }
    if s::is_char_boundary(sample, 4) || !s::is_char_boundary(sample, 7) || !s::is_char_boundary(sample, 8) { return 42 }
    if s::floor_char_boundary(sample, 5) != 3 || s::ceil_char_boundary(sample, 4) != 7 { return 43 }
    if s::compare("alpha", "beta") != -1 || s::compare("beta", "alpha") != 1 || s::compare("a", "a") != 0 { return 44 }
    if s::compare("a", "ab") != -1 || s::compare("ab", "a") != 1 { return 45 }
    if s::find_from("ababa", "ab", 1) != 2 || s::count("aaaa", "aa") != 2 { return 46 }
    if !s::is_ascii("hello") || s::is_ascii("café") { return 47 }
    let (h1, t1) = match s::split_once("k=v=w", "=") { Some(v) => v, None => return 48 }
    if !h1.eq("k") || !t1.eq("v=w") { return 49 }
    let (h2, t2) = match s::rsplit_once("k=v=w", "=") { Some(v) => v, None => return 50 }
    if !h2.eq("k=v") || !t2.eq("w") { return 51 }
    let words = match s::split_whitespace(mut p, " \t one \n\r two　three ") { Ok(v) => v, Err(_) => return 52 }
    if words.len != 3 { return 53 }
    let w0 = words[0]
    let w1 = words[1]
    let w2 = words[2]
    if !w0.eq("one") || !w1.eq("two") || !w2.eq("three") { return 54 }

    // 4. Exact 1x pool budgets via zero-copy Bytes::into_str / Writer::into_str.
    // a) str::from_utf8_lossy on [0xE1, 0x80, 0x41] -> 4 bytes (3 + 1) => 16 + 4 = 20 bytes exact.
    pool p_lossy_fail = StackPool::fixed(19)
    if match s::from_utf8_lossy(mut p_lossy_fail, v5) { Err(_) => false, Ok(_) => true } { return 60 }
    pool p_lossy_ok = StackPool::fixed(20)
    let l_ok = match s::from_utf8_lossy(mut p_lossy_ok, v5) { Ok(v) => v, Err(_) => return 61 }
    if p_lossy_ok.remaining() != 0 || l_ok.len != 4 { return 62 }

    // b) str::replace("ab", "b", "c") -> 2 bytes => 16 + 2 = 18 bytes exact.
    pool p_rep_fail = StackPool::fixed(17)
    if match s::replace(mut p_rep_fail, "ab", "b", "c") { Err(_) => false, Ok(_) => true } { return 63 }
    pool p_rep_ok = StackPool::fixed(18)
    let rep = match s::replace(mut p_rep_ok, "ab", "b", "c") { Ok(v) => v, Err(_) => return 64 }
    if p_rep_ok.remaining() != 0 || !rep.eq("ac") { return 65 }

    // c) fmt::Writer::into_str with write_char -> "🐟!" = 5 bytes => 16 + 5 = 21 bytes exact.
    pool p_fmt = StackPool::fixed(21)
    let mut w = match fmt::writer(mut p_fmt, 5) { Ok(v) => v, Err(_) => return 66 }
    let fish = match text::char_from_u32(128031 as u32) { Some(v) => v, None => return 67 }
    let bang = match text::char_from_u32(33 as u32) { Some(v) => v, None => return 68 }
    if !w.write_char(fish) || !fmt::write_char(mut w, bang) { return 69 }
    let built = match w.into_str() { Ok(v) => v, Err(_) => return 70 }
    if p_fmt.remaining() != 0 || !built.eq("🐟!") { return 71 }

    // d) encoding::csv_format_row(["a", "b,c"]) -> "a,\"b,c\"" = 7 bytes => 16 + 7 = 23 bytes exact.
    let row: Slice[Str] = ["a", "b,c"]
    pool p_csv_fail = StackPool::fixed(22)
    if match encoding::csv_format_row(mut p_csv_fail, row) { Err(_) => false, Ok(_) => true } { return 72 }
    pool p_csv_ok = StackPool::fixed(23)
    let csv = match encoding::csv_format_row(mut p_csv_ok, row) { Ok(v) => v, Err(_) => return 73 }
    if p_csv_ok.remaining() != 0 || !csv.eq("a,\"b,c\"") { return 74 }

    // e) json::as_str on "\"\\uD83D\\uDC1F!\"" -> "🐟!" = 5 bytes => 16 + 5 = 21 bytes exact.
    let jv = match json::parse(mut p, "\"\\uD83D\\uDC1F!\"") { Ok(v) => v, Err(_) => return 75 }
    pool p_json_fail = StackPool::fixed(20)
    if match json::as_str(mut p_json_fail, jv) { Err(_) => false, Ok(_) => true } { return 76 }
    pool p_json_ok = StackPool::fixed(21)
    let js = match json::as_str(mut p_json_ok, jv) {
        Ok(Some(v)) => v,
        _ => return 77,
    }
    if p_json_ok.remaining() != 0 || !js.eq("🐟!") { return 78 }

    // f) Bytes::into_str_prefix rejects invalid UTF-8 and out-of-range length.
    let mut bad_utf8 = match Bytes::try_alloc(mut p, 4, 65) { Ok(b) => b, Err(_) => return 79 }
    bad_utf8[1] = 255 as u8
    if match Bytes::into_str_prefix(move bad_utf8, 2) { Err(_) => false, Ok(_) => true } { return 80 }

    let mut good_prefix = match Bytes::try_alloc(mut p, 4, 65) { Ok(b) => b, Err(_) => return 81 }
    good_prefix[2] = 255 as u8
    let pref = match Bytes::into_str_prefix(move good_prefix, 2) { Ok(v) => v, Err(_) => return 82 }
    if !pref.eq("AA") { return 83 }

    0
}
"#;

#[test]
fn char_utf8_str_and_zero_copy_into_str_run_on_cranelift_and_llvm() {
    let dir = temp_dir("backends");
    let src = dir.join("main.tr");
    fs::write(&src, CHAR_UTF8_AND_STR_PROGRAM).unwrap();
    fs::write(
        dir.join("trout.toml"),
        "[package]\nname = \"issue111_demo\"\nentry = \"main.tr\"\n",
    )
    .unwrap();

    // MIR interpreter check
    let project = trout_check::resolve_project(&dir).unwrap();
    let files: Vec<_> = project.files.into_iter().map(|(_, _, ast)| ast).collect();
    let mir = trout_mir::lower_to_mir("issue111_demo", &files, &Default::default()).unwrap();
    let mir_out = trout_mir::interp::run_mir_fn_with_files(
        &mir,
        "trout_main",
        &[],
        20_000_000,
        &mut Default::default(),
    )
    .unwrap();
    assert_eq!(
        mir_out.ret_i64, 0,
        "MIR interpreter returned {}",
        mir_out.ret_i64
    );

    // Native Cranelift and LLVM (--release)
    for (label, args) in [
        (
            "cranelift",
            vec!["build", "--bin", "--backend", "cranelift", "-o"],
        ),
        ("llvm_release", vec!["build", "--bin", "--release", "-o"]),
    ] {
        let exe = dir.join(label);
        let mut cmd = Command::new(trout_bin());
        cmd.args(&args).arg(&exe).arg(&src);
        let build = cmd.output().unwrap();
        assert!(
            build.status.success(),
            "{label} build failed:\nstdout: {}\nstderr: {}",
            String::from_utf8_lossy(&build.stdout),
            String::from_utf8_lossy(&build.stderr)
        );
        let run = Command::new(&exe).output().unwrap();
        assert!(
            run.status.success(),
            "{label} exited with {:?}:\nstdout: {}\nstderr: {}",
            run.status.code(),
            String::from_utf8_lossy(&run.stdout),
            String::from_utf8_lossy(&run.stderr)
        );
    }

    // WASI IR compilation check (no external linker/wasmtime required)
    let ir = trout_llvm::emit_llvm_ir_for_target(&mir, trout_check::TargetProfile::WASM32_WASIP1);
    assert!(
        ir.contains("trout_rt_utf8"),
        "expected WASI IR to call trout_rt_utf8 for Bytes::into_str"
    );

    fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn into_str_rejects_aliasing_and_use_after_move_with_e0320() {
    let dir = temp_dir("negative_e0320");
    let cases = [
        (
            "missing_move.tr",
            r#"fn main() -> i64 {
    pool p = StackPool::fixed(64)
    let b = match Bytes::try_alloc(mut p, 4, 65) { Ok(v) => v, Err(_) => return 1 }
    let _ = Bytes::into_str(b)
    0
}"#,
        ),
        (
            "use_after_move.tr",
            r#"fn main() -> i64 {
    pool p = StackPool::fixed(64)
    let mut b = match Bytes::try_alloc(mut p, 4, 65) { Ok(v) => v, Err(_) => return 1 }
    let _ = Bytes::into_str(move b)
    b[0] = 66 as u8
    0
}"#,
        ),
        (
            "aliased_let.tr",
            r#"fn main() -> i64 {
    pool p = StackPool::fixed(64)
    let b = match Bytes::try_alloc(mut p, 4, 65) { Ok(v) => v, Err(_) => return 1 }
    let alias = b
    let _ = Bytes::into_str(move b)
    alias.len
}"#,
        ),
        (
            "aliased_view.tr",
            r#"fn main() -> i64 {
    pool p = StackPool::fixed(64)
    let b = match Bytes::try_alloc(mut p, 4, 65) { Ok(v) => v, Err(_) => return 1 }
    let _v = core::view(b, 0, 2)
    let _ = Bytes::into_str(move b)
    0
}"#,
        ),
        (
            "borrowed_param.tr",
            r#"fn bad(b: Bytes) -> Result[Str, Utf8Error] {
    Bytes::into_str(move b)
}
fn main() -> i64 { 0 }"#,
        ),
        (
            "writer_after_view.tr",
            r#"use std::fmt
fn main() -> i64 {
    pool p = StackPool::fixed(64)
    let mut w = match fmt::writer(mut p, 4) { Ok(v) => v, Err(_) => return 1 }
    let _v = w.finish_view()
    let _ = w.into_str()
    0
}"#,
        ),
    ];

    for (name, src) in cases {
        let path = dir.join(name);
        fs::write(&path, src).unwrap();
        let out = Command::new(trout_bin())
            .args(["check"])
            .arg(&path)
            .output()
            .unwrap();
        let combined = format!(
            "{}\n{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(
            !out.status.success() && combined.contains("E0320"),
            "case {name} should fail with E0320, got status={:?}\n{combined}",
            out.status.code()
        );
    }

    fs::remove_dir_all(&dir).unwrap();
}
