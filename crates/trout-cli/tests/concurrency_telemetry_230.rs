//! Integration tests for opt-in scheduler and runtime telemetry (#230).
//!
//! Verifies:
//! 1. Telemetry is off by default and produces zero observable changes to stdout or sim traces.
//! 2. `TROUT_TELEMETRY_OUT` flushes reconciled JSON counters on native binary exit and sim replay.
//! 3. Logical simulation time and native wall time are strictly separated.
//! 4. Non-threaded programs spawn zero extra threads when telemetry is disabled or enabled.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use trout_core::JsonVal;

fn fixture(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures")
        .join(name)
}

fn parse_obj(text: &str) -> std::collections::BTreeMap<String, JsonVal> {
    match trout_lsp::json_rpc::parse_json(text).expect("valid telemetry JSON") {
        JsonVal::Object(map) => map,
        other => panic!("expected JSON object, got {other:?}"),
    }
}

fn as_int(map: &std::collections::BTreeMap<String, JsonVal>, key: &str) -> i128 {
    match map.get(key) {
        Some(JsonVal::Int(n)) => *n,
        other => panic!("expected integer field `{key}`, got {other:?}"),
    }
}

fn as_bool(map: &std::collections::BTreeMap<String, JsonVal>, key: &str) -> bool {
    match map.get(key) {
        Some(JsonVal::Bool(b)) => *b,
        other => panic!("expected bool field `{key}`, got {other:?}"),
    }
}

fn as_str<'a>(map: &'a std::collections::BTreeMap<String, JsonVal>, key: &str) -> &'a str {
    match map.get(key) {
        Some(JsonVal::Str(s)) => s.as_str(),
        other => panic!("expected string field `{key}`, got {other:?}"),
    }
}

#[test]
fn native_binary_flushes_reconciled_telemetry_with_no_extra_threads() {
    let dir = trout_llvm::NativeScratch::create().unwrap();
    let exe = dir.join("channels_bin");
    let build = Command::new(env!("CARGO_BIN_EXE_trout"))
        .env("TROUT_CACHE_DIR", dir.join("cache"))
        .args(["build", "--bin", "--backend", "cranelift", "-o"])
        .arg(&exe)
        .arg(fixture("channels.tr"))
        .output()
        .unwrap();
    assert!(
        build.status.success(),
        "build failed: {}",
        String::from_utf8_lossy(&build.stderr)
    );

    let off = Command::new(&exe)
        .env_remove("TROUT_TELEMETRY_OUT")
        .output()
        .unwrap();
    assert!(off.status.success(), "{off:?}");

    let tel_path = dir.join("native_telemetry.json");
    let on = Command::new(&exe)
        .env("TROUT_TELEMETRY_OUT", &tel_path)
        .output()
        .unwrap();
    assert!(on.status.success(), "{on:?}");
    assert_eq!(off.stdout, on.stdout);
    assert_eq!(off.stderr, on.stderr);

    let raw = fs::read_to_string(&tel_path).expect("telemetry file written on exit");
    let obj = parse_obj(&raw);
    assert_eq!(as_int(&obj, "schema_version"), 1);
    assert!(as_bool(&obj, "enabled"));
    assert!(as_bool(&obj, "reconciled"));
    assert_eq!(as_str(&obj, "time_domain"), "native");
    assert!(as_int(&obj, "tasks_admitted") > 0);
    assert_eq!(as_int(&obj, "live_tasks"), 0);
    assert_eq!(as_int(&obj, "live_scopes"), 0);
    assert_eq!(as_int(&obj, "outstanding_io_current"), 0);
    assert_eq!(as_int(&obj, "handles_live"), 0);
    assert_eq!(
        as_int(&obj, "tasks_admitted"),
        as_int(&obj, "slots_reclaimed")
    );
    assert!(as_int(&obj, "cancellations_requested") > 0);
    assert_eq!(
        as_int(&obj, "cancellations_requested"),
        as_int(&obj, "cancellations_acked")
    );
    assert!(as_int(&obj, "wakeups") > 0);
    assert!(as_int(&obj, "poll_count") > 0);
    assert_eq!(
        as_int(&obj, "threads_spawned"),
        0,
        "non-threaded async program must not spawn threads"
    );
    let JsonVal::Object(sim_time) = &obj["sim_time"] else {
        panic!("missing sim_time")
    };
    assert_eq!(
        as_int(sim_time, "elapsed_ns"),
        0,
        "native run must keep sim_time zero"
    );
    let JsonVal::Object(wall_time) = &obj["wall_time"] else {
        panic!("missing wall_time")
    };
    assert!(as_int(wall_time, "elapsed_ns") > 0);
}

#[test]
fn sim_test_trace_is_identical_with_telemetry_enabled_and_separates_time_domains() {
    let dir = trout_llvm::NativeScratch::create().unwrap();
    let run_sim = |tel_path: Option<&Path>| {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_trout"));
        cmd.env("TROUT_CACHE_DIR", dir.join("cache"))
            .args([
                "test",
                "--json",
                "--trace",
                "--backend",
                "cranelift",
                "--seed",
                "17",
            ])
            .arg(fixture("channels.tr"));
        if let Some(p) = tel_path {
            cmd.env("TROUT_TELEMETRY_OUT", p);
        } else {
            cmd.env_remove("TROUT_TELEMETRY_OUT");
        }
        cmd.output().unwrap()
    };

    let off = run_sim(None);
    assert!(off.status.success(), "{off:?}");
    let tel_path = dir.join("sim_telemetry.json");
    let on = run_sim(Some(&tel_path));
    assert!(on.status.success(), "{on:?}");

    let off_report = parse_obj(std::str::from_utf8(&off.stdout).unwrap());
    let on_report = parse_obj(std::str::from_utf8(&on.stdout).unwrap());
    let extract_traces = |report: &std::collections::BTreeMap<String, JsonVal>| {
        let JsonVal::Array(tests) = &report["tests"] else {
            panic!("missing tests array")
        };
        tests
            .iter()
            .map(|t| {
                let JsonVal::Object(m) = t else {
                    panic!("expected test object")
                };
                (
                    as_str(m, "name").to_owned(),
                    as_str(m, "status").to_owned(),
                    as_bool(m, "deterministic"),
                    as_int(m, "elapsed_virtual_ms"),
                    m["trace"].to_pretty_string(),
                )
            })
            .collect::<Vec<_>>()
    };
    assert_eq!(
        extract_traces(&off_report),
        extract_traces(&on_report),
        "enabling telemetry must not change deterministic simulation traces"
    );

    let raw = fs::read_to_string(&tel_path).expect("sim telemetry JSON written");
    let obj = parse_obj(&raw);
    assert_eq!(as_str(&obj, "time_domain"), "sim");
    assert!(as_bool(&obj, "reconciled"));
    assert_eq!(as_int(&obj, "live_tasks"), 0);
    assert_eq!(as_int(&obj, "handles_live"), 0);
    let JsonVal::Object(wall_time) = &obj["wall_time"] else {
        panic!("missing wall_time")
    };
    assert_eq!(
        as_int(wall_time, "elapsed_ns"),
        0,
        "sim run must keep wall_time strictly zero"
    );
}

#[test]
fn scoped_threads_telemetry_tracks_workers_and_handles() {
    let dir = trout_llvm::NativeScratch::create().unwrap();
    let exe = dir.join("threads_bin");
    let build = Command::new(env!("CARGO_BIN_EXE_trout"))
        .env("TROUT_CACHE_DIR", dir.join("cache"))
        .args(["build", "--bin", "--backend", "cranelift", "-o"])
        .arg(&exe)
        .arg(fixture("scoped_threads.tr"))
        .output()
        .unwrap();
    assert!(
        build.status.success(),
        "build failed: {}",
        String::from_utf8_lossy(&build.stderr)
    );

    let tel_path = dir.join("threads_telemetry.json");
    let out = Command::new(&exe)
        .env("TROUT_TELEMETRY_OUT", &tel_path)
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");

    let obj = parse_obj(&fs::read_to_string(&tel_path).unwrap());
    assert!(as_int(&obj, "thread_scopes_started") >= 4);
    assert_eq!(
        as_int(&obj, "thread_scopes_started"),
        as_int(&obj, "thread_scopes_completed")
    );
    assert!(as_int(&obj, "threads_spawned") >= 4);
    assert_eq!(as_int(&obj, "threads_live"), 0);
    assert_eq!(as_int(&obj, "threads_peak"), 2);
    assert_eq!(as_int(&obj, "handles_live"), 0);
    assert!(as_int(&obj, "handles_acquired") > 0);
    assert_eq!(
        as_int(&obj, "handles_acquired"),
        as_int(&obj, "handles_released")
    );
}
