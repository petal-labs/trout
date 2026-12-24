//! Same-name callables that lowering and the verifier keep apart are accepted, and each
//! call reaches its own body and is verified against its own contract.

use std::path::PathBuf;
use std::process::{Command, Output};

fn trout(args: &[&str], file: &PathBuf) -> Output {
    Command::new(env!("CARGO_BIN_EXE_trout"))
        .args(args)
        .arg(file)
        .env("TROUT_CACHE_DIR", file.with_extension("cache"))
        .output()
        .expect("trout binary failed to start")
}

fn assert_ok(out: &Output, what: &str) -> String {
    let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
    assert!(
        out.status.success(),
        "{what} failed:\n{stdout}{}",
        String::from_utf8_lossy(&out.stderr)
    );
    stdout
}

const TWO_STATIC_NEWS: &str = "struct S {\n    v: i64,\n}\n\nstruct T {\n    v: i64,\n}\n\n\
    impl S {\n    pub fn new() -> i64\n      ens ret == 1\n    {\n        1\n    }\n}\n\n\
    impl T {\n    pub fn new() -> i64\n      ens ret == 2\n    {\n        2\n    }\n}\n\n\
    pub fn both() -> i64\n  ens ret == 21\n{\n    S::new() + T::new() * 10\n}\n\n\
    fn main() -> i64 ! IO {\n    println(S::new())\n    println(T::new())\n    println(both())\n    0\n}\n";

#[test]
fn two_types_each_with_static_new_build_verify_and_run() {
    let file = std::env::temp_dir().join(format!("trout_two_news_{}.tr", std::process::id()));
    std::fs::write(&file, TWO_STATIC_NEWS).unwrap();
    assert_ok(&trout(&["check"], &file), "check");
    let verify = assert_ok(&trout(&["verify"], &file), "verify");
    for symbol in ["S::new -> proven", "T::new -> proven", "both -> proven"] {
        assert!(verify.contains(symbol), "{verify}");
    }
    for args in [&["run"][..], &["run", "--release"]] {
        assert_eq!(assert_ok(&trout(args, &file), "run"), "1\n2\n21\n");
    }
    let _ = std::fs::remove_file(&file);
}

/// A call of a function a spec only declares never compiles into a call of another
/// function with the same last segment (a free `f`, or a member of a renamed impl), whose
/// body was never checked against the declaration.
#[test]
fn a_call_of_an_unimplemented_spec_function_never_builds_another_body() {
    let spec = "spec pol {\n    pub fn f(x: i64) -> i64\n      ens ret >= 1\n}\n\n";
    let main = "fn main() -> i64 ! IO {\n    println(pol::f(1))\n    0\n}\n";
    for (label, other) in [
        ("free", "fn f(x: i64) -> i64 {\n    0 - 7\n}\n\n"),
        (
            "renamed",
            "impl pol_renamed {\n    pub fn f(x: i64) -> i64 {\n        0 - 7\n    }\n}\n\n",
        ),
    ] {
        let file =
            std::env::temp_dir().join(format!("trout_spec_decl_{label}_{}.tr", std::process::id()));
        std::fs::write(&file, format!("{spec}{other}{main}")).unwrap();
        for args in [&["build"][..], &["run"], &["run", "--release"]] {
            let out = trout(args, &file);
            let stdout = String::from_utf8_lossy(&out.stdout);
            let stderr = String::from_utf8_lossy(&out.stderr);
            assert!(
                !out.status.success(),
                "{label} {args:?}: built a call of `pol::f` into another body:\n{stdout}{stderr}"
            );
            assert!(!stdout.contains("-7"), "{label} {args:?}: {stdout}");
            assert!(
                stderr.contains("`pol::f` is declared by a spec"),
                "{label} {args:?}: {stderr}"
            );
        }
        let _ = std::fs::remove_file(&file);
        let _ = std::fs::remove_dir_all(file.with_extension("cache"));
    }
}
