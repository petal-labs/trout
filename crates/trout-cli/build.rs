//! Bundle the matching host runtime for cargo run and cargo install. Cargo's staticlib
//! artifact dependencies are unstable, so build this small path-only crate in OUT_DIR.
use std::{env, path::PathBuf, process::Command};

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
    let target = env::var("TARGET").unwrap();
    let out = PathBuf::from(env::var_os("OUT_DIR").unwrap());
    for (name, flag) in [
        ("main-unit.o", "-DTROUT_UNIT_MAIN"),
        ("main-i64.o", "-UTROUT_UNIT_MAIN"),
    ] {
        let status = Command::new("clang")
            .args([
                "-target",
                &target,
                "-ffreestanding",
                flag,
                "-c",
                "../trout-rt-abi/entry.c",
                "-o",
            ])
            .arg(out.join(name))
            .status()
            .expect("compile native entry object");
        assert!(status.success(), "failed to build {name}");
    }
    let libs = out.join("native-libs");
    let dir = out.join("runtime");
    let status = Command::new(env::var_os("CARGO").unwrap())
        .args([
            "rustc",
            "--manifest-path",
            "../trout-rt-abi/Cargo.toml",
            "--locked",
            "--offline",
            "--release",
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
    assert!(status.success(), "failed to build libtrout_rt.a");
    let archive = dir.join(target).join("release/libtrout_rt.a");
    println!(
        "cargo:rustc-env=TROUT_RUNTIME_ARCHIVE={}",
        archive.display()
    );
    let flags = std::fs::read_to_string(libs).expect("runtime native linker arguments");
    println!("cargo:rustc-env=TROUT_RUNTIME_LINK_LIBS={}", flags.trim());
}
