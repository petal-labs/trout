//! Async `dyn` wrappers in tasks (#422).

use std::{
    fs,
    path::Path,
    process::{Command, Output},
};
use trout_llvm::NativeScratch;

fn trout(dir: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_trout"))
        .current_dir(dir)
        .args(args)
        .output()
        .unwrap()
}

fn fixture(name: &str) -> String {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/async_dyn");
    fs::read_to_string(dir.join(name)).unwrap()
}

fn scratch(source: &str) -> NativeScratch {
    let dir = NativeScratch::create().unwrap();
    fs::write(dir.join("main.tr"), source).unwrap();
    dir
}

/// Builds and runs `source` on both native backends.
fn outputs(source: &str) -> [Output; 2] {
    let dir = scratch(source);
    ["cranelift", "llvm"].map(|backend| {
        let app = dir
            .join(backend)
            .with_extension(std::env::consts::EXE_EXTENSION);
        let mut args = vec!["build", "--bin", "-o", app.to_str().unwrap()];
        if backend == "llvm" {
            args.push("--release");
        }
        args.push("main.tr");
        let out = trout(&dir, &args);
        assert!(out.status.success(), "{backend}: {out:?}");
        Command::new(app).output().unwrap()
    })
}

fn prints(source: &str, expected: &str) {
    for out in outputs(source) {
        assert!(out.status.success(), "{out:?}");
        assert_eq!(String::from_utf8(out.stdout).unwrap(), expected);
    }
}

/// The inner call's state goes in the pool and leaves it again, also on the simulated clock.
#[test]
fn a_wrapper_waits_on_the_same_dyn_method() {
    let source = fixture("twice.tr");
    prints(&source, "1\n1\n");
    let dir = scratch(&source);
    for args in [&["test", "main.tr"][..], &["test", "--release", "main.tr"]] {
        let out = trout(&dir, args);
        assert!(out.status.success(), "{out:?}");
    }
}

/// Every kind of argument, `mut` ones too, and a result in the pool get through the wrappers.
#[test]
fn arguments_and_results_pass_through_wrappers() {
    prints(
        &fixture("retry_and_log.tr"),
        "13017\n13037\n13057\n-6\n1301713057\n-6\n13017\n",
    );
}

/// Wrappers run in groups, beside a group and with scopes of their own. A failing sibling can
/// cancel them at any point.
#[test]
fn wrappers_work_with_groups_scopes_and_cancellation() {
    let cancelled = "-77\n".repeat(26);
    prints(
        &fixture("groups_and_cancellation.tr"),
        &format!("80505\n7\n331529\n-5\n412034\n{cancelled}4000\n"),
    );
    prints(&fixture("scopes_inside.tr"), "15\n15030\n");
}

#[test]
fn a_group_worker_can_have_a_group() {
    prints(&fixture("group_in_a_worker.tr"), "41\n");
}

/// The pool's size is the only limit on the depth, and a full pool stops the program.
#[test]
fn the_pool_limits_the_depth() {
    let source = fixture("deep.tr");
    prints(&source, "101\n");
    for out in outputs(&source.replace("StackPool::fixed(65536)", "StackPool::fixed(2048)")) {
        assert_eq!(out.status.code(), Some(104), "{out:?}");
        let text = String::from_utf8_lossy(&out.stderr);
        assert!(text.contains("stack pool exhausted"), "{text}");
    }
}

#[test]
fn without_a_pool_the_error_says_to_add_one() {
    let source = fixture("twice.tr")
        .replace(", mut p: @stack", "")
        .replace(", Alloc(p)", "")
        .replace(".run(mut p)", ".run()");
    let out = trout(&scratch(&source), &["check", "main.tr"]);
    let text = String::from_utf8_lossy(&out.stderr);
    assert!(!out.status.success(), "{out:?}");
    assert!(text.contains("no largest size"), "{text}");
    assert!(text.contains("`mut p: @stack`"), "{text}");
}
