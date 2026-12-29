//! Linker dead-stripping regression suite (Issue #50):
//!
//! Verifies that standalone executables linked via `trout_llvm::link_native` enable
//! section dead-stripping (`-Wl,--gc-sections` on Linux ELF, `-Wl,-dead_strip` on macOS
//! Mach-O, /OPT:REF on Windows COFF) across Cranelift, LLVM `-O3`, and LLVM ThinLTO:
//! 1. A minimal `IO`-only `println(9)` binary runs cleanly (exit 0, stdout `9\n`).
//! 2. Unused simulator/async runtime symbols (`trout_rt_sim_run`, `trout_rt_drive_sim`,
//!    `trout_rt_drive_os`, `trout_rt_print_sim_trace`, `SimRuntime`) are stripped out.
//! 3. Stripped binary size remains well below the pre-GC 1.52 MB regression ceiling.
//! 4. A `@sim_test`-style C runner that references `trout_rt_sim_run` keeps it intact.

use std::collections::BTreeMap;
use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use trout_check::TargetProfile;
use trout_cranelift::compile_mir_to_object;
use trout_llvm::{
    LinkInputs, LtoMode, NativeEntry, NativeScratch, compile_entry_object_for_target,
    compile_mir_to_o3_object_with_lto, link_native,
};
use trout_mir::lower_to_mir;
use trout_syntax::parse_source;

const ENTRY_C: &str = include_str!("../../trout-rt-abi/entry.c");

/// Ceiling well below the ~1.52 MB pre-dead-stripping stripped size while leaving
/// ample headroom for Linux/macOS toolchain differences (typical stripped size ~333 KB).
const MAX_STRIPPED_PRINT_BIN_BYTES: u64 = 800 * 1024;

const MINIMAL_PRINT_SRC: &str = r#"
fn main() -> i64 ! IO {
    println(9)
    0
}
"#;

const SIM_RUNNER_C: &str = r#"
#include <stdint.h>

typedef struct {
    int64_t passed, deterministic;
    uint64_t elapsed_ms;
} TroutReplayResult;

extern TroutReplayResult trout_rt_sim_run(uint64_t seed, int64_t (*test)(void));
extern int64_t trout_main(void);

static int64_t sim_case(void) {
    return trout_main();
}

int main(void) {
    TroutReplayResult r = trout_rt_sim_run(UINT64_C(42), sim_case);
    return (r.passed && r.deterministic) ? 0 : 1;
}
"#;

fn repo_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .parent()
        .unwrap()
        .to_path_buf()
}

fn build_release_runtime_archive(scratch: &Path) -> (Vec<u8>, String) {
    let rt_target = scratch.join("rt_target");
    let libs_file = scratch.join("native-libs.txt");
    let manifest = repo_root().join("crates/trout-rt-abi/Cargo.toml");
    let cargo = env::var_os("CARGO").unwrap_or_else(|| "cargo".into());

    let out = Command::new(cargo)
        .args([
            "rustc",
            "--manifest-path",
            manifest.to_str().unwrap(),
            "--locked",
            "--offline",
            "--profile",
            "runtime",
            "--target-dir",
        ])
        .arg(&rt_target)
        .args(["--", "--print"])
        .arg(format!("native-static-libs={}", libs_file.display()))
        // Match crates/trout-cli/build.rs so `cargo llvm-cov` runs do not instrument the archive.
        .env("CARGO_ENCODED_RUSTFLAGS", "-Cinstrument-coverage=off")
        .env_remove("RUSTC_WRAPPER")
        .env_remove("RUSTFLAGS")
        .env_remove("RUSTC_WORKSPACE_WRAPPER")
        .output()
        .expect("invoke cargo rustc for trout-rt-abi");
    assert!(
        out.status.success(),
        "failed building runtime archive:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );

    let archive = fs::read(rt_target.join("runtime").join(if cfg!(windows) {
        "trout_rt.lib"
    } else {
        "libtrout_rt.a"
    }))
    .expect("read runtime archive");
    let link_libs = fs::read_to_string(&libs_file)
        .expect("read native-static-libs")
        .trim()
        .to_string();
    (archive, link_libs)
}

fn read_nm_symbols(bin: &Path) -> String {
    let out = Command::new(if cfg!(windows) { "llvm-nm" } else { "nm" })
        .arg(bin)
        .output()
        .expect("invoke `nm` on linked binary");
    assert!(
        out.status.success(),
        "`nm` failed on {}:\n{}",
        bin.display(),
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).into_owned()
}

fn has_symbol(nm_output: &str, name: &str) -> bool {
    let prefixed = format!("_{name}");
    nm_output.lines().any(|line| {
        line.split_whitespace()
            .last()
            .is_some_and(|sym| sym == name || sym == prefixed)
    })
}

fn stripped_size(bin: &Path, stripped_copy: &Path) -> u64 {
    fs::copy(bin, stripped_copy).expect("copy binary before stripping");
    let out = Command::new(if cfg!(windows) { "llvm-strip" } else { "strip" })
        .arg(stripped_copy)
        .output()
        .expect("invoke `strip` on binary copy");
    assert!(
        out.status.success(),
        "`strip` failed on {}:\n{}",
        stripped_copy.display(),
        String::from_utf8_lossy(&out.stderr)
    );
    fs::metadata(stripped_copy)
        .expect("stat stripped binary")
        .len()
}

#[test]
fn standalone_println_binary_dead_strips_unused_runtime_and_preserves_sim_when_referenced() {
    let scratch = NativeScratch::create().expect("create scratch dir");
    let host = TargetProfile::host().expect("supported native host");
    let (runtime_archive, link_libs) = build_release_runtime_archive(&scratch);

    let ast = parse_source(MINIMAL_PRINT_SRC).expect("parse minimal print program");
    let mir = lower_to_mir("minimal_print", &[ast], &BTreeMap::new()).expect("lower MIR");
    let entry_obj = compile_entry_object_for_target(ENTRY_C, false, host, &scratch)
        .expect("compile entry object");

    let cl_obj = compile_mir_to_object(&mir)
        .expect("Cranelift compile")
        .object_bytes;
    let llvm_o3_obj = compile_mir_to_o3_object_with_lto(&mir, &scratch, LtoMode::None)
        .expect("LLVM -O3 compile")
        .object_bytes;
    let llvm_thin_obj = compile_mir_to_o3_object_with_lto(&mir, &scratch, LtoMode::Thin)
        .expect("LLVM ThinLTO compile")
        .object_bytes;

    let modes = [
        ("cranelift", cl_obj.as_slice(), LtoMode::None, "-O0"),
        ("llvm_o3", llvm_o3_obj.as_slice(), LtoMode::None, "-O3"),
        (
            "llvm_thinlto",
            llvm_thin_obj.as_slice(),
            LtoMode::Thin,
            "-O3",
        ),
    ];

    for (label, obj, lto, opt) in modes {
        let bin = scratch.join(format!("print9_{label}{}", env::consts::EXE_SUFFIX));
        let link_dir = scratch.join(format!("link_{label}"));
        link_native(
            LinkInputs {
                entry: NativeEntry::Object(&entry_obj),
                object: obj,
                runtime: Some((&runtime_archive, link_libs.as_str())),
                runtime_archive: None,
                strip: false,
            },
            lto,
            opt,
            &bin,
            &link_dir,
        )
        .unwrap_or_else(|e| panic!("{label} link failed: {e}"));

        // Execute the linked binary BEFORE stripping (safe on macOS arm64 ad-hoc signing).
        let run = Command::new(&bin)
            .output()
            .unwrap_or_else(|e| panic!("failed running {label} binary: {e}"));
        assert!(
            run.status.success(),
            "{label} exited with {:?}: {}",
            run.status,
            String::from_utf8_lossy(&run.stderr)
        );
        assert_eq!(
            String::from_utf8(run.stdout).unwrap(),
            "9\n",
            "{label} produced wrong stdout"
        );
        // The C entry bypasses Rust's SIGPIPE setup. Scalar println reports a
        // write failure with exit status 1 even when the reader is already gone.
        let (reader, writer) = std::io::pipe().unwrap();
        drop(reader);
        let closed = Command::new(&bin).stdout(writer).status().unwrap();
        assert_eq!(closed.code(), Some(1), "{label} writing to a closed pipe");

        let nm_out = read_nm_symbols(&bin);
        assert!(
            has_symbol(&nm_out, "trout_rt_print_i64"),
            "{label}: expected required symbol `trout_rt_print_i64` to be linked"
        );
        for unused in [
            "trout_rt_sim_run",
            "trout_rt_drive_sim",
            "trout_rt_drive_os",
            "trout_rt_print_sim_trace",
        ] {
            assert!(
                !has_symbol(&nm_out, unused),
                "{label}: expected unused runtime symbol `{unused}` to be dead-stripped"
            );
        }
        for unused in ["SimRuntime", "rustls", "aws_lc_"] {
            assert!(
                !nm_out.contains(unused),
                "{label}: found unused {unused} symbols in the print-only binary"
            );
        }

        let stripped_bytes = stripped_size(&bin, &scratch.join(format!("print9_{label}.stripped")));
        assert!(
            stripped_bytes < MAX_STRIPPED_PRINT_BIN_BYTES,
            "{label}: stripped binary size {stripped_bytes} bytes exceeded ceiling {MAX_STRIPPED_PRINT_BIN_BYTES} bytes"
        );
    }

    // Confirm a `@sim_test`-style C runner referencing `trout_rt_sim_run` keeps simulator hooks intact.
    let sim_bin = scratch.join(format!("sim_runner{}", env::consts::EXE_SUFFIX));
    link_native(
        LinkInputs {
            entry: NativeEntry::C(SIM_RUNNER_C),
            object: &llvm_o3_obj,
            runtime: Some((&runtime_archive, link_libs.as_str())),
            runtime_archive: None,
            strip: false,
        },
        LtoMode::None,
        "-O3",
        &sim_bin,
        &scratch.join("link_sim"),
    )
    .expect("link sim runner");

    let sim_nm = read_nm_symbols(&sim_bin);
    assert!(
        has_symbol(&sim_nm, "trout_rt_sim_run"),
        "expected referenced `trout_rt_sim_run` to be preserved by dead-stripping"
    );
    let sim_run = Command::new(&sim_bin).output().expect("run sim runner");
    assert!(
        sim_run.status.success(),
        "sim runner failed with {:?}: {}",
        sim_run.status,
        String::from_utf8_lossy(&sim_run.stderr)
    );
    // `trout_rt_sim_run` runs the callback twice to verify deterministic replay.
    assert_eq!(String::from_utf8(sim_run.stdout).unwrap(), "9\n9\n");
}
