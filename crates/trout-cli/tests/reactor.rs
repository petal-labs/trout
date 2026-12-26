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

#[test]
fn channels_and_races_replay_with_acknowledged_cleanup() {
    for seed in ["17", "291"] {
        let events = trace("cranelift", seed, "channels.tr");
        assert_eq!(events, trace("llvm", seed, "channels.tr"));
        assert!(events.contains("ChannelWaitSend") && events.contains("ChannelWaitRecv"));
        assert!(events.contains("channel.wake") && events.contains("channel.close"));
        let (before, after) = events.split_once("net.close 1 true").unwrap();
        assert!(
            before
                .rsplit_once("async.cancel 0")
                .unwrap()
                .1
                .contains("async.ack 0")
        );
        assert!(after.contains("async.reclaim"));
    }
}

#[test]
fn native_channels_and_races_run_on_both_backends() {
    for backend in ["cranelift", "llvm"] {
        let output = Command::new(env!("CARGO_BIN_EXE_trout"))
            .args(["run", "--backend", backend])
            .arg(fixture("channels.tr"))
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
    }
}

#[test]
fn channel_payloads_reject_escaping_views_and_linear_handles() {
    let dir = trout_llvm::NativeScratch::create().unwrap();
    let path = dir.join("messages.tr");
    let run = |source: &str| {
        std::fs::write(&path, source).unwrap();
        Command::new(env!("CARGO_BIN_EXE_trout"))
            .arg("run")
            .arg(&path)
            .output()
            .unwrap()
    };
    for (message, value) in [("Bytes", "value"), ("Packet", "Packet { bytes: value }")] {
        let source = format!(
            r#"
use std::channel
struct Packet {{ bytes: Bytes }}
fn main() {{
    pool outer = StackPool::fixed(1024)
    let mut tx = match channel::bounded[{message}](mut outer, 1) {{ Ok(v) => v, Err(_) => return }}
    {{
        pool shorter = StackPool::fixed(256)
        let value = match Bytes::from_str(mut shorter, "short") {{ Ok(v) => v, Err(_) => return }}
        let _ = tx.try_send({value})
    }}
    let _ = tx.try_recv()
}}"#
        );
        let out = run(&source);
        assert!(
            !out.status.success()
                && String::from_utf8_lossy(&out.stderr).contains("channel message"),
            "{out:?}"
        );
    }
    for ty in ["fs::File", "Option[net::TcpStream]", "Packet"] {
        let source = format!(
            r#"
use std::channel
use std::fs
use std::net
struct Packet {{ file: fs::File }}
fn main() {{
    pool p = StackPool::fixed(1024)
    let _ = channel::oneshot[{ty}](mut p)
}}"#
        );
        let out = run(&source);
        assert!(
            !out.status.success()
                && String::from_utf8_lossy(&out.stderr)
                    .contains("channel messages cannot contain linear handles"),
            "{out:?}"
        );
    }
}

#[test]
fn racing_callbacks_preserve_mutable_pool_exclusivity() {
    let dir = trout_llvm::NativeScratch::create().unwrap();
    let path = dir.join("callbacks.tr");
    let client = |command: &str, body: &str| {
        std::fs::write(
            &path,
            format!(
                r#"
use std::clock
fn number(mut p: @stack) -> i64 ! Alloc(p) {{
    match p.try_alloc_slice[i64](1, 1) {{ Ok(_) => 1, Err(_) => 0 }}
}}
fn forward[T, !E](a: fn() -> T ! E, b: fn() -> T ! E) -> T ! Async, E {{
    clock::race[T](a, b).await
}}
fn main() ! Async {{
    pool p = StackPool::fixed(1024)
    pool q = StackPool::fixed(1024)
    {body}
}}"#
            ),
        )
        .unwrap();
        Command::new(env!("CARGO_BIN_EXE_trout"))
            .arg(command)
            .arg(&path)
            .output()
            .unwrap()
    };
    for (command, body) in [
        (
            "check",
            "let _ = clock::race[i64](|| number(mut p), || number(mut p)).await",
        ),
        (
            "check",
            "let a = || number(mut p)\nlet b = || number(mut p)\nlet _ = clock::select[i64, i64](a, b).await",
        ),
        (
            "run",
            "let _ = forward[i64](|| number(mut p), || number(mut p)).await",
        ),
    ] {
        let out = client(command, body);
        let diagnostics = format!(
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(
            !out.status.success() && diagnostics.contains("E0305"),
            "{out:?}"
        );
    }
    let out = client(
        "run",
        "let _ = forward[i64](|| { let _ = number(mut p)\nnumber(mut p) }, || number(mut q)).await",
    );
    assert!(out.status.success(), "{out:?}");
}
