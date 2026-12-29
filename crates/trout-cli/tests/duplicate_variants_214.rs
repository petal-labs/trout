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

/// `option::unwrap_or(None, 3)`: the parameter type `Option[T]` has an unbound `T` when
/// `None` is lowered, but its head still names `Option`, so the user `Slot::None` is not a
/// candidate there.
#[test]
fn unwrap_or_bare_none_with_user_none_variant_runs() {
    assert_eq!(build_and_run(&["unwrap_none.tr"]), "3\n");
}

/// The same for `Ok` and `Err` passed as `Result[T, ErrTy]` next to a user `Status::Ok`.
#[test]
fn result_helpers_with_bare_ok_and_err_beside_user_ok_run() {
    assert_eq!(build_and_run(&["result_ok.tr"]), "4\n5\n1\n");
}

/// A user generic enum sharing `Nothing` and `Just` with another enum, passed to a generic
/// function.
#[test]
fn shared_variant_of_user_generic_enum_passed_to_generic_function_runs() {
    assert_eq!(build_and_run(&["generic_enum.tr"]), "7\n8\n9\n");
}
