mod wasm_support;

use std::{fs, path::Path, process::Command};
use trout_check::TargetProfile;
use trout_llvm::NativeScratch;

fn run_vectors(source: &str) {
    let dir = NativeScratch::create().unwrap();
    let file = dir.join("main.tr");
    fs::write(&file, source).unwrap();
    fs::write(
        dir.join("trout.toml"),
        "[package]\nname = \"codecs\"\nentry = \"main.tr\"\n",
    )
    .unwrap();
    let project = trout_check::resolve_project(file.parent().unwrap()).unwrap();
    let files: Vec<_> = project.files.into_iter().map(|(_, _, ast)| ast).collect();
    let mir = trout_mir::lower_to_mir("codecs", &files, &Default::default()).unwrap();
    assert_eq!(
        trout_mir::interp::run_mir_main(&mir, 80_000_000)
            .unwrap()
            .ret_i64,
        0
    );
    for flags in [&["--backend", "cranelift"][..], &["--release"]] {
        let out = Command::new(env!("CARGO_BIN_EXE_trout"))
            .arg("test")
            .args(flags)
            .arg(&file)
            .output()
            .unwrap();
        assert!(out.status.success(), "{out:?}");
    }
    for target in [TargetProfile::WASM32_WASIP1, TargetProfile::WASM32_UNKNOWN] {
        if wasm_support::available(target) && wasm_support::runtime_available(target) {
            // Replay uses WASI. Freestanding runs the identical vector as an ordinary export.
            if target.is_freestanding_wasm() {
                fs::write(&file, source.replace("@sim_test", "@test")).unwrap();
            }
            let out = Command::new(env!("CARGO_BIN_EXE_trout"))
                .args(["test", "--target", target.triple])
                .arg(&file)
                .output()
                .unwrap();
            assert!(out.status.success(), "{out:?}");
        }
    }
}

#[test]
fn compression_reference_vectors_and_streams_across_targets() {
    run_vectors(include_str!("fixtures/compression.tr"));
}

#[test]
fn lz4_linked_blocks_checksums_and_boundaries_across_targets() {
    run_vectors(include_str!("fixtures/lz4_edges.tr"));
}

#[test]
fn linear_streams_cannot_be_copied_forged_or_used_after_close() {
    let dir = NativeScratch::create().unwrap();
    let source = dir.join("client.tr");
    for body in [
        "let a = compress::Encoder { stream: 0 }",
        "let id = core::compression_zstd_encode(mut p, \"\", 64)",
        "let id = core::compression_read",
        "let mut e = match compress::encoder(mut p, compress::Gzip, 64) { Ok(v) => v, Err(_) => return } let other = e e.close() other.close()",
        "let mut d = match compress::decoder(mut p, compress::Zstd, 64, 128) { Ok(v) => v, Err(_) => return } d.close() let _ = d.finish(mut p)",
    ] {
        fs::write(
            &source,
            format!("use std::compress\nfn main() {{ pool p = StackPool::fixed(1024) {body} }}"),
        )
        .unwrap();
        let result = Command::new(env!("CARGO_BIN_EXE_trout"))
            .arg("check")
            .arg(&source)
            .output()
            .unwrap();
        let diagnostic = String::from_utf8_lossy(&result.stderr);
        assert!(
            !result.status.success() && diagnostic.contains("E0320"),
            "{body}: {result:?}"
        );
    }
}

#[test]
fn reference_libraries_read_trout_output_and_generate_multiblock_input() {
    let dir = NativeScratch::create().unwrap();
    let fixtures = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures");
    let binary = dir
        .join("compress")
        .with_extension(std::env::consts::EXE_EXTENSION);
    let built = Command::new(env!("CARGO_BIN_EXE_trout"))
        .args(["build", "--bin", "--release", "-o"])
        .arg(&binary)
        .arg(fixtures.join("compression_pipe.tr"))
        .output()
        .unwrap();
    assert!(built.status.success(), "{built:?}");
    let run = Command::new(if cfg!(windows) { "python" } else { "python3" })
        .arg(fixtures.join("compression_reference.py"))
        .arg(binary)
        .output()
        .unwrap();
    assert!(run.status.success(), "{run:?}");
}
