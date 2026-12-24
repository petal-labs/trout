//! Test code never stands in for the code a build runs, across packages: a test member that
//! shadows a dependency's method is a duplicate definition (`E0319`), and a call from
//! another package to a dependency's test member is refused by the checker (`E0318`), not
//! left to fail at build time.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

fn fresh_dir(label: &str) -> PathBuf {
    static COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let n = COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!("trout_shadow_{label}_{}_{n}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

fn write_pkg(dir: &Path, toml: &str, entry: &str, src: &str) {
    fs::create_dir_all(dir.join("src")).unwrap();
    fs::write(dir.join("trout.toml"), toml).unwrap();
    fs::write(dir.join("src").join(entry), src).unwrap();
}

/// An app depending on the path package `shapes` (whose code is `dep_src`), with `app_src`.
fn project(label: &str, dep_src: &str, app_src: &str) -> PathBuf {
    let base = fresh_dir(label);
    write_pkg(
        &base.join("shapes"),
        "[package]\nname = \"shapes\"\nversion = \"0.1.0\"\nentry = \"src/lib.tr\"\n",
        "lib.tr",
        dep_src,
    );
    write_pkg(
        &base.join("app"),
        "[package]\nname = \"app\"\nversion = \"0.1.0\"\nentry = \"src/main.tr\"\n\n\
         [dependencies]\nshapes = { path = \"../shapes\" }\n",
        "main.tr",
        app_src,
    );
    base.join("app/trout.toml")
}

fn trout(args: &[&str], manifest: &Path) -> Output {
    Command::new(env!("CARGO_BIN_EXE_trout"))
        .args(args)
        .arg(manifest)
        .env("TROUT_CACHE_DIR", manifest.parent().unwrap().join("cache"))
        .output()
        .expect("trout binary failed to start")
}

fn assert_refused(out: &Output, code: &str, what: &str) {
    let all = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(!out.status.success(), "{what} accepted:\n{all}");
    assert!(all.contains(code), "{what}: expected {code}:\n{all}");
    assert!(
        !all.contains("caller -> proven"),
        "{what}: caller proven:\n{all}"
    );
}

const SHADOWED: &str = "pub struct S {\n    v: i64,\n}\n\n\
    pub fn make(v: i64) -> S {\n    S { v: v }\n}\n\n\
    impl S {\n    pub fn get(self) -> i64 {\n        1\n    }\n}\n\n\
    @test\nimpl S {\n    pub fn get(self) -> i64\n      ens ret == 2\n    {\n        2\n    }\n}\n";

const CALLER: &str = "use shapes\n\n\
    pub fn caller(s: shapes::S) -> i64\n  ens ret == 2\n{\n    s.get()\n}\n";

#[test]
fn cross_package_call_to_a_shadowed_method_is_refused() {
    let manifest = project("shadowed", SHADOWED, CALLER);
    for cmd in ["check", "verify"] {
        assert_refused(&trout(&[cmd], &manifest), "E0319", cmd);
    }
}

const WITH_PROBE: &str = "pub struct S {\n    v: i64,\n}\n\n\
    pub fn make(v: i64) -> S {\n    S { v: v }\n}\n\n\
    impl S {\n    pub fn get(self) -> i64 {\n        self.v\n    }\n\n    \
    @test\n    fn probe(self) -> i64 {\n        self.v\n    }\n}\n\n\
    @test\nimpl S {\n    fn peek(self) -> i64 {\n        self.v\n    }\n}\n";

/// A call from another package to a dependency's test member is refused by `check`
/// (`E0318`), not left to fail at build time as an unsupported call.
#[test]
fn cross_package_call_to_a_dependency_test_member_is_refused_by_check() {
    for (label, call) in [
        ("member", "s.probe()"),
        ("test-impl", "s.peek()"),
        ("path", "shapes::S::probe(s)"),
    ] {
        let app = format!("use shapes\n\npub fn caller(s: shapes::S) -> i64 {{\n    {call}\n}}\n");
        let manifest = project(label, WITH_PROBE, &app);
        let out = trout(&["check"], &manifest);
        let all = format!(
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(!out.status.success(), "{call} accepted:\n{all}");
        assert!(all.contains("E0318"), "{call}: expected E0318:\n{all}");
    }
    // A call to the dependency's non-test method is fine.
    let app = "use shapes\n\npub fn caller(s: shapes::S) -> i64 {\n    s.get()\n}\n";
    let manifest = project("ok", WITH_PROBE, app);
    let out = trout(&["check"], &manifest);
    assert!(
        out.status.success(),
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
}
