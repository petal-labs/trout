use std::{
    fs,
    path::{Path, PathBuf},
    process::Command,
};
use trout_mir::{interp::run_mir_main, lower_to_mir};

const CLIENT: &str = r#"use std::cli
use std::encoding
use std::fmt
use std::hash

fn same(a: Str, b: Str) -> bool { a.eq(b) }

fn field_is(fields: Slice[Str], i: i64, expected: Str) -> bool {
    match core::get(fields, i) { Some(v) => v.eq(expected), None => false }
}

fn digest_vectors() -> bool ! IO {
    pool p = StackPool::fixed(4096)
    let messages: Slice[Str] = ["", "abc", "abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq", "abcdefghbcdefghicdefghijdefghijkefghijklfghijklmghijklmnhijklmnoijklmnopjklmnopqklmnopqrlmnopqrsmnopqrstnopqrstu"]
    for i in 0..messages.len {
        let s = match core::get(messages, i) { Some(v) => v, None => return false }
        let b = match Bytes::from_str(mut p, s) { Ok(v) => v, Err(_) => return false }
        let raw = match hash::sha256(mut p, b) { Ok(v) => v, Err(_) => return false }
        let hex = match hash::sha256_hex(mut p, b) { Ok(v) => v, Err(_) => return false }
        if raw.len != 32 || hex.len != 64 { return false }
        if !match encoding::hex_encode(mut p, raw) { Ok(v) => v.eq(hex), Err(_) => false } { return false }
        println(hex)
    }
    let b = match Bytes::from_str(mut p, "123456789") { Ok(v) => v, Err(_) => return false }
    println(hash::crc32(b))
    println(hash::fnv1a64(b))
    println(match fmt::format_u64(mut p, hash::fnv1a64_str("hello")) { Ok(v) => v, Err(_) => return false })
    pool digest_exact = StackPool::fixed(48)
    pool hex_short = StackPool::fixed(79)
    if !match hash::sha256(mut digest_exact, b) { Ok(v) => v.len == 32, Err(_) => false } { return false }
    if !match hash::sha256_hex(mut hex_short, b) { Err(PoolFull) => true, _ => false } { return false }
    digest_exact.remaining() == 0 && hex_short.remaining() == 79
}

fn codecs() -> bool {
    pool p = StackPool::fixed(8192)
    let plain: Slice[Str] = ["", "f", "fo", "foo", "foob", "fooba", "foobar"]
    let encoded: Slice[Str] = ["", "Zg==", "Zm8=", "Zm9v", "Zm9vYg==", "Zm9vYmE=", "Zm9vYmFy"]
    for i in 0..plain.len {
        let s = match core::get(plain, i) { Some(v) => v, None => return false }
        let ref64 = match core::get(encoded, i) { Some(v) => v, None => return false }
        let data = match Bytes::from_str(mut p, s) { Ok(v) => v, Err(_) => return false }
        if !match encoding::base64_encode(mut p, data) { Ok(v) => v.eq(ref64), Err(_) => false } { return false }
        if !match encoding::base64_decode(mut p, ref64) { Ok(v) => v.eq(data), Err(_) => false } { return false }
    }
    let invalid: Slice[Str] = ["Zg", "Zg=", "=m8=", "Zm=8", "Zm9=", "Zg===", "Zg==\n", "Zh==", "====", "-_8="]
    let before = p.remaining()
    for i in 0..invalid.len {
        let s = match core::get(invalid, i) { Some(v) => v, None => return false }
        if !match encoding::base64_decode(mut p, s) { Err(encoding::InvalidBase64) => true, _ => false } { return false }
    }
    if p.remaining() != before { return false }
    let b = match encoding::hex_decode(mut p, "FBff") { Ok(v) => v, Err(_) => return false }
    if !match encoding::base64url_encode(mut p, b) { Ok(v) => v.eq("-_8"), Err(_) => false } { return false }
    if !match encoding::base64url_decode(mut p, "-_8") { Ok(v) => v.eq(b), Err(_) => false } { return false }
    if !match encoding::base64url_decode(mut p, "+/8") { Err(encoding::InvalidBase64) => true, _ => false } { return false }
    if !match encoding::base64url_decode(mut p, "Z") { Err(encoding::InvalidBase64) => true, _ => false } { return false }
    if !match encoding::hex_decode(mut p, "abc") { Err(encoding::InvalidHex) => true, _ => false } { return false }
    if !match encoding::hex_decode(mut p, "x0") { Err(encoding::InvalidHex) => true, _ => false } { return false }
    pool exact = StackPool::fixed(20)
    pool short = StackPool::fixed(19)
    if !match encoding::hex_encode(mut exact, b) { Ok(s) => s.eq("fbff"), Err(_) => false } { return false }
    if !match encoding::base64_encode(mut short, b) { Err(encoding::EncodingPoolFull) => true, _ => false } { return false }
    if exact.remaining() != 0 || short.remaining() != 19 { return false }
    let fields = match encoding::csv_parse_row(mut p, ",\"c,d\",\"a\"\"b\",\"e\r\nf\",猫,\r\n") { Ok(v) => v, Err(_) => return false }
    if fields.len != 6 || !field_is(fields, 0, "") || !field_is(fields, 2, "a\"b") || !field_is(fields, 3, "e\r\nf") || !field_is(fields, 5, "") { return false }
    if !match encoding::csv_format_row(mut p, fields) { Ok(v) => v.eq(",\"c,d\",\"a\"\"b\",\"e\r\nf\",猫,"), Err(_) => false } { return false }
    let bad_rows: Slice[Str] = ["a\"b", "\"ab", "\"ab\"!", "a\nb"]
    for i in 0..bad_rows.len {
        let s = match core::get(bad_rows, i) { Some(v) => v, None => return false }
        if !match encoding::csv_parse_row(mut p, s) { Err(encoding::InvalidCsv) => true, _ => false } { return false }
    }
    pool csv_short = StackPool::fixed(76)
    pool csv_exact = StackPool::fixed(77)
    if !match encoding::csv_parse_row(mut csv_short, "\"a\"\"b\"") { Err(encoding::EncodingPoolFull) => true, _ => false } { return false }
    if !match encoding::csv_parse_row(mut csv_exact, "\"a\"\"b\"") { Ok(v) => v.len == 1, _ => false } { return false }
    csv_short.remaining() == 76 && csv_exact.remaining() == 0
}

fn arguments() -> bool {
    pool p = StackPool::fixed(4096)
    let argv: Slice[Str] = ["tool", "-v", "--limit", "10", "input", "-n", "-2", "--tag=", "--", "-x"]
    let a = match cli::parse(mut p, argv) { Ok(v) => v, Err(_) => return false }
    if !same(cli::program_name(a), "tool") || !cli::has_flag(a, "-v", "--verbose") { return false }
    if !match cli::option_i64(a, "", "limit") { Some(v) => v == 10, None => false } { return false }
    if !match cli::option_i64(a, "n", "") { Some(v) => v == -2, None => false } { return false }
    if !match cli::option_str(a, "", "tag") { Some(v) => v.len == 0, None => false } { return false }
    let xs = cli::positionals(a)
    if xs.len != 2 || !field_is(xs, 0, "input") || !field_is(xs, 1, "-x") { return false }
    let switches: Slice[Str] = ["-v", "--verbose"]
    let options: Slice[Str] = ["-n", "--limit"]
    let missing: Slice[Str] = ["tool", "-n", "--verbose"]
    if !match cli::parse_known(mut p, missing, switches, options) { Err(cli::MissingValue) => true, _ => false } { return false }
    let bad: Slice[Str] = ["tool", "--other"]
    if !match cli::parse_known(mut p, bad, switches, options) { Err(cli::UnknownFlag) => true, _ => false } { return false }
    pool tiny = StackPool::fixed(1)
    match cli::parse(mut tiny, argv) { Err(cli::CliPoolFull) => true, _ => false }
}

fn main() -> i64 ! IO {
    if !arguments() { return 1 }
    if !codecs() { return 2 }
    if !digest_vectors() { return 3 }
    0
}
"#;

fn build(source: &Path, dir: &Path, backend: &str) -> PathBuf {
    let exe = dir.join(backend);
    let output = Command::new(env!("CARGO_BIN_EXE_trout"))
        .args(["build", "--bin", "--backend", backend, "-o"])
        .arg(&exe)
        .arg(source)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{backend}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    exe
}

#[test]
fn published_vectors_and_bounded_parsers_match_on_three_backends() {
    let dir = std::env::temp_dir().join(format!("trout_cli_encoding_hash_{}", std::process::id()));
    fs::create_dir_all(&dir).unwrap();
    let source = dir.join("main.tr");
    fs::write(&source, CLIENT).unwrap();
    fs::write(
        dir.join("trout.toml"),
        "[package]\nname = \"codec_client\"\nentry = \"main.tr\"\n",
    )
    .unwrap();
    let project = trout_check::resolve_project(&dir).unwrap();
    let files: Vec<_> = project.files.into_iter().map(|(_, _, ast)| ast).collect();
    let mir = lower_to_mir("codec_client", &files, &Default::default()).unwrap();
    let result = run_mir_main(&mir, 40_000_000).unwrap();
    assert_eq!(result.ret_i64, 0, "MIR stdout: {:?}", result.stdout);
    let expected = concat!(
        "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855\n",
        "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad\n",
        "248d6a61d20638b8e5c026930c3e6039a33ce45964ff2167f6ecedd419db06c1\n",
        "cf5b16a778af8380036ce59e7b0492370b249b11e8f07a51afac45037afee9d1\n",
        "3421780262\n492395637191921148\n11831194018420276491\n",
    );
    assert_eq!(result.stdout_bytes, expected.as_bytes());
    for backend in ["cranelift", "llvm"] {
        let exe = build(&source, &dir, backend);
        let run = Command::new(exe).output().unwrap();
        assert_eq!(run.status.code(), Some(0), "{backend}: {run:?}");
        assert_eq!(run.stdout, result.stdout_bytes, "{backend}");
        assert_eq!(run.stderr, result.stderr_bytes, "{backend}");
    }
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn real_process_arguments_use_the_same_parser() {
    let dir = std::env::temp_dir().join(format!("trout_parse_env_{}", std::process::id()));
    fs::create_dir_all(&dir).unwrap();
    let source = dir.join("args.tr");
    fs::write(
        &source,
        r#"use std::cli
fn main() -> i64 ! Env {
    pool p = StackPool::fixed(8192)
    let a = match cli::parse_env(mut p, 1024) { Ok(v) => v, Err(_) => return 1 }
    let program = cli::program_name(a)
    if program.len == 0 || !cli::has_flag(a, "v", "verbose") { return 2 }
    if !match cli::option_i64(a, "n", "limit") { Some(v) => v == -10, None => false } { return 3 }
    let rest = cli::positionals(a)
    if rest.len != 1 { return 4 }
    if !match core::get(rest, 0) { Some(s) => s.eq("--input"), None => false } { return 5 }
    0
}
"#,
    )
    .unwrap();
    for backend in ["cranelift", "llvm"] {
        let exe = build(&source, &dir, backend);
        let run = Command::new(exe)
            .args(["-v", "--limit", "-10", "--", "--input"])
            .output()
            .unwrap();
        assert_eq!(run.status.code(), Some(0), "{backend}: {run:?}");
    }
    fs::remove_dir_all(dir).unwrap();
}
