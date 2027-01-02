use std::collections::BTreeMap;
use std::fs;
use std::path::PathBuf;
use std::process::{Command, Output};
use trout_mir::{interp::run_mir_main, lower_to_mir};
use trout_syntax::parse_source;

const LINUX: &str = "x86_64-unknown-linux-gnu";
const AARCH64_LINUX: &str = "aarch64-unknown-linux-gnu";
const WINDOWS: &str = "x86_64-pc-windows-msvc";
const MAC: &str = "aarch64-apple-darwin";

fn trout() -> Command {
    Command::new(env!("CARGO_BIN_EXE_trout"))
}

fn success(output: Output) -> String {
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).unwrap()
}

fn scratch(name: &str) -> PathBuf {
    let path = std::env::temp_dir().join(format!("trout_{name}_{}", std::process::id()));
    fs::create_dir(&path).unwrap();
    path
}

#[test]
fn builds_all_native_object_formats_and_keeps_target_caches_separate() {
    let dir = scratch("target_objects");
    let src = dir.join("main.tr");
    let obj = dir.join("out.o");
    fs::write(&src, "fn main() -> i64 { 7 }\n").unwrap();
    for backend in ["cranelift", "llvm"] {
        for (target, warm) in [
            (LINUX, false),
            (MAC, false),
            (WINDOWS, false),
            (WINDOWS, true),
            (LINUX, true),
        ] {
            let report = success(
                trout()
                    .args([
                        "build",
                        "--json",
                        "--backend",
                        backend,
                        "--target",
                        target,
                        "--cache-dir",
                    ])
                    .arg(&dir)
                    .arg("-o")
                    .arg(&obj)
                    .arg(&src)
                    .output()
                    .unwrap(),
            );
            assert!(
                report.contains(&format!("\"object_cache_hit\": {warm}")),
                "{report}"
            );
            let bytes = fs::read(&obj).unwrap();
            if target == WINDOWS {
                assert_eq!(&bytes[..2], &0x8664u16.to_le_bytes());
            } else if target == MAC {
                assert_eq!(&bytes[..8], &[0xcf, 0xfa, 0xed, 0xfe, 12, 0, 0, 1]);
            } else {
                assert_eq!(&bytes[..6], b"\x7fELF\x02\x01");
                assert_eq!(&bytes[18..20], &62u16.to_le_bytes());
            }
            let ir = success(
                trout()
                    .args([
                        "build",
                        "--target",
                        target,
                        "--backend",
                        backend,
                        "--emit-ir",
                        "--cache-dir",
                    ])
                    .arg(&dir)
                    .arg(&src)
                    .output()
                    .unwrap(),
            );
            assert!(ir.contains("trout_main"), "{ir}");
            if backend == "llvm" {
                assert!(
                    ir.contains(&format!("target triple = \"{target}\"")),
                    "{ir}"
                );
                let mangling = match target {
                    MAC => "o",
                    WINDOWS => "w",
                    _ => "e",
                };
                assert!(
                    ir.contains(&format!("target datalayout = \"e-m:{mangling}-")),
                    "{ir}"
                );
            }
        }
    }
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn rejects_unknown_targets_and_foreign_binary_links_before_emission() {
    let foreign = if cfg!(target_os = "macos") {
        LINUX
    } else {
        MAC
    };
    for (args, expected) in [
        (vec!["--target"], "requires"),
        (
            vec!["--target", "some-unknown-target"],
            "unsupported target",
        ),
        #[cfg(not(windows))]
        (
            vec!["--target", WINDOWS, "--bin"],
            "Windows executable linking",
        ),
        (vec!["--target", foreign, "--bin"], "link"),
    ] {
        let out = trout().arg("build").args(args).output().unwrap();
        let error = String::from_utf8_lossy(&out.stderr);
        assert!(!out.status.success() && error.contains(expected), "{error}");
    }
}

#[test]
fn large_native_stack_pool_matches_interpreter_including_thin_lto() {
    let dir = scratch("large_frame");
    let src = dir.join("pool.tr");
    let program = include_str!("fixtures/large_pool.tr");
    fs::write(&src, program).unwrap();
    let ast = parse_source(program).unwrap();
    let mir = lower_to_mir("pool", &[ast], &BTreeMap::new()).unwrap();
    let reference = run_mir_main(&mir, 500_000).unwrap();
    assert_eq!(reference.stdout, ["234", "ok"]);
    let bin = dir
        .join("large")
        .with_extension(std::env::consts::EXE_EXTENSION);
    for flags in [vec![], vec!["--release"], vec!["--release", "--lto=thin"]] {
        success(
            trout()
                .args(["build", "--bin"])
                .args(flags)
                .arg("-o")
                .arg(&bin)
                .arg(&src)
                .output()
                .unwrap(),
        );
        #[cfg(target_os = "macos")]
        {
            let symbols = success(Command::new("nm").arg("-u").arg(&bin).output().unwrap());
            assert!(
                symbols
                    .lines()
                    .any(|line| line.trim() == "___chkstk_darwin"),
                "{symbols}"
            );
        }
        let native = Command::new(&bin).output().unwrap();
        assert_eq!(native.status.code(), Some(reference.ret_i64 as i32));
        assert_eq!(native.stdout, b"234\nok\n");
    }
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn arm64_large_frame_objects_call_the_darwin_probe() {
    let dir = scratch("darwin_probe");
    let obj = dir.join("large.o");
    let src = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/large_pool.tr");
    let symbol = "_trout_rt_probe_stack";
    for backend in ["llvm", "cranelift"] {
        success(
            trout()
                .args(["build", "--target", MAC, "--backend", backend, "-o"])
                .arg(&obj)
                .arg(&src)
                .output()
                .unwrap(),
        );
        let object = fs::read(&obj).unwrap();
        assert!(
            object.windows(symbol.len()).any(|w| w == symbol.as_bytes()),
            "{backend} omitted {symbol}"
        );
    }
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn aarch64_linux_objects_are_elf_aarch64() {
    let dir = scratch("aarch64_linux_objects");
    let src = dir.join("main.tr");
    let obj = dir.join("out.o");
    fs::write(&src, "fn main() -> i64 { 7 }\n").unwrap();
    for backend in ["cranelift", "llvm"] {
        success(
            trout()
                .args([
                    "build",
                    "--target",
                    AARCH64_LINUX,
                    "--backend",
                    backend,
                    "-o",
                ])
                .arg(&obj)
                .arg(&src)
                .output()
                .unwrap(),
        );
        let bytes = fs::read(&obj).unwrap();
        assert_eq!(&bytes[0..4], b"\x7fELF", "{backend} object is not ELF");
        let machine = u16::from_le_bytes([bytes[18], bytes[19]]);
        assert_eq!(machine, 183, "{backend} e_machine is not EM_AARCH64");
    }
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn parallel_llvm_compilations_can_share_a_scratch_directory() {
    let dir = scratch("parallel_targets");
    let ast = parse_source("fn main() -> i64 { 7 }\n").unwrap();
    let mir = lower_to_mir("shared", &[ast], &BTreeMap::new()).unwrap();
    std::thread::scope(|scope| {
        let handles = [LINUX, MAC, LINUX, MAC].map(|triple| {
            let (mir, dir) = (&mir, &dir);
            scope.spawn(move || {
                let profile = trout_check::TargetProfile::for_triple(triple).unwrap();
                let art = trout_llvm::compile_mir_to_object_for_target(
                    mir,
                    dir,
                    trout_llvm::LtoMode::None,
                    profile,
                )
                .unwrap();
                let magic: &[u8] = if triple == LINUX {
                    b"\x7fELF"
                } else {
                    &[0xcf, 0xfa, 0xed, 0xfe]
                };
                assert!(
                    art.object_bytes.starts_with(magic),
                    "wrong object for {triple}"
                );
            })
        });
        for handle in handles {
            handle.join().unwrap();
        }
    });
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn strict_verification_switches_policy_in_a_shared_disk_cache() {
    let dir = scratch("target_proofs");
    let src = dir.join("verified.tr");
    fs::write(&src, "pub fn identity(x: i64) -> i64 ens ret == x { x }").unwrap();
    let windows = "x86_64-pc-windows-msvc";
    for (target, hits) in [
        (LINUX, 0),
        (LINUX, 1),
        (windows, 0),
        (windows, 1),
        (LINUX, 1),
    ] {
        let report = success(
            trout()
                .args([
                    "verify",
                    "--strict",
                    "--json",
                    "--target",
                    target,
                    "--cache-dir",
                ])
                .arg(&dir)
                .arg(&src)
                .output()
                .unwrap(),
        );
        assert!(report.contains("\"total_obligations\": 1"), "{report}");
        assert!(
            report.contains(&format!("\"disk_proof_hits\": {hits}")),
            "{report}"
        );
    }
    let baseline = dir.join("approved.spec");
    success(
        trout()
            .args(["spec", "lock", "--target", windows, "-o"])
            .arg(&baseline)
            .arg(&src)
            .output()
            .unwrap(),
    );
    assert!(
        fs::read_to_string(&baseline)
            .unwrap()
            .contains("llp64-ieee754-strict-v0.3")
    );
    for target in [windows, LINUX] {
        let out = trout()
            .current_dir(&dir)
            .args(["verify", "--strict", "--target", target, "--lock-baseline"])
            .arg(&baseline)
            .arg(&src)
            .output()
            .unwrap();
        assert_eq!(out.status.success(), target == windows);
        if target == LINUX {
            assert!(String::from_utf8_lossy(&out.stderr).contains("verifier policy changed"));
        }
    }
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn win64_interpreter_reference_and_unsupported_imports() {
    let program = include_str!("../../../ci/win64/shared.tr");
    let ast = parse_source(program).unwrap();
    let mir = lower_to_mir("shared", &[ast], &BTreeMap::new()).unwrap();
    let output = run_mir_main(&mir, 500_000).unwrap();
    assert_eq!(output.stdout, ["win64", "4294967301"]);
    assert_eq!(output.ret_i64, 37);
    let trap = trout_mir::interp::run_mir_fn(&mir, "trout_assertion", &[0], 500_000).unwrap_err();
    assert_eq!(trap.message, "trout_rt_trap(100)");
    for (sig, call) in [
        ("bad(p: Pair) -> i64", "bad(Pair { a: 1, b: 2.0 })"),
        ("bad(x: i64) -> Pair", "bad(1).a"),
    ] {
        let src = format!(
            "struct Pair {{ a: i64, b: f64 }}\ntrusted extern \"C\" {{ fn {sig} ! FFI }}\n\
             pub fn go() -> i64 ! FFI {{ {call} }}\n"
        );
        let ast = parse_source(&src).unwrap();
        let checked = trout_check::check_workspace(
            std::slice::from_ref(&ast),
            &[],
            trout_check::CheckOptions::default(),
        );
        assert!(
            checked.diagnostics.iter().any(|d| d.code == "E0329"),
            "{:?}",
            checked.diagnostics
        );
        let error = lower_to_mir("bad", &[ast], &BTreeMap::new()).unwrap_err();
        assert!(error.message.contains("scalar C ABI"), "{error}");
    }
}

#[test]
fn win64_llvm_preserves_verified_facts() {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../examples/prefix_sums");
    let dir = scratch("win64_verified");
    let ir = success(
        trout()
            .args([
                "build",
                "--target",
                WINDOWS,
                "--backend",
                "llvm",
                "--emit-ir",
                "-o",
            ])
            .arg(dir.join("verified.obj"))
            .arg(root.join("prefix.spec.tr"))
            .arg(root.join("prefix.tr"))
            .output()
            .unwrap(),
    );
    for fact in [
        "call void @llvm.assume",
        "ptr noalias %pool",
        "add nsw i64",
        "uwtable",
    ] {
        assert!(ir.contains(fact), "{fact}");
    }
    fs::remove_dir_all(dir).unwrap();
}
