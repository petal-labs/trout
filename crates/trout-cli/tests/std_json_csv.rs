use std::{fs, process::Command};
use trout_check::TargetProfile;
use trout_llvm::NativeScratch;
use trout_mir::{interp::run_mir_main, lower_to_mir};
mod wasm_support;

#[test]
fn json_pointer_merge_pretty_lines_and_csv_records_match_on_all_backends() {
    let dir = NativeScratch::create().unwrap();
    fs::write(
        dir.join("trout.toml"),
        "[package]\nname=\"formats\"\nentry=\"main.tr\"\n",
    )
    .unwrap();
    fs::write(dir.join("main.tr"), include_str!("fixtures/json_csv.tr")).unwrap();
    let project = trout_check::resolve_project(&dir).unwrap();
    let files = project
        .files
        .into_iter()
        .map(|(_, _, ast)| ast)
        .collect::<Vec<_>>();
    let mir = lower_to_mir("formats", &files, &Default::default()).unwrap();
    assert_eq!(run_mir_main(&mir, 20_000_000).unwrap().ret_i64, 0, "MIR");
    for backend in ["cranelift", "llvm"] {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_trout"));
        cmd.current_dir(&*dir).args(["run", "--backend", backend]);
        if backend == "llvm" {
            cmd.arg("--release");
        }
        let output = cmd.output().unwrap();
        assert_eq!(output.status.code(), Some(0), "{backend}: {output:?}");
    }
    for target in [TargetProfile::WASM32_WASIP1, TargetProfile::WASM32_UNKNOWN] {
        if wasm_support::available(target) && wasm_support::runtime_available(target) {
            let output = Command::new(env!("CARGO_BIN_EXE_trout"))
                .current_dir(&*dir)
                .args(["run", "--target", target.triple])
                .output()
                .unwrap();
            assert_eq!(
                output.status.code(),
                Some(0),
                "{}: {output:?}",
                target.triple
            );
        }
    }
}

#[test]
fn freezing_a_json_writer_requires_exclusive_ownership() {
    let dir = NativeScratch::create().unwrap();
    let file = dir.join("alias.tr");
    for body in [
        "let other=w let _=w.into_str()",
        "let text=w.into_str() let _=w.write_null()",
    ] {
        let source = format!(
            "use std::json as j\nfn bad() {{ pool p=StackPool::fixed(128) let mut w=match j::writer_pretty(mut p,64,2) {{Ok(v)=>v,Err(_)=>return}} {body} }}"
        );
        fs::write(&file, source).unwrap();
        let output = Command::new(env!("CARGO_BIN_EXE_trout"))
            .arg("check")
            .arg(&file)
            .output()
            .unwrap();
        assert!(
            !output.status.success() && String::from_utf8_lossy(&output.stderr).contains("E0320"),
            "{output:?}"
        );
    }
}
