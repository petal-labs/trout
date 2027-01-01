use std::{fs, path::Path, process::Command};
use trout_mir::{interp::run_mir_fn_with_files, lower_to_mir};

const CLIENT: &str = r#"use std::str as text
use std::bytes
use std::fmt
use std::io
fn main() -> i64 ! IO {
    pool p = StackPool::fixed(4096)
    pool small = StackPool::fixed(0)
    if !match text::replace(mut small, "a", "a", "🐟") { Err(_) => true, Ok(_) => false } { return 1 }
    if text::char_count("é🐟") != 2 || text::rfind("魚x魚", "魚") != 4 { return 2 }
    let pieces = match text::split_all(mut p, "a🐟b🐟", "🐟") { Ok(v) => v, Err(_) => return 3 }
    if pieces.len != 3 { return 4 }
    for i in 0..3 { println(match core::get(pieces, i) { Some(s) => s, None => return 5 }) }
    println(match text::to_ascii_upper(mut p, "café🐟") { Ok(s) => s, Err(_) => return 6 })
    let mut data = match Bytes::try_alloc(mut p, 8, 0) { Ok(v) => v, Err(_) => return 7 }
    if !bytes::write_u64_be(mut data, 0, ((-2) as u64)) { return 8 }
    if bytes::write_u32_le(mut data, i64::MAX, 1) || bytes::write_u16_be(mut data, -1, 1) { return 9 }
    if !match bytes::read_u64_be(data, 0) { Some(n) => n == ((-2) as u64), None => false } { return 10 }
    if !match bytes::read_u16_le(data, 6) { Some(n) => n == 65279, None => false } { return 11 }
    let mut digits = match fmt::writer(mut p, 4) { Ok(w) => w, Err(_) => return 12 }
    if !digits.write_hex(65535) || digits.write_bool(true) { return 13 }
    if fmt::written(digits) != 4 || fmt::remaining(digits) != 0 { return 14 }
    println(fmt::finish_view(digits))
    fmt::clear(mut digits)
    if !fmt::write_i64(mut digits, -12) { return 15 }
    println(match fmt::finish(mut p, digits) { Ok(s) => s, Err(_) => return 16 })
    let prefix = match io::stdin_text(mut p, 2) { Ok(s) => s, Err(_) => return 17 }
    if io::eprintln(prefix) != 3 { return 18 }
    let mut r = match io::reader(mut p, 2) { Ok(v) => v, Err(_) => return 19 }
    let mut w = match io::buffered_writer(mut p, 3) { Ok(v) => v, Err(_) => return 20 }
    let first = match r.read_line(mut p, 4) { Ok(opt) => match opt { Some(s) => s, None => return 21 }, Err(_) => return 22 }
    if !w.write_line(first) { return 23 }
    if !match io::read_line(mut p, mut r, 3) { Err(io::Kind(io::LineTooLong)) => true, _ => false } { return 24 }
    let blank = match r.read_line(mut p, 0) { Ok(opt) => match opt { Some(s) => s, None => return 25 }, Err(_) => return 26 }
    if !io::write_line(mut w, blank) { return 27 }
    let solitary = match r.read_line(mut p, 3) { Ok(opt) => match opt { Some(s) => s, None => return 28 }, Err(_) => return 29 }
    if !w.write_str(solitary) || !w.put(10) { return 30 }
    if !match r.read_line(mut p, 2) { Err(io::Kind(io::InvalidData)) => true, _ => false } { return 31 }
    let tail = match r.read_line(mut p, 5) { Ok(opt) => match opt { Some(s) => s, None => return 32 }, Err(_) => return 33 }
    if !w.write_str(tail) || !w.flush() { return 34 }
    if !match r.read_line(mut p, 0) { Ok(opt) => match opt { None => true, Some(_) => false }, Err(_) => false } { return 35 }
    let mut binary = match Bytes::try_alloc(mut p, 2, 255) { Ok(b) => b, Err(_) => return 36 }
    binary[0] = 0
    if !io::write_bytes(mut w, binary) || !w.flush() { return 37 }
    if io::print("!") != 1 { return 38 }
    0
}"#;

// Run the interpreter in a child process so its host file table gets the same
// stdin as each native executable without changing the Rust test runner's stdin.
fn interpret(dir: &Path) {
    let project = trout_check::resolve_project(dir).unwrap();
    let files: Vec<_> = project.files.into_iter().map(|(_, _, ast)| ast).collect();
    let mir = lower_to_mir("text_client", &files, &Default::default()).unwrap();
    let out =
        run_mir_fn_with_files(&mir, "trout_main", &[], 5_000_000, &mut Default::default()).unwrap();
    assert_eq!(out.ret_i64, 0, "MIR stdout: {:?}", out.stdout);
    fs::write(dir.join("mir.stdout"), out.stdout_bytes).unwrap();
    fs::write(dir.join("mir.stderr"), out.stderr_bytes).unwrap();
}

#[test]
fn text_codecs_and_streams_match_on_all_backends() {
    const DRIVER: &str = "TROUT_TEST_TEXT_IO_INTERPRETER_DIR";
    if let Some(dir) = std::env::var_os(DRIVER) {
        interpret(Path::new(&dir));
        return;
    }
    let dir = std::env::temp_dir().join(format!("trout_std_text_io_{}", std::process::id()));
    fs::create_dir_all(&dir).unwrap();
    let source = dir.join("main.tr");
    fs::write(&source, CLIENT).unwrap();
    fs::write(
        dir.join("trout.toml"),
        "[package]\nname = \"text_client\"\nentry = \"main.tr\"\n",
    )
    .unwrap();
    let input = dir.join("stdin");
    fs::write(
        &input,
        [
            b"\xc3\xa9".as_slice(),
            "🐟\r\nlonger\n\na\rb\n".as_bytes(),
            b"\xff\ntail\r",
        ]
        .concat(),
    )
    .unwrap();
    let interp = Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "text_codecs_and_streams_match_on_all_backends",
            "--nocapture",
        ])
        .env(DRIVER, &dir)
        .stdin(fs::File::open(&input).unwrap())
        .output()
        .unwrap();
    assert!(
        interp.status.success(),
        "{}",
        String::from_utf8_lossy(&interp.stderr)
    );
    let stdout = fs::read(dir.join("mir.stdout")).unwrap();
    let stderr = fs::read(dir.join("mir.stderr")).unwrap();
    assert_eq!(
        stdout,
        [
            "a\nb\n\nCAFé🐟\nffff\n-12\n🐟\n\na\rb\ntail\r".as_bytes(),
            b"\x00\xff!"
        ]
        .concat()
    );
    assert_eq!(stderr, "é\n".as_bytes());
    for backend in ["cranelift", "llvm"] {
        let exe = dir.join(backend);
        let build = Command::new(env!("CARGO_BIN_EXE_trout"))
            .args(["build", "--bin", "--backend", backend, "-o"])
            .arg(&exe)
            .arg(&source)
            .output()
            .unwrap();
        assert!(
            build.status.success(),
            "{backend}: {}",
            String::from_utf8_lossy(&build.stderr)
        );
        let run = Command::new(exe)
            .stdin(fs::File::open(&input).unwrap())
            .output()
            .unwrap();
        assert_eq!(run.status.code(), Some(0), "{backend}: {run:?}");
        assert_eq!(run.stdout, stdout, "{backend}");
        assert_eq!(run.stderr, stderr, "{backend}");
    }
    fs::remove_dir_all(dir).unwrap();
}
