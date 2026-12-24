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

const DECL_AND_UNVERIFIED: &str = "spec pol {\n    pub fn f(x: i64) -> i64\n      req x >= 1\n      ens ret >= 1\n}\n\n\
    impl pol_renamed {\n    @unverified\n    pub fn f(x: i64) -> i64 {\n        0 - 7\n    }\n}\n\n\
    fn apply(g: fn(i64) -> i64) -> i64 {\n    g(1)\n}\n\n";

fn caller_src(body: &str) -> String {
    format!("{DECL_AND_UNVERIFIED}pub fn caller() -> i64\n  ens ret >= 1\n{{\n    {body}\n}}\n")
}

/// A bare, partial-path or callback reference named like a spec declaration with no impl,
/// beside an `@unverified` function of that name, is never proven through the declaration,
/// and lowering refuses to build it into the unverified body.
#[test]
fn a_reference_to_an_unimplemented_declaration_never_reaches_an_unverified_body() {
    let main = "fn main() -> i64 ! IO {\n    println(caller())\n    0\n}\n";
    for (label, body) in [
        ("bare", "f(1)"),
        ("partial", "x::f(1)"),
        ("callback", "apply(f)"),
    ] {
        let file = std::env::temp_dir().join(format!(
            "trout_decl_unverified_{label}_{}.tr",
            std::process::id()
        ));
        std::fs::write(&file, format!("{}\n{main}", caller_src(body))).unwrap();
        let verify = trout(&["verify"], &file);
        let stdout = String::from_utf8_lossy(&verify.stdout);
        assert!(!stdout.contains("caller -> proven"), "{label}: {stdout}");
        let run = trout(&["run", "--allow-unverified"], &file);
        let (out, err) = (
            String::from_utf8_lossy(&run.stdout),
            String::from_utf8_lossy(&run.stderr),
        );
        assert!(!run.status.success(), "{label}: ran\n{out}{err}");
        assert!(!out.contains("-7"), "{label}: {out}");
        assert!(err.contains("is declared by a spec"), "{label}: {err}");
        let _ = std::fs::remove_file(&file);
        let _ = std::fs::remove_dir_all(file.with_extension("cache"));
    }
}

/// The same, in a path dependency whose `@unverified` code the root trusts.
#[test]
fn a_trusted_dependencys_reference_to_an_unimplemented_declaration_is_refused() {
    let base = std::env::temp_dir().join(format!("trout_decl_dep_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base);
    for dir in ["app/src", "dep/src"] {
        std::fs::create_dir_all(base.join(dir)).unwrap();
    }
    std::fs::write(
        base.join("dep/trout.toml"),
        "[package]\nname = \"dep\"\nversion = \"0.1.0\"\nentry = \"src/main.tr\"\n",
    )
    .unwrap();
    std::fs::write(base.join("dep/src/main.tr"), caller_src("f(1)")).unwrap();
    let manifest = base.join("app/trout.toml");
    std::fs::write(
        &manifest,
        "[package]\nname = \"app\"\nversion = \"0.1.0\"\nentry = \"src/main.tr\"\n\n\
         [trust]\nunverified = [\"dep\"]\n\n[dependencies]\ndep = { path = \"../dep\" }\n",
    )
    .unwrap();
    std::fs::write(
        base.join("app/src/main.tr"),
        "use dep\n\nfn main() -> i64 ! IO {\n    println(dep::caller())\n    0\n}\n",
    )
    .unwrap();
    let run_cmd = |args: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_trout"))
            .args(args)
            .arg("--manifest")
            .arg(&manifest)
            .env("TROUT_CACHE_DIR", base.join("cache"))
            .output()
            .unwrap()
    };
    assert_ok(&run_cmd(&["fetch"]), "fetch");
    let verify = run_cmd(&["verify"]);
    let stdout = String::from_utf8_lossy(&verify.stdout);
    assert!(!stdout.contains("caller -> proven"), "{stdout}");
    let run = run_cmd(&["run", "--allow-unverified"]);
    let (out, err) = (
        String::from_utf8_lossy(&run.stdout),
        String::from_utf8_lossy(&run.stderr),
    );
    assert!(!run.status.success(), "ran\n{out}{err}");
    assert!(!out.contains("-7"), "{out}");
    assert!(err.contains("is declared by a spec"), "{err}");
    let _ = std::fs::remove_dir_all(&base);
}
