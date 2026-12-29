mod wasm_support;

use std::{
    fs,
    path::{Path, PathBuf},
    process::{Command, Output},
};
use trout_check::TargetProfile;
use trout_core::JsonVal;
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
fn recursion_forwarding_a_function_reference_runs() {
    // #209: forwarding `f` unchanged reuses one specialization instead of minting new ones.
    let target = TargetProfile::WASM32_WASIP1;
    if !wasm_support::available(target) {
        return;
    }
    let dir = NativeScratch::create().unwrap();
    let file = dir.join("count.tr");
    fs::write(
        &file,
        r#"fn double(x: i64) -> i64 {
    x * 2
}

fn count(n: i64, f: fn(i64) -> i64) -> i64 {
    if n <= 0 {
        return 0
    }
    f(n) + count(n - 1, f)
}

fn main() ! IO {
    println(count(10, double))
}
"#,
    )
    .unwrap();
    assert_stdout(target, &file, "110\n", 0);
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

#[test]
fn wall_clock_availability_follows_the_wasm_target() {
    let dir = NativeScratch::create().unwrap();
    let file = dir.join("time.tr");
    fs::write(
        &file,
        r#"use std::time
fn main() -> i64 ! Clock {
    match time::system_now() {
        Ok(t) => if t.secs > 0 && t.nanos < 1000000000 { 0 } else { 2 },
        Err(time::TimeUnavailable) => 1,
    }
}"#,
    )
    .unwrap();
    for (target, expected) in [
        (TargetProfile::WASM32_WASIP1, 0),
        (TargetProfile::WASM32_UNKNOWN, 1),
    ] {
        if wasm_support::available(target) && wasm_support::runtime_available(target) {
            assert_stdout(target, &file, "", expected);
        }
    }
}

#[test]
fn wasi_reads_host_supplied_environment_and_freestanding_reports_unsupported() {
    let wasi = TargetProfile::WASM32_WASIP1;
    let bare = TargetProfile::WASM32_UNKNOWN;
    let dir = NativeScratch::create().unwrap();
    let source = dir.join("env.tr");
    fs::write(
        &source,
        r#"use std::env
use std::io
fn main() -> i64 ! Env, IO {
    pool p = StackPool::fixed(512)
    if io::is_tty_stdin() || io::is_tty_stdout() || io::is_tty_stderr() { return 8 }
    let entries = match env::vars(mut p, 128) {
        Ok(v) => v, Err(env::Unsupported) => return 4, Err(_) => return 1,
    }
    for i in 0..entries.len {
        let (key, value) = match core::get(entries, i) { Some(pair) => pair, None => return 2 }
        if key.eq("TROUT_WASI") && value.eq("host=🐟") {
            return match env::vars(mut p, 1) { Err(env::EnvPoolFull) => 0, _ => 5 }
        }
    }
    3
}"#,
    )
    .unwrap();
    if wasm_support::available(bare) && wasm_support::runtime_available(bare) {
        assert_stdout(bare, &source, "", 4);
    }
    // The CLI runner starts guests with an empty environment. Supply one entry
    // via Node's Preview 1 host so the guest must decode both of its strings.
    if !wasm_support::available(wasi) || !wasm_support::available(bare) {
        return;
    }
    let guest = dir.join("env.wasm");
    let build = Command::new(env!("CARGO_BIN_EXE_trout"))
        .args(["build", "--bin", "--target", wasi.triple, "-o"])
        .arg(&guest)
        .arg(&source)
        .output()
        .unwrap();
    assert!(build.status.success(), "{build:?}");
    let run = Command::new("node")
        .args([
            "--no-warnings",
            "-e",
            r#"const {WASI} = require("node:wasi");
const {readFileSync} = require("node:fs");
const wasi = new WASI({version: "preview1", env: {TROUT_WASI: "host=🐟"}, returnOnExit: true});
const moduleBytes = readFileSync(process.argv[1]);
WebAssembly.instantiate(moduleBytes, {wasi_snapshot_preview1: wasi.wasiImport})
  .then(({instance}) => { process.exitCode = wasi.start(instance); })
  .catch(err => { console.error(err); process.exitCode = 1; });
"#,
        ])
        .arg(&guest)
        .output()
        .unwrap();
    assert!(run.status.success(), "{run:?}");
}
