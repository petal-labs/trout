#![cfg(unix)]

use std::fs;
use std::path::Path;
use std::process::Command;
use std::thread;
use std::time::{Duration, Instant};

fn deliver(dir: &Path, signal: &str) {
    let mut daemon = Command::new(dir.join("daemon"))
        .current_dir(dir)
        .env("TROUT_TEST_SIGNAL", signal)
        .spawn()
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(10);
    let mut sent = false;
    let result = loop {
        if let Some(status) = daemon.try_wait().unwrap() {
            break status;
        }
        if !sent && dir.join("ready").exists() {
            assert!(
                Command::new("kill")
                    .arg("-s")
                    .arg(signal)
                    .arg(daemon.id().to_string())
                    .status()
                    .unwrap()
                    .success()
            );
            sent = true;
        }
        if Instant::now() >= deadline {
            daemon.kill().unwrap();
            daemon.wait().unwrap();
            panic!("daemon timed out for {signal}, signal sent = {sent}");
        }
        thread::sleep(Duration::from_millis(10));
    };
    assert!(sent && result.success(), "{signal}: {result}");
    fs::remove_file(dir.join("ready")).unwrap();
}

#[test]
fn signals_wake_the_reactor_and_cancel_a_pending_sibling() {
    let dir = std::env::temp_dir().join(format!("trout-signals-{}", std::process::id()));
    fs::create_dir_all(&dir).unwrap();
    fs::write(dir.join("trout.toml"), "[package]\nname = \"daemon\"\nversion = \"0.1.0\"\nentry = \"main.tr\"\n[capabilities]\ndaemon = [\"Process\"]\n").unwrap();
    fs::write(dir.join("main.tr"), include_str!("fixtures/signal.tr")).unwrap();
    for flag in ["--backend", "--release"] {
        let mut compiler = Command::new(env!("CARGO_BIN_EXE_trout"));
        compiler
            .current_dir(&dir)
            .args(["build", "--bin", "-o", "daemon", flag]);
        if flag == "--backend" {
            compiler.arg("cranelift");
        }
        let out = compiler.output().unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        for signal in ["INT", "TERM", "HUP", "WINCH"] {
            deliver(&dir, signal);
        }
    }
    let replay = Command::new(env!("CARGO_BIN_EXE_trout"))
        .current_dir(&dir)
        .arg("test")
        .output()
        .unwrap();
    assert!(replay.status.success(), "{replay:?}");
    fs::remove_dir_all(dir).unwrap();
}
