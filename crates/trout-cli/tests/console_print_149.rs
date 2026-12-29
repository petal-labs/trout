//! Console printing and trap output go straight to `write(2)` (#149).
use std::fs;
use std::path::PathBuf;
use std::process::Command;
#[cfg(unix)]
use std::process::Stdio;

fn temp(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("trout_console_149_{name}_{}", std::process::id()));
    fs::create_dir_all(&dir).unwrap();
    dir
}

const EDGES: &str = r#"pub fn main() -> i64 ! IO {
    println(0)
    println(-1)
    println(i64::MIN)
    println(i64::MAX)
    println(1234567890)
    println("text")
    println("")
    0
}
"#;

const EDGES_OUT: &str = "0\n-1\n-9223372036854775808\n9223372036854775807\n1234567890\ntext\n\n";

#[test]
fn print_i64_edges() {
    let dir = temp("edges");
    let src = dir.join("edges.tr");
    fs::write(&src, EDGES).unwrap();
    for release in [false, true] {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_trout"));
        cmd.env("TROUT_CACHE_DIR", dir.join("cache")).arg("run");
        if release {
            cmd.arg("--release");
        }
        let out = cmd.arg(&src).output().unwrap();
        assert!(
            out.status.success(),
            "release={release}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert_eq!(
            String::from_utf8_lossy(&out.stdout),
            EDGES_OUT,
            "release={release}"
        );
    }
    fs::remove_dir_all(&dir).ok();
}

#[test]
fn assertion_trap_text_and_exit_code() {
    let dir = temp("trap");
    let src = dir.join("trap.tr");
    fs::write(
        &src,
        "pub fn main() -> i64 ! IO {\n    println(7)\n    assert(1 == 2)\n    0\n}\n",
    )
    .unwrap();
    let exe = dir.join("trap");
    let build = Command::new(env!("CARGO_BIN_EXE_trout"))
        .env("TROUT_CACHE_DIR", dir.join("cache"))
        .args(["build", "--bin", "-o"])
        .arg(&exe)
        .arg(&src)
        .output()
        .unwrap();
    assert!(
        build.status.success(),
        "{}",
        String::from_utf8_lossy(&build.stderr)
    );
    let out = Command::new(&exe).output().unwrap();
    assert_eq!(String::from_utf8_lossy(&out.stdout), "7\n");
    assert_eq!(
        String::from_utf8_lossy(&out.stderr),
        "trout trap (100): assertion failed\n"
    );
    assert_eq!(out.status.code(), Some(100));
    fs::remove_dir_all(&dir).ok();
}

#[cfg(unix)]
#[test]
fn closed_pipe_exits_quietly() {
    use std::io::{BufRead, BufReader};
    use std::os::unix::process::ExitStatusExt;
    let dir = temp("pipe");
    let src = dir.join("pipe.tr");
    fs::write(
        &src,
        "pub fn main() -> i64 ! IO {\n    let mut i: i64 = 0\n    while i < 100000 {\n        println(i)\n        i += 1\n    }\n    0\n}\n",
    )
    .unwrap();
    let exe = dir.join("pipe");
    let build = Command::new(env!("CARGO_BIN_EXE_trout"))
        .env("TROUT_CACHE_DIR", dir.join("cache"))
        .args(["build", "--bin", "-o"])
        .arg(&exe)
        .arg(&src)
        .output()
        .unwrap();
    assert!(
        build.status.success(),
        "{}",
        String::from_utf8_lossy(&build.stderr)
    );
    let mut child = Command::new(&exe)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut reader = BufReader::new(child.stdout.take().unwrap());
    let mut first = String::new();
    reader.read_line(&mut first).unwrap();
    assert_eq!(first, "0\n");
    drop(reader);
    let out = child.wait_with_output().unwrap();
    assert_eq!(out.status.signal(), None, "must not die from SIGPIPE");
    assert_eq!(out.status.code(), Some(1));
    assert_eq!(out.stderr, b"");
    fs::remove_dir_all(&dir).ok();
}

/// Build `source`, run it with stdout piped, read one line, close the pipe, and
/// return the exit code (None when killed by a signal) and stderr.
#[cfg(unix)]
fn run_closing_pipe(name: &str, source: &str) -> (Option<i32>, Option<i32>, Vec<u8>) {
    use std::io::{BufRead, BufReader};
    use std::os::unix::process::ExitStatusExt;
    let dir = temp(name);
    let src = dir.join(format!("{name}.tr"));
    fs::write(&src, source).unwrap();
    let exe = dir.join(name);
    let build = Command::new(env!("CARGO_BIN_EXE_trout"))
        .env("TROUT_CACHE_DIR", dir.join("cache"))
        .args(["build", "--bin", "-o"])
        .arg(&exe)
        .arg(&src)
        .output()
        .unwrap();
    assert!(
        build.status.success(),
        "{}",
        String::from_utf8_lossy(&build.stderr)
    );
    let mut child = Command::new(&exe)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut reader = BufReader::new(child.stdout.take().unwrap());
    let mut first = String::new();
    reader.read_line(&mut first).unwrap();
    assert_eq!(first, "first\n");
    drop(reader);
    let out = child.wait_with_output().unwrap();
    fs::remove_dir_all(&dir).ok();
    (out.status.code(), out.status.signal(), out.stderr)
}

#[cfg(unix)]
#[test]
fn console_print_then_std_io_write_to_closed_pipe() {
    let (code, signal, stderr) = run_closing_pipe(
        "print_then_io",
        r#"use std::io
pub fn main() -> i64 ! IO {
    println("first")
    let mut i: i64 = 0
    while i < 100000 {
        if io::stdout_text("line\n") < 0 { return 7 }
        i += 1
    }
    0
}
"#,
    );
    assert_eq!(signal, None, "must not die from SIGPIPE");
    assert_eq!(code, Some(7), "std write must report the closed pipe");
    assert_eq!(stderr, b"");
}

#[cfg(unix)]
#[test]
fn std_io_write_then_console_print_to_closed_pipe() {
    let (code, signal, stderr) = run_closing_pipe(
        "io_then_print",
        r#"use std::io
pub fn main() -> i64 ! IO {
    if io::stdout_text("first\n") < 0 { return 7 }
    let mut i: i64 = 0
    while i < 100000 {
        println("line")
        i += 1
    }
    0
}
"#,
    );
    assert_eq!(signal, None, "must not die from SIGPIPE");
    assert_eq!(code, Some(1));
    assert_eq!(stderr, b"");
}
