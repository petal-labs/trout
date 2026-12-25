#![cfg(unix)]

use std::fs;
mod wasm_support;

use std::path::Path;
use std::process::{Command, Output};
use trout_llvm::NativeScratch;

const MANIFEST: &str = "[package]\nname = \"runner\"\nversion = \"0.1.0\"\nentry = \"main.tr\"\n";
const GRANT: &str = "[capabilities]\nrunner = [\"Process\"]\n";

fn project(source: &str, granted: bool) -> NativeScratch {
    let path = NativeScratch::create().unwrap();
    fs::write(path.join("main.tr"), source).unwrap();
    fs::write(
        path.join("trout.toml"),
        format!("{MANIFEST}{}", if granted { GRANT } else { "" }),
    )
    .unwrap();
    path
}

fn trout(project: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_trout"))
        .current_dir(project)
        .args(args)
        .output()
        .unwrap()
}

#[test]
fn pipes_capture_status_and_pool_cleanup_on_both_native_backends() {
    let dir = project(include_str!("fixtures/process.tr"), true);
    for backend in ["cranelift", "llvm"] {
        let mut args = vec!["build", "--bin", "--backend", backend, "-o", "app"];
        if backend == "llvm" {
            args.push("--release");
        }
        let build = trout(&dir, &args);
        assert!(build.status.success(), "{backend}: {build:?}");
        let result = Command::new(dir.join("app")).output().unwrap();
        assert!(result.status.success(), "{backend}: {result:?}");
        let pid = std::str::from_utf8(&result.stdout).unwrap().trim();
        assert!(pid.parse::<u32>().unwrap() > 0);
        // A zombie also responds to kill -0, so this checks the pool both killed and reaped it.
        assert!(
            !Command::new("kill")
                .args(["-0", pid])
                .output()
                .unwrap()
                .status
                .success()
        );
    }
}

#[test]
fn process_requires_root_authority_and_handle_construction_stays_private() {
    let dir = project(
        "use std::process\nfn main() -> i64 ! Process { process::id() }",
        false,
    );
    for args in [&["check"][..], &["check", "main.tr"][..]] {
        let denied = trout(&dir, args);
        assert!(!denied.status.success());
        assert!(
            String::from_utf8_lossy(&denied.stderr).contains("E0317"),
            "{denied:?}"
        );
    }
    fs::write(dir.join("trout.toml"), format!("{MANIFEST}{GRANT}")).unwrap();
    fs::write(dir.join("main.tr"), "use std::process\nfn fail() ! Process { let f = process::Child { handle: 1 } let _ = core::process_spawn(\"\", 0) }").unwrap();
    let forged = trout(&dir, &["check"]);
    assert!(!forged.status.success());
    assert!(
        String::from_utf8_lossy(&forged.stderr).contains("E0320"),
        "{forged:?}"
    );
    for source in [
        "use std::process\nfn bad() -> i64 { process::id() }",
        "use std::process\nconst BAD: i64 = process::id()\nfn read() -> i64 { BAD }",
        "use std::process\nfn bad() -> i64 { let f = process::id f() }",
        "use std::process\nfn apply(f: fn() -> i64) -> i64 { f() }\nfn bad() -> i64 { apply(process::id) }",
    ] {
        fs::write(dir.join("main.tr"), source).unwrap();
        let hidden = trout(&dir, &["check"]);
        assert!(!hidden.status.success());
        assert!(
            String::from_utf8_lossy(&hidden.stderr).contains("E0316"),
            "{hidden:?}"
        );
    }
    let alt_std = NativeScratch::create().unwrap();
    fs::write(
        alt_std.join("process.tr"),
        "pub fn pid() -> i64 ! Process { core::process_id(\"\", 0) }",
    )
    .unwrap();
    fs::write(
        dir.join("main.tr"),
        "use std::process\nfn main() -> i64 ! Process { process::pid() }",
    )
    .unwrap();
    fs::write(dir.join("trout.toml"), MANIFEST).unwrap();
    let spoof = Command::new(env!("CARGO_BIN_EXE_trout"))
        .current_dir(&*dir)
        .env("TROUT_STD_PATH", &*alt_std)
        .arg("check")
        .output()
        .unwrap();
    let diagnostics = String::from_utf8_lossy(&spoof.stderr);
    assert!(
        diagnostics.contains("E0317") && diagnostics.contains("E0320"),
        "{spoof:?}"
    );
}

#[test]
fn simulation_reports_unsupported_and_exit_uses_normalized_status() {
    let dir = project(
        r#"use std::process
use std::io
@sim_test
fn simulated() ! Process {
    pool p = StackPool::fixed(10)
    match process::spawn(mut p, process::command("/bin/true")) {
        Err(e) => assert(e.kind() == io::Unsupported),
        Ok(_) => assert(false),
    }
    match process::exit(43) {
        Err(e) => assert(e.kind() == io::Unsupported),
        Ok(_) => assert(false),
    }
}
pub fn main() -> i64 ! Process { let _ = process::exit(999) 88 }
"#,
        true,
    );
    let sim = trout(&dir, &["test", "--seed", "43"]);
    assert!(sim.status.success(), "{sim:?}");
    let built = trout(&dir, &["build", "--bin", "-o", "app"]);
    assert!(built.status.success(), "{built:?}");
    let run = Command::new(dir.join("app")).status().unwrap();
    assert_eq!(run.code(), Some(1));
}

#[test]
fn wasm_process_capabilities() {
    use trout_check::TargetProfile;

    let dir = project(
        r#"use std::process
use std::io
pub fn main() -> i64 ! Process {
    pool p = StackPool::fixed(32)
    match process::spawn(mut p, process::command("trout-unavailable")) {
        Err(e) => { if e.kind() != io::Unsupported { return 1 } },
        Ok(_) => return 2,
    }
    match process::exit(37) {
        Err(e) => { if e.kind() == io::Unsupported { return 0 } },
        Ok(_) => {},
    }
    3
}"#,
        true,
    );
    for (target, code) in [
        (TargetProfile::WASM32_WASIP1, 37),
        (TargetProfile::WASM32_UNKNOWN, 0),
    ] {
        if wasm_support::available(target) && wasm_support::runtime_available(target) {
            let out = trout(&dir, &["run", "--target", target.triple]);
            assert_eq!(out.status.code(), Some(code), "{out:?}");
        }
    }
}
