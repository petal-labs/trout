mod wasm_support;

use std::{
    fs,
    path::{Path, PathBuf},
    process::{Command, Output},
};
use trout_check::TargetProfile;
use trout_kernel::JsonVal;
use trout_llvm::NativeScratch;
use trout_lsp::json_rpc::{json_obj_get, parse_json};

fn cli(command: &str, target: TargetProfile, file: &Path, flags: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_trout"))
        .args([command, "--target", target.triple, "--json"])
        .args(flags)
        .arg(file)
        .output()
        .unwrap()
}

fn report(out: &Output) -> JsonVal {
    parse_json(&String::from_utf8_lossy(&out.stdout)).unwrap_or_else(|error| {
        panic!(
            "{error}; status={} stdout={} stderr={}",
            out.status,
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        )
    })
}

fn assert_stdout(target: TargetProfile, source: &Path, expected: &str, exit_code: i32) {
    let out = cli("run", target, source, &[]);
    let json = report(&out);
    assert_eq!(out.status.code(), Some(exit_code), "{json:?}");
    for (field, expected) in [
        ("stdout", JsonVal::Str(expected.to_string())),
        ("stderr", JsonVal::Str(String::new())),
        ("exit_code", JsonVal::Int(exit_code.into())),
        ("backend", JsonVal::Str("llvm".into())),
        ("target", JsonVal::Str(target.triple.into())),
    ] {
        assert_eq!(json_obj_get(&json, field), Some(&expected), "{json:?}");
    }
    for field in ["compile_us", "run_us"] {
        assert!(matches!(json_obj_get(&json, field), Some(JsonVal::Int(n)) if *n > 0));
    }
}

#[test]
fn secure_entropy_and_tls_report_target_capabilities() {
    let source = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/tls/wasm.tr");
    for (target, expected) in [
        (TargetProfile::WASM32_WASIP1, "1\n"),
        (TargetProfile::WASM32_UNKNOWN, "0\n"),
    ] {
        if wasm_support::available(target) && wasm_support::runtime_available(target) {
            assert_stdout(target, &source, expected, 0);
        }
    }
}

#[test]
fn node_runner_handles_structs_slices_fixed_pools_and_exit_status() {
    let target = TargetProfile::WASM32_UNKNOWN;
    if !wasm_support::available(target) {
        return;
    }
    let krate = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    assert_stdout(
        target,
        &krate.join("../../examples/runnable/inventory.tr"),
        "inventory_ok\n3\n1\n11\n255\n-99\n",
        0,
    );
    let dir = NativeScratch::create().unwrap();
    let file = dir.join("exit.tr");
    fs::write(
        &file,
        r#"
fn main() -> i64 ! IO {
    pool p = StackPool::fixed(128)
    let mut xs = p.alloc_slice[i64](3, 21)
    xs[2] = xs[0] + xs[1]
    println(xs[2])
    let bytes = match Bytes::from_str(mut p, "fish") {
        Ok(b) => b,
        Err(_) => return 2,
    }
    println(bytes)
    println(123456.5)
    println(123457.5)
    println(0.00001)
    println(1000000.0)
    println(-0.0)
    263
}
"#,
    )
    .unwrap();
    assert_stdout(
        target,
        &file,
        "42\nfish\n123456\n123458\n1e-05\n1e+06\n-0\n",
        7,
    );
}

#[test]
fn tests_call_each_export_and_report_traps_independently() {
    let target = TargetProfile::WASM32_UNKNOWN;
    if !wasm_support::available(target) {
        return;
    }
    let dir = NativeScratch::create().unwrap();
    let file = dir.join("tests.tr");
    let pass = "@test\nfn good() { assert(true) }\n";
    fs::write(&file, pass).unwrap();
    let out = cli("test", target, &file, &[]);
    let json = report(&out);
    assert!(out.status.success(), "{json:?}");
    assert_eq!(json_obj_get(&json, "passed"), Some(&JsonVal::Int(1)));
    fs::write(
        &file,
        format!("{pass}\n@test\nfn bad() {{ assert(false) }}\n"),
    )
    .unwrap();
    let out = cli("test", target, &file, &[]);
    let json = report(&out);
    assert!(!out.status.success(), "{json:?}");
    assert_eq!(json_obj_get(&json, "passed"), Some(&JsonVal::Int(1)));
    assert_eq!(json_obj_get(&json, "failed"), Some(&JsonVal::Int(1)));
    let Some(JsonVal::Array(entries)) = json_obj_get(&json, "tests") else {
        panic!("{json:?}")
    };
    assert_eq!(
        json_obj_get(&entries[1], "name"),
        Some(&JsonVal::Str("bad".into()))
    );
    assert!(
        matches!(json_obj_get(&entries[1], "stderr"), Some(JsonVal::Str(message)) if message.contains("unreachable"))
    );
}

#[test]
fn rejects_explicit_cranelift_before_loading_sources_and_explains_freestanding_sim_tests() {
    let missing = Path::new("missing-wasm-program.tr");
    for command in ["run", "test"] {
        for target in [TargetProfile::WASM32_WASIP1, TargetProfile::WASM32_UNKNOWN] {
            let out = cli(
                command,
                target,
                missing,
                &["--backend", "cranelift", "--release"],
            );
            assert!(!out.status.success());
            assert!(String::from_utf8_lossy(&out.stderr).contains("use --backend llvm"));
        }
    }
    let dir = NativeScratch::create().unwrap();
    let file = dir.join("sim.tr");
    fs::write(&file, "@sim_test\nfn sim() { assert(true) }\n").unwrap();
    let out = cli("test", TargetProfile::WASM32_UNKNOWN, &file, &[]);
    assert!(!out.status.success());
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("@sim_test") && stderr.contains("wasm32-wasip1"),
        "{stderr}"
    );
}

#[test]
fn wasi_runs_commands_and_seeded_test_harnesses() {
    let target = TargetProfile::WASM32_WASIP1;
    if !wasm_support::available(target) {
        return;
    }
    let dir = NativeScratch::create().unwrap();
    let file = dir.join("wasi.tr");
    fs::write(&file, "fn main() -> i64 ! IO { println(\"WASI\")\n 9 }\n@test\nfn one() { assert(true) }\n@sim_test\nfn replay() { assert(true) }\n").unwrap();
    assert_stdout(target, &file, "WASI\n", 9);
    let out = cli("test", target, &file, &["--seed", "77", "--trace"]);
    let json = report(&out);
    assert!(out.status.success(), "{json:?}");
    assert_eq!(json_obj_get(&json, "passed"), Some(&JsonVal::Int(2)));
    let Some(JsonVal::Array(entries)) = json_obj_get(&json, "tests") else {
        panic!("{json:?}")
    };
    assert_eq!(
        json_obj_get(&entries[1], "seed"),
        Some(&JsonVal::Str("0x4d".into()))
    );
    assert_eq!(
        json_obj_get(&entries[1], "deterministic"),
        Some(&JsonVal::Bool(true))
    );
    assert!(matches!(
        json_obj_get(&entries[1], "trace"),
        Some(JsonVal::Array(_))
    ));
}
