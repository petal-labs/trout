//! #214: two enums in a multi-file program share the variant name `Add`. A bare `Add` takes
//! its enum from the expected type (here the `Msg` a receiver already bound), and a module- or
//! enum-qualified variant always names its own enum.
use std::{path::Path, process::Command};
use trout_llvm::NativeScratch;

fn fixture(rel: &str) -> String {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/dup_variants")
        .join(rel)
        .to_str()
        .unwrap()
        .to_owned()
}

/// Builds `files` into a native binary and returns its stdout.
fn build_and_run(files: &[&str]) -> String {
    let dir = NativeScratch::create().unwrap();
    let cache = NativeScratch::create().unwrap();
    let bin = dir.join("app");
    let out = Command::new(env!("CARGO_BIN_EXE_trout"))
        .args(["build", "--bin", "--allow-unverified", "-o"])
        .arg(&bin)
        .args(files.iter().map(|f| fixture(f)))
        .env("TROUT_CACHE_DIR", &*cache)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "build failed\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let run = Command::new(&bin).output().unwrap();
    assert!(run.status.success(), "{run:?}");
    String::from_utf8(run.stdout).unwrap()
}

#[test]
fn generic_receiver_binds_variant_enum() {
    assert_eq!(build_and_run(&["view.tr", "todo.tr", "main.tr"]), "4\n");
    assert_eq!(build_and_run(&["main.tr", "todo.tr", "view.tr"]), "4\n");
}

#[test]
fn module_qualified_variant_across_files() {
    assert_eq!(
        build_and_run(&["qualified/todo.tr", "qualified/main.tr"]),
        "7\n3\n"
    );
}

/// A user enum declaring `None` leaves std's own bare `None` (here inside
/// `collections::pop`) resolving to `Option`, while user code picks `Slot::None` from the
/// annotation.
#[test]
fn user_none_variant_leaves_std_collections_working() {
    assert_eq!(build_and_run(&["user_none.tr"]), "1\n20\n-1\n1\n");
}
