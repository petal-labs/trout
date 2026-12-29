mod wasm_support;

use std::fs;
use std::path::Path;
use std::process::Command;
use trout_check::TargetProfile;
use trout_llvm::NativeScratch;
use trout_mir::{interp::run_mir_main, lower_to_mir};

#[test]
fn toml_1_0_conformance_and_writer_round_trip() {
    let dir = NativeScratch::create().unwrap();
    let fixtures = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/toml");
    let mut reference = Command::new(if cfg!(windows) { "python" } else { "python3" });
    reference.arg(fixtures.join("conformance.py"));
    for backend in ["cranelift", "llvm"] {
        let binary = dir
            .join(backend)
            .with_extension(std::env::consts::EXE_EXTENSION);
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_trout"));
        cmd.args(["build", "--bin", "--backend", backend]);
        if backend == "llvm" {
            cmd.arg("--release");
        }
        let output = cmd
            .arg("-o")
            .arg(&binary)
            .arg(fixtures.join("round_trip.tr"))
            .output()
            .unwrap();
        assert!(output.status.success(), "{backend}: {output:?}");
        reference.arg(binary);
    }
    let output = reference.output().unwrap();
    assert!(output.status.success(), "{output:?}");
}

#[test]
fn toml_lookup_temporals_errors_and_pool_boundaries() {
    let dir = NativeScratch::create().unwrap();
    fs::write(
        dir.join("trout.toml"),
        "[package]\nname=\"tomlcheck\"\nentry=\"main.tr\"\n",
    )
    .unwrap();
    fs::write(
        dir.join("main.tr"),
        include_str!("fixtures/toml/document.tr"),
    )
    .unwrap();
    let project = trout_check::resolve_project(&dir).unwrap();
    let files = project
        .files
        .into_iter()
        .map(|(_, _, ast)| ast)
        .collect::<Vec<_>>();
    let mir = lower_to_mir("tomlcheck", &files, &Default::default()).unwrap();
    let got = run_mir_main(&mir, 50_000_000).unwrap();
    assert_eq!(got.ret_i64, 0, "MIR");

    let mut commands = Vec::new();
    for backend in ["cranelift", "llvm"] {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_trout"));
        cmd.args(["run", "--backend", backend]);
        if backend == "llvm" {
            cmd.arg("--release");
        }
        commands.push((backend, cmd));
    }
    for target in [TargetProfile::WASM32_WASIP1, TargetProfile::WASM32_UNKNOWN] {
        if wasm_support::available(target) && wasm_support::runtime_available(target) {
            let mut cmd = Command::new(env!("CARGO_BIN_EXE_trout"));
            cmd.args(["run", "--target", target.triple]);
            commands.push((target.triple, cmd));
        }
    }
    for (target, mut cmd) in commands {
        let output = cmd.current_dir(&*dir).output().unwrap();
        assert!(output.status.success(), "{target}: {output:?}");
    }
}
