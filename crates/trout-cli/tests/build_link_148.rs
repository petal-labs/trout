//! `--bin` builds reuse a cached runtime archive, and release binaries are stripped (#148).
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

const NM: &str = if cfg!(windows) { "llvm-nm" } else { "nm" };

fn scratch(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("trout_link_148_{name}_{}", std::process::id()));
    fs::remove_dir_all(&dir).ok();
    fs::create_dir_all(&dir).unwrap();
    dir
}

fn executable(dir: &Path, name: impl AsRef<Path>) -> PathBuf {
    dir.join(name)
        .with_extension(std::env::consts::EXE_EXTENSION)
}

fn trout_build(cache: &Path, extra: &[&str], src: &Path, out: &Path) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_trout"));
    // Cargo exports build.rs's archive path to tests. Exercise the bundled
    // runtime cache, not the Windows external-archive override.
    cmd.env_remove("TROUT_RUNTIME_ARCHIVE")
        .env_remove("TROUT_RUNTIME_ARCHIVE_X86_64_PC_WINDOWS_MSVC")
        .env("TROUT_HOME", cache.join("home"))
        .env("TROUT_CACHE_DIR", cache)
        .args(["build", "--bin", "--allow-unverified"])
        .args(extra)
        .arg("-o")
        .arg(out)
        .arg(src);
    cmd
}

fn build_ok(cache: &Path, extra: &[&str], src: &Path, out: &Path) {
    let build = trout_build(cache, extra, src, out).output().unwrap();
    assert!(
        build.status.success(),
        "{}",
        String::from_utf8_lossy(&build.stderr)
    );
}

const HELLO: &str = "pub fn main() -> i64 ! IO {\n    println(\"hello\")\n    7\n}\n";

const TRAP: &str = r#"fn at(xs: Slice[i64], i: i64) -> i64 {
    xs[i]
}

fn main() -> i64 ! IO {
    let xs: Slice[i64] = [10, 20, 30, 40]
    let v = at(xs, 9)
    println(v)
    0
}
"#;

fn runtime_cache_entries(cache: &Path) -> Vec<String> {
    let mut names: Vec<String> = fs::read_dir(cache.join("runtime"))
        .map(|rd| {
            rd.flatten()
                .map(|e| e.file_name().to_string_lossy().into_owned())
                .collect()
        })
        .unwrap_or_default();
    names.sort();
    names
}

#[test]
fn runtime_archive_cache_is_reused() {
    let dir = scratch("reuse");
    let cache = dir.join("cache");
    let src = dir.join("hello.tr");
    fs::write(&src, HELLO).unwrap();
    build_ok(&cache, &[], &src, &executable(&dir, "one"));
    let hash = env!("TROUT_RUNTIME_SHA256");
    assert_eq!(runtime_cache_entries(&cache), [hash]);
    let name = Path::new(env!("TROUT_RUNTIME_ARCHIVE"))
        .file_name()
        .unwrap()
        .to_str()
        .unwrap();
    let archive = cache.join("runtime").join(hash).join(name);
    let files: Vec<_> = fs::read_dir(archive.parent().unwrap())
        .unwrap()
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .collect();
    assert_eq!(files, [name], "no temporary files are left behind");
    let first = fs::metadata(&archive).unwrap();
    assert_eq!(
        first.len(),
        fs::read(env!("TROUT_RUNTIME_ARCHIVE")).unwrap().len() as u64
    );
    let modified = first.modified().unwrap();

    build_ok(&cache, &[], &src, &executable(&dir, "two"));
    assert_eq!(runtime_cache_entries(&cache), [hash]);
    assert_eq!(
        fs::metadata(&archive).unwrap().modified().unwrap(),
        modified
    );
    assert_eq!(
        Command::new(executable(&dir, "two"))
            .output()
            .unwrap()
            .status
            .code(),
        Some(7)
    );
    fs::remove_dir_all(&dir).ok();
}

#[test]
fn concurrent_cold_cache_builds_succeed() {
    let dir = scratch("concurrent");
    let cache = dir.join("cache");
    let src = dir.join("hello.tr");
    fs::write(&src, HELLO).unwrap();
    let children: Vec<_> = (0..2)
        .map(|i| {
            trout_build(&cache, &[], &src, &executable(&dir, format!("bin{i}")))
                .stdout(Stdio::null())
                .stderr(Stdio::piped())
                .spawn()
                .unwrap()
        })
        .collect();
    for child in children {
        let out = child.wait_with_output().unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
    }
    assert_eq!(
        runtime_cache_entries(&cache),
        [env!("TROUT_RUNTIME_SHA256")]
    );
    for i in 0..2 {
        let run = Command::new(executable(&dir, format!("bin{i}")))
            .output()
            .unwrap();
        assert_eq!(run.status.code(), Some(7));
        assert_eq!(String::from_utf8_lossy(&run.stdout), "hello\n");
    }
    fs::remove_dir_all(&dir).ok();
}

/// Whether the symbol table of `bin` mentions `trout_main`.
fn has_trout_main(bin: &Path) -> bool {
    let out = Command::new(NM).arg(bin).output().unwrap();
    assert!(out.status.success(), "{NM} failed: {out:?}");
    String::from_utf8_lossy(&out.stdout).contains("trout_main")
}

#[test]
fn release_bins_are_stripped_by_default() {
    if Command::new(NM).arg("--version").output().is_err() {
        assert!(
            std::env::var_os("CI").is_none(),
            "nm is required in CI to inspect binaries"
        );
        eprintln!("skipping: nm is not installed");
        return;
    }
    let dir = scratch("strip");
    let cache = dir.join("cache");
    for (name, source, code) in [("hello", HELLO, 7), ("trap", TRAP, 105)] {
        let src = dir.join(format!("{name}.tr"));
        fs::write(&src, source).unwrap();
        let stripped = executable(&dir, format!("{name}_stripped"));
        let symbols = executable(&dir, format!("{name}_symbols"));
        let dev = executable(&dir, format!("{name}_dev"));
        build_ok(&cache, &["--release"], &src, &stripped);
        build_ok(&cache, &["--release", "--symbols"], &src, &symbols);
        build_ok(&cache, &[], &src, &dev);
        assert!(
            !has_trout_main(&stripped),
            "{name}: release build keeps symbols"
        );
        assert!(
            has_trout_main(&symbols),
            "{name}: --symbols dropped symbols"
        );
        assert!(has_trout_main(&dev), "{name}: dev build was stripped");
        for bin in [&stripped, &symbols] {
            let run = Command::new(bin).output().unwrap();
            assert_eq!(run.status.code(), Some(code), "{name}: {}", bin.display());
        }
    }
    fs::remove_dir_all(&dir).ok();
}
