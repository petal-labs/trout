//! Regression tests for the gaps that the prototype apps found (#377).

use std::{
    fs,
    io::Write,
    path::{Path, PathBuf},
    process::{Command, Output, Stdio},
};
use trout_llvm::NativeScratch;

fn trout(dir: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_trout"))
        .current_dir(dir)
        .args(args)
        .output()
        .unwrap()
}

fn scratch(source: &str) -> NativeScratch {
    let dir = NativeScratch::create().unwrap();
    fs::write(dir.join("main.tr"), source).unwrap();
    dir
}

fn build(dir: &Path, backend: &str) -> PathBuf {
    let app = dir
        .join(backend)
        .with_extension(std::env::consts::EXE_EXTENSION);
    let mut args = vec!["build", "--bin", "-o", app.to_str().unwrap()];
    if backend == "llvm" {
        args.push("--release");
    }
    args.push("main.tr");
    let out = trout(dir, &args);
    assert!(out.status.success(), "{backend}: {out:?}");
    app
}

/// Builds and runs `source` on both native backends.
fn outputs(source: &str) -> [String; 2] {
    let dir = scratch(source);
    ["cranelift", "llvm"].map(|backend| {
        let out = Command::new(build(&dir, backend))
            .current_dir(&*dir)
            .output()
            .unwrap();
        assert!(out.status.success(), "{backend}: {out:?}");
        String::from_utf8(out.stdout).unwrap()
    })
}

fn prints(source: &str, expected: &str) {
    for out in outputs(source) {
        assert_eq!(out, expected, "{source}");
    }
}

fn lifetimes(prefix: impl Fn(&str) -> bool) -> Vec<(String, String)> {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/pool_lifetimes");
    let mut files: Vec<_> = fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().path())
        .map(|p| {
            let name = p.file_stem().unwrap().to_str().unwrap().to_owned();
            (name, fs::read_to_string(p).unwrap())
        })
        .filter(|(name, _)| prefix(name))
        .collect();
    files.sort();
    files
}

/// #371: a call extends a lifetime only through the arguments its callee keeps.
#[test]
fn arguments_that_are_not_kept_may_be_shorter_lived() {
    let accepted = lifetimes(|name| name.starts_with("ok_"));
    assert!(accepted.len() >= 7);
    for (_, source) in accepted {
        let dir = scratch(&source);
        build(&dir, "cranelift");
    }
}

/// #371: inference must not lose a view that a callee really keeps or returns.
#[test]
fn kept_and_returned_views_are_rejected() {
    let rejected = lifetimes(|name| !name.starts_with("ok_"));
    assert!(rejected.len() >= 10);
    for (name, source) in rejected {
        let dir = scratch(&source);
        let out = trout(&dir, &["build", "--bin", "-o", "app", "main.tr"]);
        let err = String::from_utf8_lossy(&out.stderr);
        assert!(
            !out.status.success() && err.contains("escapes its owner's lexical scope"),
            "{name}: {err}"
        );
        // Every error has a position.
        assert!(err.contains("main.tr:"), "{name}: {err}");
    }
}

#[test]
fn a_lifetime_error_names_the_value_the_pool_the_holder_and_the_line() {
    let [(_, source)] = &lifetimes(|name| name == "kept_directly")[..] else {
        panic!("missing fixture");
    };
    let dir = scratch(source);
    let out = trout(&dir, &["build", "--bin", "-o", "app", "main.tr"]);
    let err = String::from_utf8_lossy(&out.stderr);
    let line = 1 + source
        .lines()
        .position(|l| l.contains("put(mut k, s)"))
        .unwrap();
    for part in [
        format!("main.tr:{line}:"),
        "value `s`".into(),
        "pool `inner`".into(),
        "`put` keeps it in `k`".into(),
    ] {
        assert!(err.contains(&part), "missing {part}: {err}");
    }
}

/// The pool-backed half of #367.
#[test]
fn an_http_handler_may_hold_slices() {
    let dir = scratch(
        r#"use std::channel

use std::http

use std::net

struct App {
    hits: Slice[i64],
}

impl http::Handler for App {
    pub fn handle(mut self, mut p: @stack, request_msg: http::Request) -> Result[http::Response, http::HttpError] @p ! Alloc(p) {
        let mut hits = self.hits
        let _ = core::set(mut hits, 0, 1)
        http::response_text(mut p, http::status_ok(), "ok\n")
    }
}

pub fn main() -> i64 ! Async, Net, Clock, Mem {
    pool p = StackPool::fixed(4096)
    let hits = match p.try_alloc_slice[i64](1, 0) {
        Ok(h) => h,
        Err(_) => return 1,
    }
    let mut stop = match channel::bounded[bool](mut p, 1) {
        Ok(c) => c,
        Err(_) => return 1,
    }
    let listener = match net::listen(mut p, "127.0.0.1:0") {
        Ok(l) => l,
        Err(_) => return 1,
    }
    let _ = stop.try_send(true)
    match http::default_server().serve_tcp[App](move listener, stop, App { hits: hits }).await {
        Ok(_) => 0,
        Err(_) => 1,
    }
}
"#,
    );
    let app = build(&dir, "cranelift");
    assert!(Command::new(app).status().unwrap().success());
}

/// #378
#[test]
fn branches_can_return_tuples_of_views() {
    prints(
        r#"struct Named {
    name: Str,
    n: i64,
}

fn pick(mut p: @stack, n: i64) -> (Str, (Named, Slice[i64])) ! Alloc(p) {
    match n {
        0 => ("zero", (Named { name: "z", n: 0 }, [])),
        _ => match Str::from_lit(mut p, "pooled") {
            Ok(s) => (s, (Named { name: s, n: n }, [])),
            Err(_) => ("", (Named { name: "", n: 0 }, [])),
        },
    }
}

fn main() -> i64 ! IO {
    let flag = true
    let (a, b) = if flag {
        ("x", 1)
    } else {
        ("yy", 2)
    }
    println(a.len + b)
    pool p = StackPool::fixed(256)
    let (text, (named, _)) = pick(mut p, 5)
    println(text)
    println(named.name.len + named.n)
    0
}
"#,
        "2\npooled\n11\n",
    );
}

/// #379
#[test]
fn tuple_types_are_explicit_type_arguments() {
    prints(
        r#"fn same[T](x: T) -> T {
    x
}

fn main() -> i64 ! IO {
    pool p = StackPool::fixed(512)
    match p.try_alloc_slice[(i64, i64)](2, (0, 0)) {
        Ok(xs) => println(xs.len),
        Err(_) => println(-1),
    }
    let (name, (n, on)) = same[(Str, (i64, bool))](("ab", (40, true)))
    println(name.len + n)
    println(on)
    0
}
"#,
        "2\n42\n1\n",
    );
}

/// #386
#[test]
fn a_dyn_method_can_be_called_on_an_indexed_element() {
    prints(
        r#"spec Cmd {
    fn run(mut self, n: i64) -> i64
}

struct Add {
    total: i64,
}

impl Cmd for Add {
    fn run(mut self, n: i64) -> i64 {
        self.total += n
        self.total
    }
}

struct Entry {
    name: Str,
    cmd: Box[dyn Cmd],
}

fn main() -> i64 ! IO {
    pool p = StackPool::fixed(256)
    match p.try_alloc_box[dyn Cmd](Add { total: 2 }) {
        Ok(a) => {
            let table: Slice[Box[dyn Cmd]] = [a]
            println(table[0].run(40))
            let entries: Slice[Entry] = [Entry { name: "add", cmd: a }]
            println(entries[0].cmd.run(1))
        },
        Err(_) => println(-1),
    }
    0
}
"#,
        "42\n43\n",
    );
}

#[test]
fn variant_patterns_nest_to_any_depth() {
    prints(
        r#"enum Inner {
    A,
    B(i64),
    C(Option[bool]),
}

enum Mid {
    M(Inner),
    N,
}

fn f(r: Result[i64, Mid]) -> i64 {
    match r {
        Ok(7) => 70,
        Ok(n) => n,
        Err(M(A)) => 1,
        Err(M(B(5))) => 2,
        Err(M(B(n))) => n * 10,
        Err(M(C(Some(true)))) => 3,
        Err(M(C(Some(_)))) => 4,
        Err(M(C(None))) => 5,
        Err(N) => 6,
    }
}

fn main() -> i64 ! IO {
    println(f(Ok(7)) + f(Ok(8)))
    println(f(Err(M(A))) + f(Err(M(B(5)))) + f(Err(M(B(6)))))
    println(f(Err(M(C(Some(true))))) * 100 + f(Err(M(C(Some(false))))) * 10 + f(Err(M(C(None)))))
    println(f(Err(N)))
    0
}
"#,
        "78\n63\n345\n6\n",
    );
}

#[test]
fn a_parameter_can_have_the_name_of_a_generated_value() {
    prints(
        r#"fn set(mut out_ret: Str, word_1: Str, entry: i64) -> Str {
    out_ret = word_1
    if entry > 0 {
        out_ret
    } else {
        ""
    }
}

fn main() -> i64 ! IO {
    let mut a = ""
    println(set(mut a, "x", 1))
    println(a)
    0
}
"#,
        "x\nx\n",
    );
}

/// #376
#[test]
fn code_point_escapes_work_and_bad_ones_have_a_position() {
    let source =
        "fn main() -> i64 ! IO {\n    println(\"\\x41\\u{e9}\\u{1F41F}\\\\u{1b}\")\n    0\n}\n";
    prints(source, "A\u{e9}\u{1F41F}\\u{1b}\n");
    // The formatter keeps the escapes as they are written.
    let dir = scratch(source);
    assert!(trout(&dir, &["fmt", "main.tr"]).status.success());
    assert_eq!(fs::read_to_string(dir.join("main.tr")).unwrap(), source);

    for bad in [
        "\\u{d800}",
        "\\u{110000}",
        "\\u{}",
        "\\u{1234567}",
        "\\u1b",
        "\\u{1b",
        "\\x80",
        "\\x1",
        "\\xg0",
        "\\q",
        "\\é",
    ] {
        let source = format!(
            "fn main() -> i64 ! IO {{\n    println(\"ok\")\n    println(\"{bad}\")\n    0\n}}\n"
        );
        let dir = scratch(&source);
        let manifest = "[package]\nname = \"esc\"\nversion = \"0.1.0\"\nentry = \"main.tr\"\n";
        let loose = trout(&dir, &["check", "main.tr"]);
        let fmt = trout(&dir, &["fmt", "main.tr"]);
        fs::write(dir.join("trout.toml"), manifest).unwrap();
        for out in [loose, fmt, trout(&dir, &["check"])] {
            let err = String::from_utf8_lossy(&out.stderr);
            assert!(
                !out.status.success() && err.contains("main.tr:3:14") && err.contains("E0002"),
                "{bad}: {err}"
            );
        }
    }
}

/// #370, and the standard streams of a program under `trout run` (#414).
#[test]
fn run_passes_arguments_and_standard_input() {
    let source = r#"use std::env

use std::io

fn main() -> i64 ! Env, IO {
    pool p = StackPool::fixed(8192)
    match env::args(mut p, 4096) {
        Ok(args) => {
            for i in 1..args.len {
                match core::get(args, i) {
                    Some(a) => println(a),
                    None => {
                    },
                }
            }
        },
        Err(_) => return 1,
    }
    match io::stdin_text(mut p, 100) {
        Ok(s) => println(s.len),
        Err(_) => return 1,
    }
    7
}
"#;
    let dir = scratch(source);
    fs::write(
        dir.join("trout.toml"),
        "[package]\nname = \"args\"\nversion = \"0.1.0\"\nentry = \"main.tr\"\n",
    )
    .unwrap();
    for target in [&["main.tr"][..], &[], &["--manifest", "trout.toml"]] {
        let mut child = Command::new(env!("CARGO_BIN_EXE_trout"))
            .current_dir(&*dir)
            .arg("run")
            .args(target)
            .args(["--", "3", "--verbose", "--", "-x"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        child.stdin.take().unwrap().write_all(b"hello").unwrap();
        let out = child.wait_with_output().unwrap();
        assert_eq!(out.status.code(), Some(7), "{target:?}: {out:?}");
        assert_eq!(
            String::from_utf8_lossy(&out.stdout).replace('\r', ""),
            "3\n--verbose\n--\n-x\n5\n"
        );
    }
    let json = trout(&dir, &["run", "--json", "--", "3"]);
    let json = String::from_utf8_lossy(&json.stdout).into_owned();
    assert!(
        json.contains("\"exit_code\": 7") && json.contains("3\\n0\\n"),
        "{json}"
    );
}

/// #374 and #380
#[test]
fn bad_text_and_long_lines_have_their_own_errors() {
    let source = r#"use std::fs

use std::io

fn name(e: io::IoError) -> Str {
    match e {
        io::Kind(io::LineTooLong) => "too long",
        io::Kind(io::InvalidData) => "not text",
        io::IoFailed => "failed",
        _ => "other",
    }
}

fn main() -> i64 ! FS, IO {
    pool p = StackPool::fixed(8192)
    match fs::read_to_str(mut p, "bad.txt") {
        Err(fs::InvalidData) => println("InvalidData"),
        _ => println("other"),
    }
    // Every line is longer than the buffer, so each one crosses a boundary.
    let mut r = match io::buf_reader[io::Stdin](mut p, move io::stdin_stream(), 4) {
        Ok(v) => v,
        Err(_) => return 1,
    }
    for i in 0..4 {
        match r.read_line(mut p, 8) {
            Ok(Some(s)) => println(s),
            Ok(None) => println("end"),
            Err(e) => println(name(e)),
        }
    }
    let mut small = match Bytes::try_alloc(mut p, 3, 0) {
        Ok(b) => b,
        Err(_) => return 1,
    }
    match r.read_line_into(mut small) {
        Err(e) => println(name(e)),
        Ok(_) => println("ok"),
    }
    match r.read_line_into(mut small) {
        Ok(Some(n)) => println(n),
        _ => println("error"),
    }
    0
}
"#;
    let dir = scratch(source);
    fs::write(dir.join("bad.txt"), [0xff, 0xfe]).unwrap();
    fs::write(
        dir.join("in.txt"),
        b"first ok\nthis line is too long\n\xff\xfe not\nlast ok\nlong\nabc\n",
    )
    .unwrap();
    for backend in ["cranelift", "llvm"] {
        let out = Command::new(build(&dir, backend))
            .current_dir(&*dir)
            .stdin(fs::File::open(dir.join("in.txt")).unwrap())
            .output()
            .unwrap();
        assert_eq!(
            String::from_utf8_lossy(&out.stdout).replace('\r', ""),
            "InvalidData\nfirst ok\ntoo long\nnot text\nlast ok\ntoo long\n3\n",
            "{backend}"
        );
    }
}

/// #373
#[cfg(unix)]
#[test]
fn atomic_writes_keep_the_mode_and_refuse_links() {
    use std::os::unix::fs::{PermissionsExt, symlink};
    let dir = scratch(
        r#"use std::fs

fn main() -> i64 ! FS, Rand {
    pool p = StackPool::fixed(4096)
    let data = match Bytes::from_str(mut p, "new\n") {
        Ok(b) => b,
        Err(_) => return 1,
    }
    match fs::write_atomic(mut p, "data.txt", data) {
        Ok(_) => 0,
        Err(fs::Unsupported) => 2,
        Err(_) => 1,
    }
}
"#,
    );
    let app = build(&dir, "cranelift");
    let run = || {
        Command::new(&app)
            .current_dir(&*dir)
            .status()
            .unwrap()
            .code()
    };
    let data = dir.join("data.txt");
    let mode = || fs::metadata(&data).unwrap().permissions().mode() & 0o7777;

    assert_eq!(run(), Some(0));
    assert_eq!(mode(), 0o600, "a new file is private");
    for kept in [0o644, 0o640, 0o755] {
        fs::write(&data, "old\n").unwrap();
        fs::set_permissions(&data, fs::Permissions::from_mode(kept)).unwrap();
        assert_eq!(run(), Some(0));
        assert_eq!(mode(), kept);
        assert_eq!(fs::read(&data).unwrap(), b"new\n");
    }

    fs::write(&data, "old\n").unwrap();
    fs::rename(&data, dir.join("real.txt")).unwrap();
    for target in ["real.txt", "missing.txt"] {
        symlink(target, &data).unwrap();
        assert_eq!(run(), Some(2));
        assert!(fs::symlink_metadata(&data).unwrap().is_symlink());
        fs::remove_file(&data).unwrap();
    }
    assert_eq!(fs::read(dir.join("real.txt")).unwrap(), b"old\n");
    let leftovers: Vec<_> = fs::read_dir(&*dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().into_string().unwrap())
        .filter(|n| n.starts_with(".trout-"))
        .filter(|n| n != ".trout-cache")
        .collect();
    assert!(leftovers.is_empty(), "{leftovers:?}");
}

/// #369
#[test]
fn named_constants_have_their_value_in_proofs() {
    let dir = NativeScratch::create().unwrap();
    fs::write(
        dir.join("trout.toml"),
        "[package]\nname = \"consts\"\nversion = \"0.1.0\"\nentry = \"main.tr\"\n\n[verify]\nstrict = true\n",
    )
    .unwrap();
    let limits = |cap: i64| {
        let source = format!(
            "pub const CAP: i64 = {cap}\n\npub const SMALL: u8 = 200\n\npub const STEP: i64 = CAP / 4 - 1\n\npub const ON: bool = true\n"
        );
        fs::write(dir.join("limits.tr"), source).unwrap();
    };
    fs::write(
        dir.join("main.tr"),
        r#"use limits

const LOW: i64 = -5

pub fn named(id: i64) -> i64
  ens ret < limits::CAP
{
    if id < limits::CAP {
        id
    } else {
        0
    }
}

fn derived(id: i64) -> i64
  ens ret <= 255
{
    if id <= limits::STEP {
        id
    } else {
        0
    }
}

fn small(x: u8) -> u8
  ens ret <= limits::SMALL
{
    if x <= limits::SMALL {
        x
    } else {
        limits::SMALL
    }
}

fn above(x: i64) -> i64
  req x > LOW
  ens ret > -5
{
    x
}

fn shadow(LOW: i64) -> i64
  ens ret == LOW
{
    LOW
}

fn flag() -> i64
  ens ret == 1
{
    if limits::ON {
        1
    } else {
        0
    }
}

fn main() -> i64 {
    above(0) + flag() + shadow(-1)
}
"#,
    )
    .unwrap();
    limits(1024);
    let out = trout(&dir, &["verify", "--strict"]);
    assert!(out.status.success(), "{out:?}");

    // A new value invalidates a cached proof, and a false claim is refuted. The
    // counterexample never assigns a value to a constant.
    limits(2000);
    let out = trout(&dir, &["verify", "--strict"]);
    let text =
        String::from_utf8_lossy(&out.stdout).into_owned() + &String::from_utf8_lossy(&out.stderr);
    assert!(!out.status.success(), "{text}");
    assert!(
        text.contains("derived -> refuted") && text.contains("named -> proven"),
        "{text}"
    );
    assert!(
        !text.contains("\"limits") && !text.contains("STEP\""),
        "{text}"
    );
}
