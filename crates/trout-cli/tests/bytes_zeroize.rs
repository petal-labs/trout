//! Exercise secret erasure in the compiled client, including an immediately dead buffer.
use std::{fs, process::Command};
use trout_llvm::{NativeScratch, clang_binary};

#[test]
fn release_zeroize_survives_after_the_last_use() {
    let dir = NativeScratch::create().unwrap();
    let src = dir.join("wipe.tr");
    fs::write(
        &src,
        r#"use std::bytes
fn main() -> i64 {
    pool p = StackPool::fixed(64)
    let mut b = match Bytes::try_alloc(mut p, 23, 77) { Ok(v) => v, Err(_) => return 1 }
    bytes::zeroize(mut b)
    0
}
"#,
    )
    .unwrap();
    let build = Command::new(env!("CARGO_BIN_EXE_trout"))
        .args(["build", "--release", "--emit-ir"])
        .arg(&src)
        .env_remove("TROUT_STD_PATH")
        .output()
        .unwrap();
    assert!(
        build.status.success(),
        "{}",
        String::from_utf8_lossy(&build.stderr)
    );
    let ir = dir.join("wipe.ll");
    fs::write(&ir, build.stdout).unwrap();
    let result = Command::new(clang_binary())
        .args(["-O3", "-S", "-emit-llvm", "-x", "ir"])
        .arg(ir)
        .args(["-o", "-"])
        .output()
        .unwrap();
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    let optimized = String::from_utf8(result.stdout).unwrap();
    let (_, body) = optimized
        .split_once("@trout_main()")
        .expect("compiled main");
    let main = body.split_once("\n}").unwrap().0;
    assert!(
        main.lines().any(|line| line.contains("store volatile")
            || (line.contains("call void @llvm.memset") && line.contains("i1 true"))),
        "no volatile wipe in optimized main:\n{main}"
    );
}

#[test]
fn erasure_respects_the_borrowed_extent() {
    let dir = NativeScratch::create().unwrap();
    let src = dir.join("view.tr");
    fs::write(
        &src,
        r#"use std::bytes
fn main() -> i64 {
    pool p = StackPool::fixed(64)
    let mut b = match Bytes::try_alloc(mut p, 11, 77) { Ok(v) => v, Err(_) => return 1 }
    let mut inner = match core::view(b, 1, 10) { Some(v) => v, None => return 2 }
    bytes::zeroize(mut inner)
    if core::octet(b, 0) != 77 || core::octet(b, 10) != 77 { return 3 }
    for i in 1..10 { if core::octet(b, i) != 0 { return 4 } }
    let mut empty = match core::view(b, 11, 11) { Some(v) => v, None => return 5 }
    bytes::zeroize(mut empty)
    0
}
"#,
    )
    .unwrap();
    for flags in [&["--release"][..], &["--backend", "cranelift"][..]] {
        let run = Command::new(env!("CARGO_BIN_EXE_trout"))
            .arg("run")
            .args(flags)
            .arg(&src)
            .env_remove("TROUT_STD_PATH")
            .output()
            .unwrap();
        assert!(
            run.status.success(),
            "{flags:?}: {}",
            String::from_utf8_lossy(&run.stderr)
        );
    }
}
