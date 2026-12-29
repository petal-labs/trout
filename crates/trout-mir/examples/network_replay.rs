//! Execute checked-in Trout fixtures through MIR on hosts without a native linker.
use std::{env, path::Path, time::Instant};
use trout_mir::{interp::run_mir_fn_with_files, lower_to_mir_with_tests};
use trout_runtime::{SimRuntime, standard_io::FileTable};
use trout_syntax::{ast::TopItemKind, parse_source};

const ROOT: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../..");

fn replay(path: &str, run_main: bool) {
    let path = Path::new(ROOT).join(path);
    let files: Vec<_> = if path.is_dir() {
        trout_check::resolve_project(&path)
            .unwrap()
            .files
            .into_iter()
            .map(|(_, _, file)| file)
            .collect()
    } else {
        vec![parse_source(&std::fs::read_to_string(&path).unwrap()).unwrap()]
    };
    let name = path.file_stem().unwrap().to_str().unwrap();
    let mir = lower_to_mir_with_tests(name, &files, &Default::default()).unwrap();
    let mut tests = 0;
    for file in files.iter().filter(|file| file.std_module.is_none()) {
        for item in &file.items {
            let TopItemKind::Fn(decl) = &item.kind else {
                continue;
            };
            if !item.attrs.iter().any(|a| a.name == "sim_test") {
                continue;
            }
            let symbol = format!("trout_{}", decl.sig.name);
            for seed in [42, 91] {
                println!("{name} {symbol} seed={seed}");
                let run = || {
                    let mut runtime = SimRuntime::seeded(seed);
                    runtime.enable_telemetry(true);
                    let output =
                        run_mir_fn_with_files(&mir, &symbol, &[], 20_000_000, runtime.files_mut())
                            .unwrap();
                    assert_eq!(output.ret_i64, 0);
                    assert_eq!(runtime.files_mut().active(), 0);
                    let stats = runtime.telemetry_snapshot();
                    assert!(stats.is_reconciled());
                    assert_eq!(stats.outstanding_io_current, 0);
                    assert_eq!(stats.reactor_polls, 0);
                    (output, runtime.now_ms(), runtime.service_trace().to_owned())
                };
                assert_eq!(run(), run());
            }
            tests += 1;
        }
    }
    assert!(tests > 0);
    if run_main {
        let mut files = FileTable::default();
        files.enable_telemetry(true);
        let start = Instant::now();
        let out = run_mir_fn_with_files(&mir, "trout_main", &[], 50_000_000, &mut files).unwrap();
        let elapsed = start.elapsed();
        let stats = files.telemetry_snapshot();
        assert_eq!(out.ret_i64, 0, "{name}");
        assert_eq!(files.active(), 0);
        assert_eq!(stats.outstanding_io_current, 0);
        assert!(stats.is_reconciled());
        println!(
            "host {name} us={} peak_handles={} polls={} {}",
            elapsed.as_micros(),
            stats.handles_peak,
            stats.reactor_polls,
            String::from_utf8_lossy(&out.stdout_bytes).trim()
        );
    }
}

fn main() {
    // Debug builds recursively lower the standard library. Give the fixture
    // driver the same stack budget on Windows and Unix, independent of the
    // executable's platform-specific initial stack.
    std::thread::Builder::new()
        .name("network-replay".into())
        .stack_size(16 * 1024 * 1024)
        .spawn(run)
        .unwrap()
        .join()
        .unwrap();
}

fn run() {
    if let Ok(workload) = env::var("TROUT_NETWORK_WORKLOAD") {
        let path = match workload.as_str() {
            "spawn_completions" | "channel_pingpong" | "timers_loop" | "cancel_teardown"
            | "idle_sockets" => format!("benchmarks/concurrency/{workload}.tr"),
            _ => panic!("unknown workload"),
        };
        replay(&path, true);
        return;
    }
    replay("examples/apps/sim_client", true);
    replay("crates/trout-cli/tests/fixtures/scope.tr", true);
    replay("crates/trout-cli/tests/fixtures/channels.tr", true);
    replay("crates/trout-cli/tests/fixtures/network.tr", false);
    replay("examples/runnable/dynamic_task_group.tr", true);
    replay("crates/trout-cli/tests/fixtures/scoped_threads.tr", false);
}
