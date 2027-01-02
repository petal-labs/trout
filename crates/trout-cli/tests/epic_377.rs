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
    pub fn handle(self, mut p: @stack, request_msg: http::Request) -> Result[http::Response, http::HttpError] @p ! Alloc(p) {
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

fn passes_check(source: &str) {
    let out = trout(&scratch(source), &["check", "main.tr"]);
    assert!(out.status.success(), "{source}: {out:?}");
}

fn check_errors(source: &str) -> String {
    let dir = scratch(source);
    let out = trout(&dir, &["check", "main.tr"]);
    assert!(!out.status.success(), "{out:?}");
    String::from_utf8(out.stderr).unwrap()
}

/// #381: every command that reports an error says where it is.
#[test]
fn errors_have_a_position_in_every_command() {
    let dir =
        scratch("fn say() ! IO {\n    println(1)\n}\n\nfn main() -> i64 {\n    say()\n    0\n}\n");
    for command in ["check", "build", "run", "test"] {
        let mut args = vec![command];
        if command == "build" {
            args.extend(["--bin", "-o", "app"]);
        }
        args.push("main.tr");
        let out = trout(&dir, &args);
        let err = String::from_utf8_lossy(&out.stderr);
        assert!(!out.status.success(), "{command}: {err}");
        assert!(err.contains("main.tr:6:"), "{command}: {err}");
    }
}

/// #383: a function that cannot be stored is rejected where it is stored.
#[test]
fn a_stored_function_is_rejected_by_check() {
    let declared = check_errors(
        "fn two(n: i64) -> i64 {
    n + 2
}

struct Route {
    handler: fn(i64) -> i64,
}

enum Event {
    On(fn(i64) -> i64),
}

fn pick() -> fn(i64) -> i64 {
    two
}

fn main() -> i64 {
    0
}
",
    );
    let stored = check_errors(
        "fn two(n: i64) -> i64 {
    n + 2
}

fn named() -> i64 {
    let h = two
    h(40)
}

fn listed() -> i64 {
    let hs = [|n| n + 1]
    1
}

fn main() -> i64 {
    0
}
",
    );
    for (errors, lines) in [(declared, [6, 10, 13].as_slice()), (stored, &[6, 11])] {
        assert_eq!(errors.matches("[E0327]").count(), lines.len(), "{errors}");
        assert!(errors.contains("Box[dyn Spec]"), "{errors}");
        for line in lines {
            assert!(errors.contains(&format!("main.tr:{line}:")), "{errors}");
        }
    }
}

#[test]
fn a_function_can_still_be_passed_and_a_closure_named() {
    prints(
        "fn twice(f: fn(i64) -> i64, n: i64) -> i64 {
    f(f(n))
}

fn two(n: i64) -> i64 {
    n + 2
}

fn main() -> i64 ! IO {
    let h = |n| n * 3
    println(twice(two, 1))
    println(twice(|n| n + 5, h(1)))
    0
}
",
        "5\n13\n",
    );
}

/// #384: `A::f` runs the function of the type that `A` stands for.
#[test]
fn receiverless_spec_functions_are_called_through_a_type_parameter() {
    prints(
        r#"spec Make {
    fn make(n: i64) -> i64

    fn name() -> Str
}

spec Parse {
    fn parse(s: Str) -> Option[Self]

    fn merge(a: Self, b: Self) -> Result[Self, Str]

    fn size(self) -> i64
}

struct Id {
    value: i64,
}

struct Name {
    text: Str,
    n: i64,
}

struct Pair[T] {
    a: T,
    b: T,
}

impl Make for Id {
    fn make(n: i64) -> i64 {
        n + 1
    }

    fn name() -> Str {
        "Id"
    }
}

impl Make for Name {
    fn make(n: i64) -> i64 {
        helper(n) * 2
    }

    fn name() -> Str {
        "Name"
    }
}

fn helper(n: i64) -> i64 {
    n + 100
}

impl[T] Make for Pair[T] {
    fn make(n: i64) -> i64 {
        n * 7
    }

    fn name() -> Str {
        "Pair"
    }
}

impl Make for i64 {
    fn make(n: i64) -> i64 {
        -n
    }

    fn name() -> Str {
        "i64"
    }
}

impl Parse for Id {
    fn parse(s: Str) -> Option[Self] {
        if s.len == 0 {
            return None
        }
        Some(Self { value: s.len })
    }

    fn merge(a: Self, b: Self) -> Result[Self, Str] {
        Ok(Self { value: a.value + b.value })
    }

    fn size(self) -> i64 {
        self.value
    }
}

impl Parse for Name {
    fn parse(s: Str) -> Option[Self] {
        Some(Name { text: s, n: 1 })
    }

    fn merge(a: Self, b: Self) -> Result[Self, Str] {
        Err("no")
    }

    fn size(self) -> i64 {
        self.text.len * 10
    }
}

fn build[A: Make](n: i64) -> i64 {
    A::make(n)
}

fn both[A: Make + Parse](s: Str) -> i64 {
    let x: A = match A::parse(s) {
        Some(v) => v,
        None => return -1,
    }
    let y = match A::merge(x, x) {
        Ok(v) => v,
        Err(_) => x,
    }
    y.size() + A::make(1000) + build[A](0)
}

fn names[A: Make, B: Make]() ! IO {
    println(A::name())
    println(B::name())
}

fn main() -> i64 ! IO {
    println(build[Id](41))
    println(build[Name](1))
    println(build[i64](5))
    println(build[Pair[Str]](6))
    println(both[Id]("abc"))
    println(both[Name]("abc"))
    println(both[Id](""))
    names[Id, Name]()
    println(Id::make(1))
    println(Name::make(1))
    0
}
"#,
        "42\n202\n-5\n42\n1008\n2430\n-1\nId\nName\n2\n202\n",
    );
}

#[test]
fn wrong_receiverless_calls_are_explained() {
    let errors = check_errors(
        "spec A1 {
    fn f() -> i64

    fn m(self) -> i64
}

spec A2 {
    fn f() -> i64
}

fn x[T: A1 + A2]() -> i64 {
    T::f()
}

fn y[T: A1]() -> i64 {
    T::g()
}

fn z[T: A1]() -> i64 {
    T::f(1)
}

fn w[T: A1]() -> i64 {
    T::m()
}

fn main() -> i64 {
    0
}
",
    );
    for (line, message) in [
        (12, "`T::f` is ambiguous: both `A1` and `A2` declare it"),
        (16, "no bound of `T` declares a function `g` without `self`"),
        (20, "`T::f` expects 0 arguments, got 1"),
        (24, "no bound of `T` declares a function `m` without `self`"),
    ] {
        assert!(errors.contains(message), "{errors}");
        assert!(errors.contains(&format!("main.tr:{line}:")), "{errors}");
    }
}

/// #418: a local variable can have the name of a test.
#[test]
fn a_local_can_have_the_name_of_a_test() {
    let dir = scratch(
        "fn total(n: i64) -> i64 {
    let keys = n * 2
    keys + 1
}

fn main() -> i64 {
    total(0) - 1
}

@test
fn keys() {
    assert_eq(total(2), 5)
}
",
    );
    let out = trout(&dir, &["test", "main.tr"]);
    assert!(out.status.success(), "{out:?}");

    let errors = check_errors(
        "fn a() -> i64 {
    if true {
        let keys = 1
        let _ = keys
    }
    keys()
    1
}

fn main() -> i64 {
    0
}

@test
fn keys() {
}
",
    );
    assert!(errors.contains("[E0318]"), "{errors}");
    assert!(errors.contains("main.tr:6:"), "{errors}");
}

/// #415: a function without a contract builds, and a bad index still traps.
#[test]
fn an_index_in_unmodeled_code_is_checked_at_run_time() {
    let source = |words: &str| {
        format!(
            "fn second(words: Slice[Str]) -> Option[Str] {{
    Some(words[1])
}}

fn main() -> i64 ! IO {{
    match second({words}) {{
        Some(s) => println(s),
        None => {{}}
    }}
    0
}}
"
        )
    };
    prints(&source(r#"["a", "bc"]"#), "bc\n");
    let dir = scratch(&source(r#"["a"]"#));
    for backend in ["cranelift", "llvm"] {
        let out = Command::new(build(&dir, backend)).output().unwrap();
        assert_eq!(out.status.code(), Some(105), "{backend}: {out:?}");
    }
}

/// #415: a refused build names the expression it could not prove anything about.
#[test]
fn a_refused_build_names_the_expression_and_its_line() {
    let dir = scratch(
        "fn f(words: Slice[i64]) -> Option[i64]
  ens true
{
    Some(words[1])
}

fn main() -> i64 {
    0
}
",
    );
    for args in [
        &["build", "--bin", "-o", "app", "main.tr"][..],
        &["run", "main.tr"],
        &["verify", "--strict", "main.tr"],
    ] {
        let out = trout(&dir, args);
        let err = String::from_utf8_lossy(&out.stderr);
        assert!(!out.status.success(), "{args:?}: {err}");
        assert!(err.contains("`Some(words[1])`"), "{args:?}: {err}");
        assert!(err.contains("main.tr:4:5"), "{args:?}: {err}");
    }
}

/// #429: a type parameter hides a type with the same name, in `std` and in the same file.
#[test]
fn a_type_parameter_hides_a_type_with_its_name() {
    passes_check(
        r#"use std::http

struct H {
    n: i64,
}

impl http::Handler for H {
    pub fn handle(self, mut p: @stack, r: http::Request) -> Result[http::Response, http::HttpError] @p ! Alloc(p) {
        http::response_text(mut p, http::status_ok(), "ok")
    }
}

fn main() -> i64 {
    0
}
"#,
    );
    prints(
        r#"struct T {
    n: i64,
}

impl T {
    fn go(self) -> i64 ! IO {
        println("user")
        1
    }
}

spec Go {
    fn go(self) -> i64
    fn make() -> i64
}

struct Q {
    n: i64,
}

impl Go for Q {
    fn go(self) -> i64 {
        5
    }

    fn make() -> i64 {
        6
    }
}

struct Pair[T] {
    a: T,
}

impl[T: Go] Pair[T] {
    fn both(self) -> i64 {
        self.a.go() + T::make()
    }
}

fn run[T: Go](t: T) -> i64 {
    t.go() + T::make()
}

fn id[T](t: T) -> T {
    let u: T = t
    u
}

fn main() -> i64 ! IO {
    println(run(Q { n: 1 }))
    println(Pair { a: Q { n: 1 } }.both())
    println(id(4))
    println(id(T { n: 9 }).n)
    0
}
"#,
        "11\n11\n4\n9\n",
    );
    prints(
        r#"struct T {
    n: i64,
}

impl T {
    pub fn size() -> i64
      ens ret == 1
    {
        1
    }
}

spec Sized2 {
    fn size() -> i64
}

struct Q {
    n: i64,
}

impl Sized2 for Q {
    fn size() -> i64 {
        5
    }
}

enum E {
    One,
    Two,
}

fn sz[T: Sized2](t: T) -> i64
{
    T::size()
}

fn arr[T](t: T) -> i64 {
    sz2[T](t)
}

fn sz2[T](t: T) -> i64 {
    7
}

fn effectful[E](e: E) -> E {
    e
}

fn cast[T](T: i64, o: T) -> i64 {
    T + 1
}

fn opt[T](o: Option[T]) -> bool {
    match o {
        Some(_) => true,
        None => false,
    }
}

spec Keep {
    fn keep(self, t: i64) -> i64
}

impl Keep for Q {
    fn keep(self, t: i64) -> i64 {
        t + self.n
    }
}

fn use_keep[T](k: T, t: T) -> T {
    k
}

enum Tree[T] {
    Leaf(T),
    Empty,
}

fn leaf[T](t: T) -> Tree[T] {
    Tree::Leaf(t)
}

fn main() -> i64 ! IO {
    println(sz(Q { n: 1 }))
    println(arr(3))
    println(effectful(6))
    println(cast(3, 4))
    println(opt(Some(T { n: 3 })))
    println(use_keep(42, 40))
    println(match leaf(T { n: 3 }) {
        Tree::Leaf(t) => t.n,
        Tree::Empty => 0,
    })
    0
}
"#,
        "5\n7\n6\n4\n1\n42\n3\n",
    );
}

/// #428: a call through a callback has nothing to do with a function of the same name.
#[test]
fn a_callback_hides_a_function_with_its_name() {
    passes_check(
        "use std::clock

fn f() -> i64 ! Async, Clock {
    let _ = clock::sleep_ms(1).await
    1
}

fn main() -> i64 {
    0
}
",
    );
    prints(
        "use std::clock

fn wait() -> i64 ! Async, Clock {
    let _ = clock::sleep_ms(1).await
    1
}

fn quiet(wait: fn() -> i64) -> i64 {
    wait()
}

fn effects[!E](wait: fn() -> i64 ! E) -> i64 ! E {
    wait()
}

fn closure() -> i64 {
    let wait = || 3
    wait()
}

fn hidden(quiet: fn() -> i64 ! IO) -> i64 {
    quiet()
}

fn main() -> i64 ! IO {
    println(quiet(|| 2))
    println(effects(|| 4))
    println(closure())
    println(hidden(|| 9))
    0
}
",
        "2\n4\n3\n9\n",
    );
    prints(
        "spec Runner {
    fn go(self, step: fn(i64) -> i64, n: i64) -> i64
}

struct R {
    k: i64,
}

fn step(n: i64) -> i64
  ens ret == 1
{
    1
}

fn pick(n: i64) -> i64 {
    n * 10
}

impl Runner for R {
    fn go(self, step: fn(i64) -> i64, n: i64) -> i64 {
        step(n) + self.k
    }
}

fn nested(step: fn(i64) -> i64) -> i64 {
    let twice = |x| step(step(x))
    twice(2)
}



fn forward(step: fn(i64) -> i64) -> i64 {
    nested(step)
}

fn generic[R](r: R, step: fn(R) -> i64) -> i64 {
    step(r)
}

fn named(step: i64) -> i64
  ens ret == step
{
    step
}

fn main() -> i64 ! IO {
    println(R { k: 5 }.go(|x| x + 1, 1))
    println(nested(|x| x * 3))
    println(forward(|x| x * 3))
    println(generic(4, |x| x + 2))
    println(named(8))
    println(step(8))
    println(generic[i64](4, |x| x + 2))
    0
}
",
        "7\n18\n18\n6\n8\n1\n6\n",
    );
}

/// The effects of a callback still reach the function that passes it.
#[test]
fn a_hidden_function_keeps_its_effects() {
    let source = |body: &str| {
        format!(
            "fn noisy() -> i64 ! IO {{
    println(1)
    1
}}

fn call[!E](noisy: fn() -> i64 ! E) -> i64 ! E {{
    noisy()
}}

fn quiet() -> i64 {{
    {body}
}}

fn main() -> i64 {{
    quiet()
}}
"
        )
    };
    passes_check(&source("call(|| 0)"));
    for body in ["call(noisy)", "noisy()"] {
        let errors = check_errors(&source(body));
        assert!(errors.contains("[E0316] quiet"), "{errors}");
    }
}

/// A local that isn't a function can't stand in for one that has its name.
#[test]
fn a_local_value_is_not_a_function_with_its_name() {
    let source = |body: &str| {
        format!(
            "fn step(n: i64) -> i64 {{
    n
}}

fn apply(g: fn(i64) -> i64) -> i64 {{
    g(1)
}}

fn wrong(step: i64) -> i64 {{
    {body}
}}

fn main() -> i64 {{
    wrong(1)
}}
"
        )
    };
    passes_check(&source("step"));
    for body in ["step(3)", "apply(step)"] {
        let errors = check_errors(&source(body));
        assert!(errors.contains("[E0325] wrong"), "{errors}");
        assert!(!errors.contains('\u{e000}'), "{errors}");
    }
    let errors = check_errors(
        "const n: u64 = 64

fn pool_of(n: u64) -> i64 {
    pool p = StackPool::fixed(n)
    0
}

fn main() -> i64 {
    pool_of(8)
}
",
    );
    assert!(errors.contains("capacity"), "{errors}");
}

/// Messages show the names in the source.
#[test]
fn messages_show_hidden_names_as_written() {
    let source = "struct T {
    n: i64,
}

fn step() -> i64 {
    1
}

fn first[T](t: T, step: fn(T) -> T) -> i64 {
    step(t)
}

fn main() -> i64 {
    first(T { n: 1 }, |x| x)
}
";
    let dir = scratch(source);
    let mut seen = String::new();
    for args in [
        &["check", "main.tr"][..],
        &["check", "--json", "main.tr"],
        &["verify", "--json", "main.tr"],
        &["build", "--bin", "-o", "app", "main.tr"],
        &["query", "surface", "--json", "main.tr"],
        &["spec", "lock", "main.tr"],
    ] {
        let out = trout(&dir, args);
        seen += &String::from_utf8_lossy(&out.stdout);
        seen += &String::from_utf8_lossy(&out.stderr);
    }
    assert!(seen.contains("`T`"), "{seen}");
    assert!(!seen.contains('\u{e000}'), "{seen}");
}

/// #425: a clause that means nothing where it stands is an error.
#[test]
fn a_contract_clause_must_fit_its_place() {
    for (source, hint) in [
        (
            "fn f(n: i64) -> i64\n  inv n > 0\n{\n    n\n}\n",
            "main.tr:2:3",
        ),
        (
            "spec S {\n    fn f(self) -> i64\n      inv ret > 0\n}\n",
            "main.tr:3:7",
        ),
        (
            "fn f(n: i64) {\n    while n < 0\n      req n > 0\n    {}\n}\n",
            "main.tr:3:7",
        ),
        (
            "fn f(n: i64) {\n    for i in 0..n\n      ens i > 0\n    {}\n}\n",
            "main.tr:3:7",
        ),
    ] {
        let errors = check_errors(source);
        assert!(errors.contains(hint), "{source}: {errors}");
        assert!(errors.contains("`req`"), "{source}: {errors}");
        assert!(errors.contains("`inv`"), "{source}: {errors}");
    }
}

/// A contract says something only about the function or type that declares it.
#[test]
fn a_hidden_contract_proves_nothing() {
    let dir = scratch(
        "struct T {
    n: i64,
}

impl T {
    fn make() -> i64
      ens ret == 1
    {
        1
    }
}

spec Maker {
    fn make() -> i64
}

fn one(n: i64) -> i64
  ens ret == 1
{
    1
}

fn callback(one: fn(i64) -> i64) -> i64
  ens ret == 1
{
    one(0)
}

fn closure(n: i64) -> i64
  ens ret == 1
{
    let one = |x| x + n
    one(0)
}

fn parameter[T: Maker](t: T) -> i64
  ens ret == 1
{
    T::make()
}

fn visible() -> i64
  ens ret == 2
{
    one(0) + T::make()
}

fn main() -> i64 {
    0
}
",
    );
    let out = trout(&dir, &["verify", "main.tr"]);
    let text = String::from_utf8(out.stdout).unwrap();
    for name in ["callback", "closure", "parameter"] {
        assert!(text.contains(&format!("{name} -> unknown")), "{text}");
    }
    for name in ["one", "visible"] {
        assert!(text.contains(&format!("{name} -> proven")), "{text}");
    }
}
