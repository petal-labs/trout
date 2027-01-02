//! `trout check` reports what a build would reject (#368), and async `dyn` calls work in
//! tasks (#385).

use std::{fs, path::Path, process::Command};
use trout_core::JsonVal;
use trout_llvm::NativeScratch;
use trout_lsp::json_rpc::{json_obj_get, parse_json};

fn trout(dir: &Path, args: &[&str]) -> std::process::Output {
    Command::new(env!("CARGO_BIN_EXE_trout"))
        .current_dir(dir)
        .args(args)
        .output()
        .unwrap()
}

/// `(code, line:col, message)` of every diagnostic.
fn check(source: &str) -> Vec<(String, String, String)> {
    let dir = NativeScratch::create().unwrap();
    fs::write(dir.join("main.tr"), source).unwrap();
    let out = trout(&dir, &["check", "--json", "main.tr"]);
    let text = String::from_utf8_lossy(&out.stdout).into_owned();
    let Ok(JsonVal::Array(found)) = parse_json(&text) else {
        panic!("{out:?}");
    };
    assert_eq!(out.status.success(), found.is_empty());
    let field = |d: &JsonVal, key| match json_obj_get(d, key) {
        Some(JsonVal::Str(s)) => s.clone(),
        _ => String::new(),
    };
    found
        .iter()
        .map(|d| {
            let location = field(d, "location");
            let at = location.rsplit_once("main.tr:").map_or("", |(_, at)| at);
            (field(d, "code"), at.to_string(), field(d, "message"))
        })
        .collect()
}

fn expect(source: &str, expected: &[(&str, &str, &str)]) {
    let found = check(source);
    let found: Vec<_> = found
        .iter()
        .map(|(c, l, m)| (c.as_str(), l.as_str(), m.as_str()))
        .collect();
    assert_eq!(found, expected, "{source}");
}

#[test]
fn struct_fields() {
    expect(
        "struct A {
    x: i64,
    y: i64,
}

fn generic[T](v: T) -> i64 {
    let a = A { x: 1 }
    a.nope
}

fn main() -> i64 {
    let a = A { x: 1, nope: 2, x: 3, y: 4 }
    a.nope
}
",
        &[
            ("E0322", "7:13", "missing field `y` in `A`"),
            ("E0322", "8:5", "struct `A` has no field `nope`"),
            ("E0322", "12:23", "unknown field `nope` in `A`"),
            ("E0322", "12:32", "field `x` is set twice in `A`"),
            ("E0322", "13:5", "struct `A` has no field `nope`"),
        ],
    );
}

#[test]
fn every_function_reports_its_own_error() {
    // Neither `main` nor a test calls these.
    expect(
        "fn size(b: Bytes) -> i64 {
    b.len
}

fn ready() -> bool {
    true
}

struct Box2 {
    n: i64,
}

impl Box2 {
    fn bytes(self) -> i64 {
        let xs: Slice[u8] = [1, 2]
        size(xs)
    }
}

fn tried() -> Result[bool, i64] {
    Ok(ready()?)
}

fn escapes() -> Str {
    pool p = StackPool::fixed(64)
    match Str::from_lit(mut p, \"x\") {
        Ok(s) => s,
        Err(_) => \"\",
    }
}

fn main() -> i64 {
    0
}
",
        &[
            ("E0324", "16:14", "expected `Bytes`, found `Slice[u8]`"),
            (
                "E0325",
                "21:8",
                "`?` operator requires `Result` or `Option` value",
            ),
        ],
    );
}

#[test]
fn pool_lifetimes() {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/pool_lifetimes");
    for entry in fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        let source = fs::read_to_string(&path).unwrap();
        let found = check(&source);
        if path
            .file_stem()
            .unwrap()
            .to_string_lossy()
            .starts_with("ok_")
        {
            assert!(found.is_empty(), "{path:?}: {found:?}");
        } else {
            let (code, at, message) = &found[0];
            assert_eq!(code, "E0323", "{path:?}");
            assert!(!at.is_empty() && message.contains("it belongs to"));
        }
    }
}

#[test]
fn matches_cover_every_value() {
    let program = |arms: &str| {
        format!(
            "enum Color {{
    Red,
    Mix(bool, Option[i64]),
}}

fn f(c: Color) -> i64 {{
    match c {{
{arms}
    }}
}}

fn main() -> i64 {{
    f(Red)
}}
"
        )
    };
    for (arms, missing) in [
        ("Red => 0,", "Mix(_, _)"),
        (
            "Red => 0, Mix(true, _) => 1, Mix(_, None) => 2,",
            "Mix(false, Some(_))",
        ),
        (
            "Red => 0, Mix(_, Some(3)) => 1, Mix(_, None) => 2,",
            "Mix(_, Some(_))",
        ),
    ] {
        let message = format!("`match` doesn't cover `{missing}`");
        expect(&program(arms), &[("E0326", "7:5", message.as_str())]);
    }
    expect(
        &program("Red => 0, Mix(true, _) => 1, Mix(_, Some(n)) => n, Mix(false, None) => 2,"),
        &[],
    );
    expect(&program("Mix(true, _) => 1, other => 2,"), &[]);
    let numbers = "fn main() -> i64 {\n    match 3 {\n        0 => 1,\n    }\n}\n";
    expect(numbers, &[("E0326", "2:5", "`match` doesn't cover `_`")]);
}

const JOBS: &str = "use std::clock

use std::task

spec Job {
    fn run(self, mut log: i64, n: i64) -> Result[i64, i64] ! Async, Clock
}

struct Quick {
    ms: i64,
}

struct Big {
    ms: i64,
    a: (i64, i64, i64, i64),
}

impl Job for Quick {
    fn run(self, mut log: i64, n: i64) -> Result[i64, i64] ! Async, Clock {
        if !clock::sleep_ms(self.ms).await {
            return Err(1)
        }
        log += 1
        Ok(n + self.ms)
    }
}

impl Job for Big {
    fn run(self, mut log: i64, n: i64) -> Result[i64, i64] ! Async, Clock {
        pool p = StackPool::fixed(4096)
        let mut xs = match p.try_alloc_slice[i64](400, 0) {
            Ok(v) => v,
            Err(_) => return Err(2),
        }
        for i in 0..400 {
            xs[i] = i * n
        }
        for i in 0..3 {
            if !clock::sleep_ms(self.ms).await {
                return Err(1)
            }
            log += 10
        }
        let (_, b, _, d) = self.a
        let mut sum = b + d
        for i in 0..400 {
            sum += xs[i]
        }
        Ok(sum)
    }
}

fn call(j: dyn Job, n: i64) -> Result[i64, i64] ! Async, Clock {
    let mut log = 0
    let out = j.run(mut log, n).await?
    Ok(out * 100 + log)
}

fn worker(n: i64) -> Result[i64, i64] ! Async, Clock {
    pool p = StackPool::fixed(256)
    let job: Box[dyn Job] = if n % 2 == 0 {
        p.alloc_box(Quick { ms: n })
    } else {
        p.alloc_box(Big { ms: 2, a: (1, 2, 3, 4) })
    }
    call(job, n).await
}

@sim_test
fn joined() ! Async, Clock {
    let begin = clock::now_ms()
    let mut tasks = TaskPool::fixed(2)
    let r = async scope(mut tasks) |s| {
        let a = s.spawn(worker(2))
        let b = s.spawn(worker(1))
        s.try_join(a, b).await
    }
    assert(match r {
        Ok((a, b)) => a == 401 && b == 7980630,
        Err(_) => false,
    })
    assert_eq(clock::now_ms() - begin, 6)
}

@sim_test
fn grouped() ! Async, Clock, Mem {
    pool frames = StackPool::virtual(4_194_304)
    let mut tasks = TaskPool::fixed(4)
    let begin = clock::now_ms()
    let mut total = 0
    async scope(mut tasks) |s| {
        let mut g = match s.group(mut frames, 4, worker) {
            Ok(v) => v,
            Err(_) => {
                assert(false)
                return
            },
        }
        for i in 1..5 {
            assert(match g.try_spawn(i) {
                Ok(_) => true,
                Err(_) => false,
            })
        }
        for i in 0..4 {
            match g.next().await {
                Ok(Some(n)) => {
                    total += n
                },
                _ => assert(false),
            }
        }
    }
    assert_eq(clock::now_ms() - begin, 6)
    assert_eq(total, 401 + 801 + 7980630 + 23940630)
}

@sim_test
fn cancelled_while_waiting() ! Async, Clock {
    let begin = clock::now_ms()
    let mut tasks = TaskPool::fixed(2)
    let r = async scope(mut tasks) |s| {
        let a = s.spawn(worker(500))
        let b = s.spawn(worker(3))
        s.race(a, b).await
    }
    assert(match r {
        Ok(n) => n == 23940630,
        Err(_) => false,
    })
    assert_eq(clock::now_ms() - begin, 6)
}
";

/// #385, with implementations whose frames differ widely in size.
#[test]
fn async_dyn_calls_wait_in_tasks() {
    let dir = NativeScratch::create().unwrap();
    fs::write(dir.join("main.tr"), JOBS).unwrap();
    for backend in [&["--backend", "cranelift"][..], &["--release"]] {
        let out = trout(&dir, &[&["test", "main.tr"], backend].concat());
        assert!(out.status.success(), "{backend:?}: {out:?}");
        assert!(String::from_utf8_lossy(&out.stdout).contains("3 passed"));
    }
}

/// The handler used to answer at once, without waiting.
#[test]
fn async_dyn_calls_wait_in_the_concurrent_server() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let server = fs::read_to_string(root.join("examples/runnable/concurrent_http_server.tr"));
    let server = server.unwrap().replace("\r\n", "\n");
    let replaced = |s: String, from: &str, to: &str| {
        assert!(s.contains(from), "{from}");
        s.replacen(from, to, 1)
    };
    let source = replaced(
        server,
        "struct GreetingHandler {",
        "spec Endpoint {
    fn reply(self, mut p: @stack) -> Result[http::Response, http::HttpError] @p ! Alloc(p), Async, Clock
}

struct Wait {
    ms: i64,
}

impl Endpoint for Wait {
    fn reply(self, mut p: @stack) -> Result[http::Response, http::HttpError] @p ! Alloc(p), Async, Clock {
        assert(clock::sleep_ms(self.ms).await)
        http::response_text(mut p, http::status_ok(), \"waited\")
    }
}

fn reply(mut p: @stack, e: dyn Endpoint) -> Result[http::Response, http::HttpError] @p ! Alloc(p), Async, Clock {
    e.reply(mut p).await
}

struct GreetingHandler {",
    );
    let source = replaced(
        source,
        "http::HttpError] @p ! Alloc(p) {
        if request_msg.target.eq(\"/health\") {
            return http::response_text(mut p, http::status_ok(), \"ok\")",
        "http::HttpError] @p ! Alloc(p), Async, Clock {
        if request_msg.target.eq(\"/health\") {
            return reply(mut p, Wait { ms: 200 }).await",
    );
    let source = replaced(
        source,
        "    let mut req1 = ",
        "    let begin = clock::now_ms()\n    let mut req1 = ",
    );
    let source = replaced(
        source,
        "    let mut req2 = ",
        "    assert(clock::now_ms() - begin >= 200)\n    let mut req2 = ",
    );
    let dir = NativeScratch::create().unwrap();
    fs::write(dir.join("main.tr"), source).unwrap();
    for backend in [&["--backend", "cranelift"][..], &["--release"]] {
        for command in ["test", "run"] {
            let out = trout(&dir, &[&[command, "main.tr"], backend].concat());
            assert!(out.status.success(), "{command} {backend:?}: {out:?}");
        }
    }
}

#[test]
fn a_task_cannot_hold_an_endless_dyn_chain() {
    let found = check(
        "use std::clock

spec Job {
    fn run(self) -> bool ! Async, Clock
}

struct Again {
    inner: Box[dyn Job],
}

impl Job for Again {
    fn run(self) -> bool ! Async, Clock {
        self.inner.run().await
    }
}

fn task(j: dyn Job) -> Result[bool, i64] ! Async, Clock {
    Ok(j.run().await)
}

fn start(j: Again) -> bool ! Async, Clock {
    let mut tasks = TaskPool::fixed(2)
    let r = async scope(mut tasks) |s| {
        let a = s.spawn(task(j))
        let b = s.spawn(task(j))
        s.try_join(a, b).await
    }
    match r {
        Ok((a, b)) => a && b,
        Err(_) => false,
    }
}
",
    );
    assert_eq!(found.len(), 1, "{found:?}");
    assert!(found[0].2.contains("so its task has no largest size"));
}

#[test]
fn type_aliases_build() {
    let dir = NativeScratch::create().unwrap();
    let source = "type Score = i64

type Pair[T] = (T, Score)

const MAX: Score = 100

fn sum(p: Pair[i64]) -> Score {
    let (a, b) = p
    a + b
}

fn main() -> i64 ! IO {
    println(sum((1, MAX)))
    0
}
";
    fs::write(dir.join("main.tr"), source).unwrap();
    for backend in [&["--backend", "cranelift"][..], &["--release"]] {
        let out = trout(&dir, &[&["run", "main.tr"], backend].concat());
        assert!(out.status.success(), "{out:?}");
        assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "101");
    }
    let found = check("type A = B\n\ntype B = A\n\nfn f(x: A) -> i64 {\n    1\n}\n");
    assert!(found[0].2.contains("names itself"), "{found:?}");
}
