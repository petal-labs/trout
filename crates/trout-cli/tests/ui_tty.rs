#![cfg(unix)]

use std::path::PathBuf;
use std::process::Command;

const DRIVER: &str = r#"import os, pty, subprocess, sys, termios, fcntl, struct, time, select, signal
master, slave = pty.openpty()
fcntl.ioctl(slave, termios.TIOCSWINSZ, struct.pack("HHHH", 24, 80, 0, 0))
before = termios.tcgetattr(slave)
proc = subprocess.Popen([sys.argv[1]], stdin=slave, stdout=slave, stderr=slave)

def read(seconds):
    out = b""
    end = time.time() + seconds
    while time.time() < end:
        if select.select([master], [], [], 0.1)[0]:
            try:
                out += os.read(master, 65536)
            except OSError:
                break
    return out

first = read(3)
assert b"\x1b[?1049h" in first, "alt screen not entered"
assert b"\x1b[?25l" in first and b"\x1b[?1006h" in first
os.write(master, b"\t\r")
assert len(read(1.5)) > 0, "keys produced no repaint"
for row in range(2, 14):
    os.write(master, b"\x1b[<0;6;%dM\x1b[<0;6;%dm" % (row, row))
assert len(read(1.5)) > 0, "mouse click produced no repaint"
os.write(master, b"\x1b[<65;10;10M\x1b[<64;10;10M")
read(0.5)
fcntl.ioctl(slave, termios.TIOCSWINSZ, struct.pack("HHHH", 30, 100, 0, 0))
proc.send_signal(signal.SIGWINCH)
assert len(read(1.5)) > 0, "resize produced no repaint"
os.write(master, b"q")
tail = read(1.5)
assert proc.wait(timeout=10) == 0
assert b"\x1b[?1049l" in tail and b"\x1b[?25h" in tail, "reset sequence missing"
mask = getattr(termios, "PENDIN", 0)
a, b = list(termios.tcgetattr(slave)), list(before)
a[3] &= ~mask
b[3] &= ~mask
assert a == b, "terminal not restored"
"#;

#[test]
fn todo_tty_example_renders_handles_input_and_restores_the_terminal() {
    let root =
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../packages/trout-ui/examples/todo-tty");
    let out = std::env::temp_dir().join(format!("trout-ui-tty-{}", std::process::id()));
    for flag in [&["--backend", "cranelift"][..], &["--release"][..]] {
        let build = Command::new(env!("CARGO_BIN_EXE_trout"))
            .current_dir(&root)
            .args(["build", "--bin", "-o"])
            .arg(&out)
            .args(flag)
            .output()
            .unwrap();
        assert!(
            build.status.success(),
            "{}",
            String::from_utf8_lossy(&build.stderr)
        );
        let run = Command::new("python3")
            .args(["-c", DRIVER])
            .arg(&out)
            .output()
            .unwrap();
        assert!(
            run.status.success(),
            "{flag:?}: {}{}",
            String::from_utf8_lossy(&run.stdout),
            String::from_utf8_lossy(&run.stderr)
        );
    }
    std::fs::remove_file(out).unwrap();
}
