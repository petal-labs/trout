//! Exercise the same standard async operations through the shipped native test runner.
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

fn fixture(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures")
        .join(name)
}
fn invoke(backend: &str, seed: &str, name: &str) -> Output {
    Command::new(env!("CARGO_BIN_EXE_trout"))
        .args([
            "test",
            "--json",
            "--trace",
            "--backend",
            backend,
            "--seed",
            seed,
        ])
        .arg(fixture(name))
        .output()
        .unwrap()
}
fn trace(backend: &str, seed: &str, name: &str) -> String {
    let output = invoke(backend, seed, name);
    assert!(
        output.status.success(),
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    use trout_kernel::JsonVal;
    let JsonVal::Object(report) =
        trout_lsp::json_rpc::parse_json(std::str::from_utf8(&output.stdout).unwrap()).unwrap()
    else {
        panic!("invalid test report")
    };
    let JsonVal::Array(tests) = &report["tests"] else {
        panic!("missing tests")
    };
    let mut traces = Vec::new();
    for test in tests {
        let JsonVal::Object(fields) = test else {
            panic!("invalid test")
        };
        assert_eq!(fields["deterministic"], JsonVal::Bool(true));
        let JsonVal::Array(events) = &fields["trace"] else {
            panic!("missing simulator trace")
        };
        traces.push((
            fields["name"].to_pretty_string(),
            events
                .iter()
                .map(JsonVal::to_pretty_string)
                .collect::<Vec<_>>()
                .join("\n"),
        ));
    }
    traces.sort();
    traces
        .into_iter()
        .map(|(name, events)| format!("{name}\n{events}"))
        .collect::<Vec<_>>()
        .join("\n")
}
#[test]
fn compiled_clock_and_random_replay_on_both_backends() {
    let first = trace("cranelift", "91", "clock_rand.tr");
    assert_eq!(first, trace("llvm", "91", "clock_rand.tr"));
    assert_ne!(first, trace("llvm", "92", "clock_rand.tr"));
    assert!(first.contains("sleep") && first.contains("rand"));
}

#[test]
fn native_wall_clock_and_submillisecond_timer() {
    for backend in ["cranelift", "llvm"] {
        let out = Command::new(env!("CARGO_BIN_EXE_trout"))
            .args(["run", "--backend", backend])
            .arg(fixture("clock_rand.tr"))
            .output()
            .unwrap();
        assert!(out.status.success(), "{out:?}");
    }
}

#[test]
fn native_tcp_udp_and_fault_replay() {
    let events = trace("cranelift", "42", "network.tr");
    assert_eq!(events, trace("llvm", "42", "network.tr"));
    assert!(events.contains("net.recv") && events.contains("net.close"));
}

#[test]
fn structured_native_join_awaits_readiness_and_cancels_before_reclaim() {
    let events = trace("cranelift", "9", "scope.tr");
    assert_eq!(events, trace("llvm", "9", "scope.tr"));
    let (_, cancel) = events.split_once("async.cancel").unwrap();
    assert!(cancel.find("async.ack").unwrap() < cancel.find("async.reclaim").unwrap());
}

#[test]
fn os_runtime_native_scope_uses_ephemeral_loopback() {
    for backend in ["cranelift", "llvm"] {
        let output = Command::new(env!("CARGO_BIN_EXE_trout"))
            .args(["run", "--backend", backend])
            .arg(fixture("scope.tr"))
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
    }
}

#[test]
fn file_observations_are_interleaved_with_the_clock_trace() {
    let events = trace("cranelift", "42", "file_trace.tr");
    let (_, after_write) = events.split_once("fs.write").unwrap();
    let (_, after_time) = after_write.split_once("clock.now").unwrap();
    assert!(after_time.contains("fs.read"));
}

#[test]
fn text_trace_shows_the_seeded_events() {
    let out = Command::new(env!("CARGO_BIN_EXE_trout"))
        .args(["test", "--trace"])
        .arg(fixture("clock_rand.tr"))
        .output()
        .unwrap();
    assert!(out.status.success());
    assert!(
        String::from_utf8(out.stdout)
            .unwrap()
            .contains("clock.sleep")
    );
}

#[test]
fn subpool_sockets_close_in_reverse_acquisition_order() {
    let events = trace("cranelift", "1", "owners.tr");
    let (_, after) = events.split_once("net.close 3 true").unwrap();
    let (_, after) = after.split_once("net.close 2 true").unwrap();
    assert!(after.contains("net.close 1 true"));
}
