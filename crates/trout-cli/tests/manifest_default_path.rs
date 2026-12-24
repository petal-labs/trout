//! Package commands run from inside a package find its `trout.toml`, whether
//! `--manifest` is omitted or given as a bare relative file name (no directory part).

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

fn fresh_dir(label: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "trout_manifest_default_{label}_{}",
        std::process::id()
    ));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

fn write_pkg(dir: &Path, name: &str, src: &str) {
    fs::create_dir_all(dir.join("src")).unwrap();
    fs::write(
        dir.join("trout.toml"),
        format!("[package]\nname = \"{name}\"\nversion = \"0.1.0\"\nentry = \"src/lib.tr\"\n"),
    )
    .unwrap();
    fs::write(dir.join("src/lib.tr"), src).unwrap();
}

fn trout_in(dir: &Path, cache: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_trout"))
        .current_dir(dir)
        .args(args)
        .env("TROUT_CACHE_DIR", cache)
        .env("TROUT_REGISTRY_ORIGIN", cache.join("no-registry"))
        .output()
        .expect("trout binary failed to start")
}

fn assert_ok(out: &Output, what: &str) {
    assert!(
        out.status.success(),
        "{what} failed:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
}

fn run_package_commands(label: &str, manifest: &[&str]) {
    let root = fresh_dir(label);
    let cache = root.join("cache");
    let app = root.join("app");
    write_pkg(
        &root.join("dep"),
        "dep",
        "pub fn one() -> i64 {\n    1\n}\n",
    );
    write_pkg(&app, "app", "pub fn two() -> i64 {\n    2\n}\n");

    let with = |args: &[&str]| -> Vec<String> {
        args.iter()
            .chain(manifest)
            .map(|s| (*s).to_string())
            .collect()
    };
    let run = |args: Vec<String>| {
        let refs: Vec<&str> = args.iter().map(String::as_str).collect();
        trout_in(&app, &cache, &refs)
    };

    assert_ok(&run(with(&["add", "dep", "--path", "../dep"])), "trout add");
    let toml = fs::read_to_string(app.join("trout.toml")).unwrap();
    assert!(toml.contains("\ndep = {"), "dep not added:\n{toml}");
    let lock = fs::read_to_string(app.join("trout.lock")).unwrap();
    assert!(lock.contains("name = \"dep\""), "dep not locked:\n{lock}");

    assert_ok(&run(with(&["fetch"])), "trout fetch");
    assert_ok(&run(with(&["fetch", "--offline"])), "trout fetch --offline");
    assert_ok(&run(with(&["update"])), "trout update");
    assert_ok(&run(with(&["remove", "dep"])), "trout remove");
    let toml = fs::read_to_string(app.join("trout.toml")).unwrap();
    assert!(!toml.contains("\ndep = "), "dep not removed:\n{toml}");

    let _ = fs::remove_dir_all(&root);
}

#[test]
fn package_commands_find_the_manifest_without_manifest_flag() {
    run_package_commands("none", &[]);
}

#[test]
fn package_commands_accept_a_bare_manifest_file_name() {
    run_package_commands("bare", &["--manifest", "trout.toml"]);
}
