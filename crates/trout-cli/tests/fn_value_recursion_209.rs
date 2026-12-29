//! #209: recursion that forwards a function-typed parameter must compile and run, and a
//! function value re-wrapped at every level must get a diagnostic. Every CLI run here is
//! bounded by a kill timer, because the original bug hung the compiler.
use std::{
    fs,
    io::Read,
    path::PathBuf,
    process::{Command, Stdio},
    thread,
    time::{Duration, Instant},
};
use trout_llvm::NativeScratch;

const TIMEOUT_SECS: u64 = 60;

/// Runs the CLI with a private cache and kills it after `secs`. `None` means it was killed.
/// On Unix the CLI leads its own process group and the kill reaches the whole group, so a
/// program `trout run` started cannot outlive it holding the output pipes open.
fn trout_with_timeout(args: &[&str], secs: u64) -> (Option<i32>, String, String) {
    let cache = NativeScratch::create().unwrap();
    let mut command = Command::new(env!("CARGO_BIN_EXE_trout"));
    command
        .args(args)
        .env("TROUT_CACHE_DIR", &*cache)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    #[cfg(unix)]
    std::os::unix::process::CommandExt::process_group(&mut command, 0);
    let mut child = command.spawn().expect("spawn trout");
    let drain = |mut pipe: Box<dyn Read + Send>| {
        thread::spawn(move || {
            let mut buf = Vec::new();
            let _ = pipe.read_to_end(&mut buf);
            String::from_utf8_lossy(&buf).into_owned()
        })
    };
    let stdout = drain(Box::new(child.stdout.take().unwrap()));
    let stderr = drain(Box::new(child.stderr.take().unwrap()));
    let deadline = Instant::now() + Duration::from_secs(secs);
    loop {
        if let Some(status) = child.try_wait().expect("wait for trout") {
            let code = Some(status.code().unwrap_or(-1));
            return (code, stdout.join().unwrap(), stderr.join().unwrap());
        }
        if Instant::now() >= deadline {
            #[cfg(unix)]
            let _ = Command::new("kill")
                .args(["-KILL", &format!("-{}", child.id())])
                .status();
            let _ = child.kill();
            let _ = child.wait();
            // A descendant outside the group could still hold the pipes: leave the readers
            // detached rather than wait on them.
            return (None, String::new(), String::new());
        }
        thread::sleep(Duration::from_millis(50));
    }
}

fn write_source(dir: &NativeScratch, name: &str, source: &str) -> PathBuf {
    let path = dir.join(name);
    fs::write(&path, source).unwrap();
    path
}

/// Runs `source` with `trout run` on Cranelift and on LLVM release and checks its stdout.
fn assert_runs_on_both_backends(source: &str, expected: &str) {
    let dir = NativeScratch::create().unwrap();
    let file = write_source(&dir, "main.tr", source);
    let file = file.to_str().unwrap();
    for flags in [
        &["--backend", "cranelift"][..],
        &["--backend", "llvm", "--release"][..],
    ] {
        let mut args = vec!["run"];
        args.extend_from_slice(flags);
        args.push(file);
        let (code, stdout, stderr) = trout_with_timeout(&args, TIMEOUT_SECS);
        assert!(
            code.is_some(),
            "trout {args:?} timed out\nstderr:\n{stderr}"
        );
        assert_eq!(code, Some(0), "trout {args:?} failed\nstderr:\n{stderr}");
        assert_eq!(stdout.trim(), expected, "trout {args:?} stdout");
    }
}

/// Checks that lowering `source` fails within the timeout with a diagnostic, not a crash.
fn assert_lowering_diagnostic(source: &str) -> String {
    let dir = NativeScratch::create().unwrap();
    let file = write_source(&dir, "main.tr", source);
    let (code, _stdout, stderr) =
        trout_with_timeout(&["run", file.to_str().unwrap()], TIMEOUT_SECS);
    assert!(code.is_some(), "trout run timed out\nstderr:\n{stderr}");
    assert_ne!(code, Some(0), "expected a diagnostic\nstderr:\n{stderr}");
    assert!(
        !stderr.contains("stack overflow"),
        "expected a diagnostic, not a stack overflow\nstderr:\n{stderr}"
    );
    stderr
}

/// Also run on Wasm by `wasm_run_test.rs`, which CI's Wasm job runs.
const FORWARDED_FN_REF: &str = r#"fn double(x: i64) -> i64 {
    x * 2
}

fn count(n: i64, f: fn(i64) -> i64) -> i64 {
    if n <= 0 {
        return 0
    }
    f(n) + count(n - 1, f)
}

fn main() ! IO {
    println(count(10, double))
}
"#;

#[test]
fn forwarded_fn_ref_recursion_runs() {
    assert_runs_on_both_backends(FORWARDED_FN_REF, "110");
}

#[test]
fn forwarded_capturing_closure_recursion_runs() {
    assert_runs_on_both_backends(
        r#"fn count(n: i64, f: fn(i64) -> i64) -> i64 {
    if n <= 0 {
        return 0
    }
    f(n) + count(n - 1, f)
}

fn main() ! IO {
    let k: i64 = 2
    println(count(10, |x| x * k))
}
"#,
        "110",
    );
}

#[test]
fn mutual_recursion_forwarding_runs() {
    // a(10) + b(9) + ... + b(1) sums f(n) for n = 10..1: 2 * 55 = 110.
    assert_runs_on_both_backends(
        r#"fn double(x: i64) -> i64 {
    x * 2
}

fn a(n: i64, f: fn(i64) -> i64) -> i64 {
    if n <= 0 {
        return 0
    }
    f(n) + b(n - 1, f)
}

fn b(n: i64, f: fn(i64) -> i64) -> i64 {
    if n <= 0 {
        return 0
    }
    f(n) + a(n - 1, f)
}

fn main() ! IO {
    println(a(10, double))
}
"#,
        "110",
    );
}

#[test]
fn repeated_nonrecursive_calls_still_work() {
    assert_runs_on_both_backends(
        r#"fn double(x: i64) -> i64 {
    x * 2
}

fn apply(n: i64, f: fn(i64) -> i64) -> i64 {
    f(n)
}

fn main() ! IO {
    println(apply(3, double) + apply(4, double))
}
"#,
        "14",
    );
}

#[test]
fn rewrapped_recursion_gives_diagnostic() {
    let stderr = assert_lowering_diagnostic(
        r#"fn double(x: i64) -> i64 {
    x * 2
}

fn count(n: i64, f: fn(i64) -> i64) -> i64 {
    if n <= 0 {
        return 0
    }
    f(n) + count(n - 1, |x| f(x))
}

fn main() ! IO {
    println(count(10, double))
}
"#,
    );
    assert!(
        stderr.contains("`count`") && stderr.contains("`f`"),
        "diagnostic must name `count` and `f`\nstderr:\n{stderr}"
    );
}

#[test]
fn rewrap_next_to_forwarded_names_growing_param() {
    let stderr = assert_lowering_diagnostic(
        r#"fn double(x: i64) -> i64 {
    x * 2
}

fn walk(n: i64, f: fn(i64) -> i64, g: fn(i64) -> i64) -> i64 {
    if n <= 0 {
        return 0
    }
    f(n) + g(n) + walk(n - 1, f, |x| g(x))
}

fn main() ! IO {
    println(walk(10, double, double))
}
"#,
    );
    assert!(
        stderr.contains("`walk`") && stderr.contains("parameter `g`"),
        "diagnostic must name `walk` and `g`\nstderr:\n{stderr}"
    );
    assert!(
        !stderr.contains("parameter `f`"),
        "diagnostic must not blame the forwarded `f`\nstderr:\n{stderr}"
    );
}

#[test]
fn recursive_async_callback_forwarding_runs() {
    let dir = NativeScratch::create().unwrap();
    let file = write_source(
        &dir,
        "async_rec.tr",
        r#"use std::clock

fn later_add(x: i64, ms: i64) -> i64 ! Async, Clock {
    let dur = match clock::duration_ms(ms) {
        Some(d) => d,
        None => return x,
    }
    let _ = clock::sleep(dur).await
    x + ms
}

fn count[!E](n: i64, f: fn(i64) -> i64 ! E) -> i64 ! E {
    if n <= 0 {
        return 0
    }
    f(n) + count(n - 1, f)
}

@sim_test
fn recursive_async_callback() ! Async, Clock {
    assert_eq(count[!Async](10, |v| later_add(v, v).await), 110)
}
"#,
    );
    let (code, stdout, stderr) =
        trout_with_timeout(&["test", file.to_str().unwrap()], TIMEOUT_SECS);
    assert!(code.is_some(), "trout test timed out\nstderr:\n{stderr}");
    assert_eq!(code, Some(0), "stdout:\n{stdout}\nstderr:\n{stderr}");
    // The test body asserts `count` returns 110.
    assert!(
        stdout.contains("test recursive_async_callback ... ok") && stdout.contains("1 passed"),
        "stdout:\n{stdout}"
    );
}

#[test]
fn recursive_async_callback_in_scope_gives_diagnostic() {
    // A suspending call inside an `async scope` task is inlined, not specialized.
    let dir = NativeScratch::create().unwrap();
    let file = write_source(
        &dir,
        "async_scope_rec.tr",
        r#"use std::clock

fn later_add(x: i64, ms: i64) -> i64 ! Async, Clock {
    let dur = match clock::duration_ms(ms) {
        Some(d) => d,
        None => return x,
    }
    let _ = clock::sleep(dur).await
    x + ms
}

fn count[!E](n: i64, f: fn(i64) -> i64 ! E) -> i64 ! E {
    if n <= 0 {
        return 0
    }
    f(n) + count(n - 1, f)
}

@sim_test
fn scoped() ! Async, Clock {
    let mut tasks = TaskPool::fixed(2)
    let joined = async scope(mut tasks) |s| {
        let a = s.spawn(count[!Async](10, |v| later_add(v, v).await))
        let b = s.spawn(count[!Async](3, |v| later_add(v, v).await))
        s.try_join(a, b).await
    }
    assert(match joined {
        Ok((x, y)) => x == 110 && y == 12,
        Err(_) => false,
    })
}
"#,
    );
    let (code, stdout, stderr) =
        trout_with_timeout(&["test", file.to_str().unwrap()], TIMEOUT_SECS);
    assert!(code.is_some(), "trout test timed out\nstderr:\n{stderr}");
    assert_ne!(code, Some(0), "expected a diagnostic\nstdout:\n{stdout}");
    assert!(
        stderr.contains("recursive function `count`") && !stderr.contains("stack overflow"),
        "stderr:\n{stderr}"
    );
}

#[test]
fn rebuilt_pool_capturing_closure_gives_diagnostic() {
    // Each level builds a new closure over its own pool, so no instance repeats.
    let stderr = assert_lowering_diagnostic(
        r#"fn number(mut p: @stack) -> i64 ! Alloc(p) {
    match p.try_alloc_slice[i64](1, 1) { Ok(_) => 1, Err(_) => 0 }
}

fn count(n: i64, f: fn(i64) -> i64) -> i64 {
    if n <= 0 {
        return 0
    }
    pool p = StackPool::fixed(1024)
    f(n) + count(n - 1, |x| x * 2 + number(mut p) - 1)
}

fn main() ! IO {
    println(count(10, |x| x * 2))
}
"#,
    );
    assert!(
        stderr.contains("recursive function `count`") && stderr.contains("parameter `f`"),
        "diagnostic must name `count` and `f`\nstderr:\n{stderr}"
    );
}

#[test]
fn many_distinct_closures_to_nonrecursive_fn_compile() {
    // More distinct callbacks than the recursion cap, none of them from recursion.
    let mut source = String::from(
        "fn apply(x: i64, f: fn(i64) -> i64) -> i64 {\n    f(x)\n}\n\nfn main() ! IO {\n    let t0: i64 = 0\n",
    );
    let mut expected = 0i64;
    for i in 0..70i64 {
        source.push_str(&format!(
            "    let t{} = t{i} + apply({i}, |x| x + {i})\n",
            i + 1
        ));
        expected += i + i;
    }
    source.push_str("    println(t70)\n}\n");
    assert_runs_on_both_backends(&source, &expected.to_string());
}

#[test]
fn mutual_recursion_rebuilding_pool_closures_gives_diagnostic() {
    let stderr = assert_lowering_diagnostic(
        r#"fn number(mut p: @stack) -> i64 ! Alloc(p) {
    match p.try_alloc_slice[i64](1, 1) { Ok(_) => 1, Err(_) => 0 }
}

fn a(n: i64, f: fn(i64) -> i64) -> i64 {
    if n <= 0 {
        return 0
    }
    pool p = StackPool::fixed(1024)
    f(n) + b(n - 1, |x| x * 2 + number(mut p) - 1)
}

fn b(n: i64, f: fn(i64) -> i64) -> i64 {
    if n <= 0 {
        return 0
    }
    pool q = StackPool::fixed(1024)
    f(n) + a(n - 1, |x| x * 2 + number(mut q) - 1)
}

fn main() ! IO {
    println(a(10, |x| x * 2))
}
"#,
    );
    assert!(
        stderr.contains("recursive function `a`") || stderr.contains("recursive function `b`"),
        "diagnostic must name `a` or `b`\nstderr:\n{stderr}"
    );
    assert!(stderr.contains("parameter `f`"), "stderr:\n{stderr}");
}
