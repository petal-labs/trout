//! State that HTTP handlers and tasks share, and the callbacks with `mut` parameters that it
//! is built on (#367).

use std::{
    fs,
    io::{BufRead, BufReader, Read, Write},
    net::{TcpListener, TcpStream},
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

fn prints(source: &str, expected: &[&str]) {
    let dir = scratch(source);
    for backend in ["cranelift", "llvm"] {
        let out = Command::new(build(&dir, backend)).output().unwrap();
        assert!(out.status.success(), "{backend}: {out:?}");
        let text = String::from_utf8(out.stdout).unwrap();
        assert_eq!(text.lines().collect::<Vec<_>>(), expected, "{backend}");
    }
}

/// `trout check` reports exactly these errors, by code, line and part of the message.
fn rejects(source: &str, expected: &[(&str, usize, &str)]) {
    let dir = scratch(source);
    let out = trout(&dir, &["check", "main.tr"]);
    let errors = String::from_utf8(out.stderr).unwrap();
    assert!(!out.status.success(), "{errors}");
    assert_eq!(
        errors.matches("error [").count(),
        expected.len(),
        "{errors}"
    );
    for (code, line, part) in expected {
        let found = errors.split("error ").any(|e| {
            e.starts_with(&format!("[{code}]"))
                && e.contains(part)
                && e.contains(&format!("main.tr:{line}:"))
        });
        assert!(found, "{code} at line {line}, {part}: {errors}");
    }
}

/// Each request counts itself, waits, and answers with its own number and the count after.
const SERVER: &str = r#"use std::channel

use std::clock

use std::fmt

use std::http

use std::net

use std::state

struct App {
    count: state::State[i64],
}

impl http::Handler for App {
    pub fn handle(self, mut p: @stack, request_msg: http::Request) -> Result[http::Response, http::HttpError] @p ! Alloc(p), Async, Clock {
        let before = self.count.with(|mut n| {
            n += 1
            n
        })
        let _ = clock::sleep_ms(300).await
        match fmt::format_i64(mut p, before * 10 + self.count.get()) {
            Ok(text) => http::response_text(mut p, http::status_ok(), text),
            Err(_) => Err(http::HttpPoolFull),
        }
    }
}

pub fn main() -> i64 ! Async, Net, Clock, Mem, IO {
    pool p = StackPool::fixed(4096)
    let app = match state::new(mut p, 0) {
        Ok(s) => App { count: s },
        Err(_) => return 1,
    }
    let stop = match channel::bounded[bool](mut p, 1) {
        Ok(c) => c,
        Err(_) => return 1,
    }
    let listener = match net::listen(mut p, "ADDRESS") {
        Ok(l) => l,
        Err(_) => return 1,
    }
    println("ready")
    match http::default_server().SERVE.await {
        Ok(_) => 0,
        Err(_) => 1,
    }
}
"#;

fn serve(call: &str, backend: &str, together: bool) -> Vec<String> {
    let address = TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap();
    let dir = scratch(
        &SERVER
            .replace("SERVE", call)
            .replace("ADDRESS", &address.to_string()),
    );
    let mut server = Command::new(build(&dir, backend))
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut ready = String::new();
    BufReader::new(server.stdout.take().unwrap())
        .read_line(&mut ready)
        .unwrap();
    let ask = || {
        let mut stream = TcpStream::connect(address).unwrap();
        stream
            .write_all(b"GET / HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n")
            .unwrap();
        stream
    };
    let answer = |mut stream: TcpStream| {
        let mut reply = String::new();
        stream.read_to_string(&mut reply).unwrap();
        reply.rsplit("\r\n").next().unwrap().to_owned()
    };
    let mut answers = if together {
        let both = [ask(), ask()];
        both.map(answer).to_vec()
    } else {
        vec![answer(ask()), answer(ask())]
    };
    let _ = server.kill();
    let _ = server.wait();
    answers.sort();
    answers
}

#[test]
fn connections_share_state_in_the_serial_server() {
    for backend in ["cranelift", "llvm"] {
        let answers = serve("serve_tcp[App](move listener, stop, app)", backend, false);
        assert_eq!(answers, ["11", "22"], "{backend}");
    }
}

/// Both requests wait at the same time, so each sees the other's change afterwards.
#[test]
fn connections_share_state_while_they_wait() {
    let call =
        "serve_tcp_concurrent[App](move listener, stop, http::default_concurrent_config(), app)";
    for backend in ["cranelift", "llvm"] {
        let answers = serve(call, backend, true);
        assert_eq!(answers, ["12", "22"], "{backend}");
    }
}

#[test]
fn tasks_in_a_group_share_state() {
    prints(
        r#"use std::clock

use std::state

use std::task

struct Ctx @p {
    total: state::State[i64],
    step: i64,
}

fn add(ctx: Ctx, n: i64) -> Result[i64, i64] ! Async, Clock {
    let before = ctx.total.with(|mut t| {
        t += n * ctx.step
        t
    })
    let _ = clock::sleep_ms(1).await
    Ok(ctx.total.get() - before)
}

fn sum(total: state::State[i64]) -> i64 ! Async, Clock, Mem {
    let mut tp = TaskPool::fixed(8)
    pool frames = StackPool::fixed(65536)
    async scope(mut tp) |s| {
        let mut g = match s.group_with(mut frames, 4, Ctx { total: total, step: 10 }, add) {
            Ok(g) => g,
            Err(_) => return -1,
        }
        for i in 1..5 {
            let _ = g.spawn(i).await
        }
        let mut moved = 0
        for i in 1..5 {
            match g.next().await {
                Ok(Some(n)) => {
                    moved += n
                },
                _ => return -2,
            }
        }
        moved
    }
}

fn main() -> i64 ! Async, Clock, IO, Mem {
    pool p = StackPool::fixed(256)
    match state::new(mut p, 0) {
        Ok(total) => {
            println(sum(total).await)
            println(total.get())
        },
        Err(_) => println("full"),
    }
    0
}
"#,
        &["200", "100"],
    );
}

#[test]
fn a_group_cannot_outlive_its_state() {
    rejects(
        r#"use std::clock

use std::state

use std::task

struct Ctx @p {
    total: state::State[i64],
    step: i64,
}

fn add(ctx: Ctx, n: i64) -> Result[i64, i64] ! Async, Clock {
    let before = ctx.total.with(|mut t| {
        t += n * ctx.step
        t
    })
    let _ = clock::sleep_ms(1).await
    Ok(ctx.total.get() - before)
}

fn sum(total: state::State[i64]) -> i64 ! Async, Clock, Mem {
    let mut tp = TaskPool::fixed(8)
    pool frames = StackPool::fixed(65536)
    async scope(mut tp) |s| {
        let mut g = if true {
            pool inner = StackPool::fixed(64)
            let own = match state::new(mut inner, 1) {
                Ok(t) => t,
                Err(_) => return 0,
            }
            match s.group_with(mut frames, 4, Ctx { total: own, step: 10 }, add) {
                Ok(g) => g,
                Err(_) => return -1,
            }
        } else {
            return 1
        }
        for i in 1..5 {
            let _ = g.spawn(i).await
        }
        let mut moved = 0
        for i in 1..5 {
            match g.next().await {
                Ok(Some(n)) => {
                    moved += n
                },
                _ => return -2,
            }
        }
        moved
    }
}

fn main() -> i64 ! Async, Clock, IO, Mem {
    pool p = StackPool::fixed(256)
    match state::new(mut p, 0) {
        Ok(total) => {
            println(sum(total).await)
            println(total.get())
        },
        Err(_) => println("full"),
    }
    0
}
"#,
        &[("E0323", 31, "the tasks of the group can use it")],
    );
}

#[test]
fn another_thread_cannot_use_a_state() {
    rejects(
        r#"use std::state

use std::thread

fn work(s: state::State[i64]) -> i64 {
    s.get()
}

fn main() -> i64 ! Thread {
    pool p = StackPool::fixed(256)
    match state::new(mut p, 1) {
        Ok(s) => match thread::scope[state::State[i64], state::State[i64]](work, s, work, s) {
            Ok(_) => 0,
            Err(_) => 1,
        },
        Err(_) => 1,
    }
}
"#,
        &[("E0216", 12, "thread inputs and results")],
    );
}

#[test]
fn a_state_keeps_only_what_lives_as_long() {
    rejects(
        r#"use std::state

struct App {
    name: Str,
}

fn leak(s: state::State[App]) ! Mem {
    pool q = StackPool::fixed(64)
    let text = match Str::from_lit(mut q, "gone") {
        Ok(t) => t,
        Err(_) => "",
    }
    s.with(|mut app| {
        app.name = text
    })
}

fn leak_set(s: state::State[App]) ! Mem {
    pool q = StackPool::fixed(64)
    let text = match Str::from_lit(mut q, "gone") {
        Ok(t) => t,
        Err(_) => "",
    }
    s.set(App { name: text })
}

fn make() -> state::State[i64] {
    pool q = StackPool::fixed(64)
    match state::new(mut q, 1) {
        Ok(s) => s,
        Err(_) => make(),
    }
}

fn main() -> i64 ! IO, Mem {
    pool p = StackPool::fixed(256)
    match state::new(mut p, App { name: "x" }) {
        Ok(s) => {
            leak(s)
            leak_set(s)
            println(s.get().name)
        },
        Err(_) => println("no"),
    }
    0
}
"#,
        &[
            ("E0323", 13, "`with` keeps it in `s`"),
            ("E0323", 24, "`set` keeps it in `s`"),
            ("E0323", 29, "it is the value of the block that owns it"),
        ],
    );
}

#[test]
fn a_handler_cannot_keep_part_of_its_request() {
    for source in [
        r#"use std::channel

use std::http

use std::net

use std::state

struct App {
    last: Str,
}

struct Site {
    app: state::State[App],
}

impl http::Handler for Site {
    pub fn handle(self, mut p: @stack, r: http::Request) -> Result[http::Response, http::HttpError] @p ! Alloc(p) {
        self.app.with(|mut app| {
            app.last = r.target
        })
        http::response_text(mut p, http::status_ok(), "ok")
    }
}

fn main() -> i64 ! Async, Net, Clock, Mem {
    pool p = StackPool::fixed(4096)
    let site = match state::new(mut p, App { last: "" }) {
        Ok(s) => Site { app: s },
        Err(_) => return 1,
    }
    let stop = match channel::bounded[bool](mut p, 1) {
        Ok(c) => c,
        Err(_) => return 1,
    }
    let l = match net::listen(mut p, "127.0.0.1:0") {
        Ok(l) => l,
        Err(_) => return 1,
    }
    let srv = http::server(http::default_server_config())
    match srv.serve_tcp[Site](move l, stop, site).await {
        Ok(_) => 0,
        Err(_) => 1,
    }
}
"#,
        r#"use std::channel

use std::http

use std::net

use std::state

struct App {
    last: Str,
}

struct Site {
    app: state::State[App],
}

impl http::Handler for Site {
    pub fn handle(self, mut p: @stack, r: http::Request) -> Result[http::Response, http::HttpError] @p ! Alloc(p) {
        self.app.with(|mut app| {
            app.last = r.target
        })
        http::response_text(mut p, http::status_ok(), "ok")
    }
}

fn main() -> i64 ! Async, Net, Clock, Mem {
    pool p = StackPool::fixed(4096)
    let site = match state::new(mut p, App { last: "" }) {
        Ok(s) => Site { app: s },
        Err(_) => return 1,
    }
    let stop = match channel::bounded[bool](mut p, 1) {
        Ok(c) => c,
        Err(_) => return 1,
    }
    let l = match net::listen(mut p, "127.0.0.1:0") {
        Ok(l) => l,
        Err(_) => return 1,
    }
    let srv = http::server(http::default_server_config())
    match srv.serve_tcp_concurrent[Site](move l, stop, http::default_concurrent_config(), site).await {
        Ok(_) => 0,
        Err(_) => 1,
    }
}
"#,
    ] {
        let dir = scratch(source);
        let out = trout(&dir, &["check", "main.tr"]);
        let errors = String::from_utf8(out.stderr).unwrap();
        assert!(!out.status.success(), "{errors}");
        assert!(
            errors.contains("[E0323]") && errors.contains("`handle` keeps it"),
            "{errors}"
        );
    }
}

#[test]
fn the_function_that_gets_the_state_cannot_wait() {
    rejects(
        r#"use std::clock

use std::state

fn slow(s: state::State[i64]) -> i64 ! Async, Clock {
    s.with(|mut n| {
        let _ = clock::sleep_ms(1).await
        n
    })
}

fn main() -> i64 {
    0
}
"#,
        &[("E0313", 6, "sync-bounded")],
    );
}

#[test]
fn using_a_state_inside_itself_traps() {
    let dir = scratch(
        r#"use std::state

fn main() -> i64 ! IO {
    pool p = StackPool::fixed(256)
    match state::new(mut p, 1) {
        Ok(s) => {
            println(s.with[i64](|mut n| {
                if n == 1 {
                    n = 5
                    return 40
                }
                n
            }))
            println(s.get())
            s.with(|mut n| s.with(|mut m| {
                m += 1
            }))
        },
        Err(_) => println("no"),
    }
    0
}
"#,
    );
    for backend in ["cranelift", "llvm"] {
        let out = Command::new(build(&dir, backend)).output().unwrap();
        assert_eq!(out.status.code(), Some(100), "{backend}: {out:?}");
        assert_eq!(
            String::from_utf8_lossy(&out.stdout).replace('\r', ""),
            "40\n5\n"
        );
    }
}

#[test]
fn callbacks_change_the_variable_they_get() {
    prints(
        r#"struct App {
    n: i64,
    name: Str,
}

impl App {
    fn add(mut self, by: i64) -> i64 {
        self.n += by
        self.n
    }
}

struct Cell[T] {
    v: T,
}

impl[T] Cell[T] {
    fn with[R, !E: Sync](mut self, f: fn(mut T) -> R ! E) -> R ! E {
        let mut v = self.v
        let r = f(mut v)
        self.v = v
        r
    }
}

fn bump(mut n: i64) -> i64 {
    n += 10
    n
}

fn twice(mut n: i64, f: fn(mut i64, i64)) {
    f(mut n, 1)
    f(mut n, 2)
}

fn main() -> i64 ! IO {
    let mut c = Cell { v: App { n: 1, name: "a" } }
    println(c.with(|mut app| app.add(4)))
    println(c.with(|mut app| {
        app.n *= 2
        app.name = "b"
        app.name
    }))
    c.with(|mut app| {
        app.n += 1
    })
    println(c.v.n)
    println(c.v.name)
    let mut d = Cell { v: 5 }
    println(d.with(bump))
    println(d.with(|mut x| {
        x += 1
        x
    }))
    println(d.v)
    let mut k = 3
    let seen = 7
    twice(mut k, |mut n, i| {
        n += i * seen
    })
    println(k)
    let g = |mut x| {
        x += 1
    }
    g(mut k)
    println(k)
    0
}
"#,
        &["5", "b", "11", "b", "15", "16", "16", "24", "25"],
    );
}

#[test]
fn a_result_type_is_inferred_from_the_callback() {
    prints(
        r#"struct Box2[T] {
    v: T,
}

impl[T] Box2[T] {
    fn with[R, !E: Sync](self, f: fn(T) -> R ! E) -> R ! E {
        f(self.v)
    }
}

fn outer[R, !E: Sync](n: i64, f: fn(i64) -> R ! E) -> R ! E {
    f(n)
}

fn main() -> i64 ! IO {
    let b = Box2 { v: 20 }
    let k = 3
    println(b.with(|x| x + k))
    println(outer(4, |x| x + k))
    println(b.with(|x| "abc"))
    b.with(|x| println(x))
    println(b.with(|x| {
        let y = x * 2
        if y > 3 {
            y
        } else {
            0
        }
    }))
    0
}
"#,
        &["23", "7", "abc", "20", "40"],
    );
}

#[test]
fn return_and_try_leave_only_the_closure() {
    prints(
        r#"fn plain[R](f: fn(i64) -> R) -> (R, i64) {
    let r = f(1)
    (r, 100)
}

fn half(n: i64) -> Result[i64, Str] {
    if n % 2 == 0 {
        Ok(n / 2)
    } else {
        Err("odd")
    }
}

fn outer() -> i64 ! IO {
    for i in 0..3 {
        let (a, b) = plain[i64](|x| {
            if x + i > 2 {
                return 50
            }
            let (c, _) = plain[i64](|y| {
                return y * 7
            })
            c
        })
        println(a + b)
    }
    let (r, n) = plain[Result[i64, Str]](|x| {
        let h = half(x)?
        Ok(h)
    })
    match r {
        Ok(v) => v,
        Err(e) => e.len + n,
    }
}

fn main() -> i64 ! IO {
    println(outer())
    0
}
"#,
        &["107", "107", "150", "103"],
    );
}

#[test]
fn a_callback_has_the_declared_modes_and_types() {
    rejects(
        r#"fn twice(mut n: i64, f: fn(mut i64) -> i64) -> i64 {
    f(mut n)
}

fn plain(f: fn(i64) -> i64) -> i64 {
    f(1)
}

fn inc(n: i64) -> i64 {
    n + 1
}

fn inc_mut(mut n: i64) -> i64 {
    n += 1
    n
}

fn a() -> i64 {
    let mut n = 1
    twice(mut n, |x| x)
}

fn b() -> i64 {
    plain(|mut x| x)
}

fn c() -> i64 {
    let mut n = 1
    twice(mut n, inc)
}

fn d() -> i64 {
    plain(inc_mut)
}

fn e() -> i64 {
    let mut n = 1
    twice(mut n, |mut x| {
        n += 1
        x
    })
}

fn g() -> i64 {
    let mut n = 1
    let h = |mut x| {
        n += 1
        x += 1
        n
    }
    h(mut n)
}

fn arity() -> i64 {
    plain(|x, y| x)
}

fn main() -> i64 {
    a() + b() + c() + d() + e() + g() + arity()
}
"#,
        &[
            ("E0324", 20, "has to be `mut`"),
            ("E0324", 24, "can't be `mut`"),
            ("E0324", 29, "has to be `mut`"),
            ("E0324", 33, "can't be `mut`"),
            ("E0324", 55, "takes a function with 1 parameters"),
            ("E0325", 38, "cannot capture"),
            ("E0325", 51, "cannot capture"),
        ],
    );
    rejects(
        r#"struct S {
    v: i64,
}

struct U {
    v: i64,
}

impl S {
    fn m(self) -> i64 ! IO {
        println(1)
        1
    }
}

impl U {
    fn m(self) -> i64 {
        2
    }
}

fn apply(s: S, f: fn(U) -> i64) -> i64 {
    f(s)
}

fn quiet(s: S) -> i64 {
    apply(s, |x| x.m())
}

fn main() -> i64 {
    quiet(S { v: 1 })
}
"#,
        &[("E0324", 23, "expected `U`, found `S`")],
    );
}

#[test]
fn a_callback_parameter_gets_mut_exactly_when_its_type_says_so() {
    rejects(
        "fn needs(f: fn(mut i64) -> i64) -> i64 {
    let mut n = 1
    f(n)
}

fn refuses(f: fn(i64) -> i64) -> i64 {
    let mut n = 1
    f(mut n)
}

fn main() -> i64 {
    0
}
",
        &[
            ("E0216", 3, "argument 1 of `f` must be passed as `mut`"),
            ("E0216", 8, "argument 1 of `f` isn't `mut`"),
        ],
    );
}

/// A change to a copy of `self` used to be lost without a word.
#[test]
fn a_method_cannot_change_a_read_only_self() {
    rejects(
        r#"struct C {
    n: i64,
}

impl C {
    fn bump(mut self) {
        self.n += 1
    }
}

struct W {
    c: C,
    n: i64,
    xs: Slice[i64],
}

impl W {
    fn a(self) {
        self.c.bump()
    }

    fn b(self) {
        if self.n > 0 {
            self.n = 2
        }
        let mut copy = self.c
        copy.bump()
    }

    fn c(mut self) {
        self.c.bump()
        self.n = 1
    }

    fn d(self) {
        self.xs[0] = 2
    }
}

fn main() -> i64 {
    0
}
"#,
        &[
            ("E0328", 19, "`bump` can't change `self.c`"),
            ("E0328", 24, "can't change `self.n`"),
        ],
    );
    rejects(
        r#"use std::http

struct App {
    n: i64,
}

impl http::Handler for App {
    pub fn handle(mut self, mut p: @stack, r: http::Request) -> Result[http::Response, http::HttpError] @p ! Alloc(p) {
        self.n += 1
        http::response_text(mut p, http::status_ok(), "ok")
    }
}

fn main() -> i64 {
    0
}
"#,
        &[("E0328", 8, "takes `self` in `http::Handler`")],
    );
}
