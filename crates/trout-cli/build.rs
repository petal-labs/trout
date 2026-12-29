//! Bundle the matching host runtime for cargo run and cargo install. Cargo's staticlib
//! artifact dependencies are unstable, so build this small path-only crate in OUT_DIR.
use sha2::{Digest, Sha256};
use std::{env, fmt::Write as _, path::PathBuf, process::Command};

fn main() {
    for path in [
        "../../Cargo.toml",
        "../../Cargo.lock",
        "../trout-rt-abi",
        "../trout-runtime",
        "../trout-kernel",
    ] {
        println!("cargo:rerun-if-changed={path}");
    }
    emit_build_commit();
    let target = env::var("TARGET").unwrap();
    let out = PathBuf::from(env::var_os("OUT_DIR").unwrap());
    let msvc = env::var("CARGO_CFG_TARGET_ENV").as_deref() == Ok("msvc");
    if msvc {
        // The debug compiler recursively lowers full standard-library modules.
        println!("cargo:rustc-link-arg-bin=trout=/STACK:16777216");
    }
    let ext = if msvc { "obj" } else { "o" };
    println!("cargo:rerun-if-env-changed=TROUT_CC");
    let compiler = env::var_os("TROUT_CC")
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "clang".into());
    for (name, flag) in [
        ("main-unit", "-DTROUT_UNIT_MAIN"),
        ("main-i64", "-UTROUT_UNIT_MAIN"),
    ] {
        let status = Command::new(&compiler)
            .args([
                "-target",
                &target,
                "-ffreestanding",
                flag,
                "-c",
                "../trout-rt-abi/entry.c",
                "-o",
            ])
            .arg(out.join(name).with_extension(ext))
            .status()
            .expect("compile native entry object");
        assert!(status.success(), "failed to build {name}");
    }
    println!("cargo:rustc-env=TROUT_ENTRY_EXT={ext}");
    let libs = out.join("native-libs");
    let dir = out.join("runtime");
    let status = Command::new(env::var_os("CARGO").unwrap())
        .args([
            "rustc",
            "--manifest-path",
            "../trout-rt-abi/Cargo.toml",
            "--locked",
            "--offline",
            "--profile",
            "runtime",
            "--jobs",
            "1",
            "--target",
            &target,
            "--target-dir",
        ])
        .arg(&dir)
        .args(["--", "--print"])
        .arg(format!("native-static-libs={}", libs.display()))
        // The archive is linked by Clang into user programs, including when Cargo
        // instruments the compiler itself for coverage.
        .env("CARGO_ENCODED_RUSTFLAGS", "-Cinstrument-coverage=off")
        .env_remove("RUSTC_WRAPPER")
        .env_remove("RUSTFLAGS")
        .env_remove("RUSTC_WORKSPACE_WRAPPER")
        .status()
        .expect("invoke Cargo for the native runtime");
    // The nested Cargo invocation produces a staticlib for TARGET, which
    // can differ from the platform running this build script.
    let archive_name = if msvc {
        "trout_rt.lib"
    } else {
        "libtrout_rt.a"
    };
    assert!(status.success(), "failed to build {archive_name}");
    let archive = dir.join(target).join("runtime").join(archive_name);
    println!(
        "cargo:rustc-env=TROUT_RUNTIME_ARCHIVE={}",
        archive.display()
    );
    // The content hash names the archive's cache directory, so link steps need not rehash ~50 MiB.
    let bytes = std::fs::read(&archive)
        .unwrap_or_else(|e| panic!("read runtime archive {}: {e}", archive.display()));
    let hex = Sha256::digest(&bytes)
        .iter()
        .fold(String::new(), |mut acc, b| {
            let _ = write!(acc, "{b:02x}");
            acc
        });
    println!("cargo:rustc-env=TROUT_RUNTIME_SHA256={hex}");
    let flags = std::fs::read_to_string(libs).expect("runtime native linker arguments");
    println!("cargo:rustc-env=TROUT_RUNTIME_LINK_LIBS={}", flags.trim());
}

/// Runs `git` in the crate directory and returns its trimmed stdout on success.
fn git(args: &[&str]) -> Option<String> {
    let out = Command::new("git").args(args).output().ok()?;
    if !out.status.success() {
        return None;
    }
    let text = String::from_utf8(out.stdout).ok()?.trim().to_string();
    (!text.is_empty()).then_some(text)
}

/// Exposes the commit trout is built from as `TROUT_BUILD_COMMIT` (`unknown` outside a git
/// checkout). The toolchain string in release records is `trout <version>+<commit>`.
fn emit_build_commit() {
    let commit = git(&["rev-parse", "HEAD"])
        .filter(|c| c.len() == 40 && c.bytes().all(|b| b.is_ascii_hexdigit()))
        .unwrap_or_else(|| "unknown".to_string());
    println!("cargo:rustc-env=TROUT_BUILD_COMMIT={commit}");
    // Rebuild when HEAD moves: HEAD itself changes on checkout, the branch ref on commit.
    // Only existing paths are watched; Cargo reruns on every build for missing ones.
    let mut watched = Vec::new();
    if let Some(head) = git(&["rev-parse", "--git-path", "HEAD"]) {
        watched.push(head);
    }
    if let Some(branch) = git(&["symbolic-ref", "-q", "HEAD"])
        && let Some(path) = git(&["rev-parse", "--git-path", &branch])
    {
        watched.push(path);
    }
    if let Some(packed) = git(&["rev-parse", "--git-path", "packed-refs"]) {
        watched.push(packed);
    }
    // The HEAD reflog is appended on every commit, checkout and reset, including when the
    // branch ref lives only in packed-refs or a reftable and no loose ref file exists yet.
    if let Some(reflog) = git(&["rev-parse", "--git-path", "logs/HEAD"]) {
        watched.push(reflog);
    }
    // Repositories using the reftable backend rewrite this list on every ref update.
    if let Some(tables) = git(&["rev-parse", "--git-path", "reftable/tables.list"]) {
        watched.push(tables);
    }
    for path in watched {
        if std::path::Path::new(&path).exists() {
            println!("cargo:rerun-if-changed={path}");
        }
    }
}
