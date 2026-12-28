#![cfg(unix)]

use std::fs;
use std::path::Path;
use std::process::{Command, Stdio};

const DRIVER: &str = r#"import os, pty, subprocess, sys, termios, fcntl, struct, time, select
master, slave = pty.openpty()
fcntl.ioctl(slave, termios.TIOCSWINSZ, struct.pack("HHHH", 30, 100, 0, 0))
before = termios.tcgetattr(slave)
proc = subprocess.Popen([sys.argv[1]], stdin=slave, stdout=slave, stderr=slave)
deadline = time.time() + 20
seen = b""
while b"ready" not in seen:
    if time.time() > deadline:
        proc.kill()
        sys.exit("no ready")
    if select.select([master], [], [], 0.1)[0]:
        seen += os.read(master, 1024)
after = termios.tcgetattr(slave)
assert after[3] & termios.ICANON == 0 and after[3] & termios.ECHO == 0, "not raw"
os.write(master, b"q")
code = proc.wait(timeout=20)
assert code == 0, "exit %d" % code
assert same(termios.tcgetattr(slave), before), "terminal not restored"
"#;

// PENDIN is kernel bookkeeping set when modes change without a flush.
const SAME: &str = "
def same(a, b):
    mask = getattr(termios, 'PENDIN', 0)
    a, b = list(a), list(b)
    a[3] &= ~mask
    b[3] &= ~mask
    return a == b
";

const TRAP: &str = r#"use std::tty

pub fn main() -> i64 ! IO {
    pool p = StackPool::fixed(64)
    let _raw = match tty::enter_raw(mut p) {
        Ok(r) => r,
        Err(_) => return 1,
    }
    let zero = 0
    assert(zero == 1)
    0
}
"#;

const TRAP_DRIVER: &str = r#"import pty, subprocess, sys, termios
master, slave = pty.openpty()
before = termios.tcgetattr(slave)
code = subprocess.run([sys.argv[1]], stdin=slave, stdout=slave, stderr=slave, timeout=20).returncode
assert code != 0, "expected a trap"
assert same(termios.tcgetattr(slave), before), "terminal not restored after trap"
"#;

fn build(dir: &Path, src: &str, out: &str, flag: &str) {
    fs::write(dir.join("main.tr"), src).unwrap();
    let mut c = Command::new(env!("CARGO_BIN_EXE_trout"));
    c.current_dir(dir).args(["build", "--bin", "-o", out, flag]);
    if flag == "--backend" {
        c.arg("cranelift");
    }
    let o = c.output().unwrap();
    assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
}

fn python(script: &str, exe: &Path) {
    let o = Command::new("python3")
        .args(["-c", &format!("import termios\n{SAME}\n{script}")])
        .arg(exe)
        .output()
        .unwrap();
    assert!(
        o.status.success(),
        "{}{}",
        String::from_utf8_lossy(&o.stdout),
        String::from_utf8_lossy(&o.stderr)
    );
}

#[test]
fn raw_mode_reads_keys_beside_timers_and_restores_the_terminal() {
    let dir = std::env::temp_dir().join(format!("trout-tty-{}", std::process::id()));
    fs::create_dir_all(&dir).unwrap();
    fs::write(
        dir.join("trout.toml"),
        "[package]\nname = \"tty\"\nversion = \"0.1.0\"\nentry = \"main.tr\"\n",
    )
    .unwrap();
    for flag in ["--backend", "--release"] {
        build(&dir, include_str!("fixtures/tty.tr"), "tty", flag);
        python(DRIVER, &dir.join("tty"));
        // Without a terminal the primitives report Unsupported.
        let status = Command::new(dir.join("tty"))
            .stdin(Stdio::null())
            .output()
            .unwrap()
            .status;
        assert_eq!(status.code(), Some(10), "{flag}");
        build(&dir, TRAP, "trap", flag);
        python(TRAP_DRIVER, &dir.join("trap"));
    }
    build(&dir, include_str!("fixtures/tty.tr"), "tty", "--backend");
    let replay = Command::new(env!("CARGO_BIN_EXE_trout"))
        .current_dir(&dir)
        .arg("test")
        .output()
        .unwrap();
    assert!(
        replay.status.success(),
        "{}{}",
        String::from_utf8_lossy(&replay.stdout),
        String::from_utf8_lossy(&replay.stderr)
    );
    fs::remove_dir_all(dir).unwrap();
}
