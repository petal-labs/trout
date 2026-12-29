use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use trout_core::JsonVal;
use trout_lsp::json_rpc::{json_bool, json_int, json_obj_get, json_str, parse_json};

static COUNTER: AtomicU64 = AtomicU64::new(0);

fn trout_bin() -> &'static str {
    env!("CARGO_BIN_EXE_trout")
}

fn repo_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .parent()
        .unwrap()
        .to_path_buf()
}

fn fresh_temp_dir(label: &str) -> PathBuf {
    let n = COUNTER.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "trout_starter_apps_{label}_{}_{}",
        std::process::id(),
        n
    ));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

fn run_trout_in(cwd: &Path, args: &[&str]) -> std::process::Output {
    Command::new(trout_bin())
        .current_dir(cwd)
        .args(args)
        .output()
        .unwrap_or_else(|e| panic!("failed running trout {:?} in {}: {e}", args, cwd.display()))
}

fn assert_starter_app_core_gates(app_dir: &Path, app_name: &str, test_extra: &[&str]) -> String {
    assert!(
        app_dir.join("trout.toml").is_file(),
        "{app_name}: missing trout.toml"
    );
    assert!(
        app_dir.join("README.md").is_file(),
        "{app_name}: missing README.md"
    );

    // 1. Zero-flag `trout fmt --check` via CWD trout.toml auto-discovery
    let fmt = run_trout_in(app_dir, &["fmt", "--check"]);
    assert!(
        fmt.status.success(),
        "{app_name}: `trout fmt --check` failed:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&fmt.stdout),
        String::from_utf8_lossy(&fmt.stderr)
    );

    // 2. Zero-flag `trout verify --strict --json` (must prove >0 obligations with 0 refuted/unknown)
    let verify = run_trout_in(app_dir, &["verify", "--strict", "--json"]);
    assert!(
        verify.status.success(),
        "{app_name}: `trout verify --strict --json` failed:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&verify.stdout),
        String::from_utf8_lossy(&verify.stderr)
    );
    let parsed_v = parse_json(std::str::from_utf8(&verify.stdout).unwrap()).unwrap();
    assert_eq!(
        json_obj_get(&parsed_v, "verified").and_then(json_bool),
        Some(true),
        "{app_name}: expected verified=true"
    );
    assert!(
        json_obj_get(&parsed_v, "symbols_with_obligations")
            .and_then(json_int)
            .unwrap_or(0)
            > 0,
        "{app_name}: expected >0 symbols with formal obligations"
    );
    let JsonVal::Array(reports) = json_obj_get(&parsed_v, "reports").unwrap() else {
        panic!("{app_name}: expected reports array");
    };
    for rep in reports {
        let sym = json_obj_get(rep, "symbol").and_then(json_str).unwrap();
        let st = json_obj_get(rep, "status").and_then(json_str).unwrap();
        assert_eq!(
            st, "proven",
            "{app_name}: expected `{sym}` to be proven, got `{st}`"
        );
    }

    // 3. Zero-flag `trout test` on both Cranelift and LLVM `-O3` (`--release`)
    for backend_args in [vec!["test"], vec!["test", "--release"]] {
        let mut args = backend_args;
        args.extend_from_slice(test_extra);
        args.push("--json");
        let test = run_trout_in(app_dir, &args);
        assert!(
            test.status.success(),
            "{app_name}: `trout {:?}` failed:\nstdout:\n{}\nstderr:\n{}",
            args,
            String::from_utf8_lossy(&test.stdout),
            String::from_utf8_lossy(&test.stderr)
        );
        let parsed_t = parse_json(std::str::from_utf8(&test.stdout).unwrap()).unwrap();
        assert_eq!(
            json_obj_get(&parsed_t, "ok").and_then(json_bool),
            Some(true),
            "{app_name}: expected ok=true for `trout {:?}`",
            args
        );
    }

    // 4. Zero-flag `trout run` on bundled sample data
    let run = run_trout_in(app_dir, &["run"]);
    assert!(
        run.status.success(),
        "{app_name}: `trout run` failed:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&run.stdout),
        String::from_utf8_lossy(&run.stderr)
    );
    String::from_utf8(run.stdout).unwrap()
}

#[test]
fn starter_app_tgrep_verifies_tests_runs_and_handles_cli_flags() {
    let app_dir = repo_root().join("examples/apps/tgrep");
    let run_stdout = assert_starter_app_core_gates(&app_dir, "tgrep", &[]);
    assert!(
        run_stdout.contains("matches across") && run_stdout.contains("1 binary"),
        "unexpected tgrep default run output:\n{run_stdout}"
    );

    let tmp = fresh_temp_dir("tgrep");
    let bin = tmp
        .join("tgrep")
        .with_extension(std::env::consts::EXE_EXTENSION);
    let build = run_trout_in(
        &app_dir,
        &["build", "--bin", "--release", "-o", bin.to_str().unwrap()],
    );
    assert!(
        build.status.success(),
        "tgrep release build failed:\n{}",
        String::from_utf8_lossy(&build.stderr)
    );

    let out = Command::new(&bin)
        .current_dir(&app_dir)
        .args(["-i", "trout", "sample"])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "tgrep -i failed:\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("7 matches across 3 files"), "{stdout}");
    assert!(stdout.contains("1 binary"), "{stdout}");

    let _ = fs::remove_dir_all(&tmp);
}

#[test]
fn starter_app_tjson_verifies_tests_runs_and_emits_valid_json() {
    let app_dir = repo_root().join("examples/apps/tjson");
    let run_stdout = assert_starter_app_core_gates(&app_dir, "tjson", &[]);
    let parsed = parse_json(&run_stdout).expect("tjson stdout must be valid JSON");
    assert_eq!(json_obj_get(&parsed, "matched").and_then(json_int), Some(7));
    assert_eq!(
        json_obj_get(&parsed, "skipped_invalid").and_then(json_int),
        Some(2)
    );
    assert_eq!(
        json_obj_get(&parsed, "skipped_oversized").and_then(json_int),
        Some(1)
    );

    let tmp = fresh_temp_dir("tjson");
    let bin = tmp
        .join("tjson")
        .with_extension(std::env::consts::EXE_EXTENSION);
    let build = run_trout_in(
        &app_dir,
        &["build", "--bin", "--release", "-o", bin.to_str().unwrap()],
    );
    assert!(
        build.status.success(),
        "tjson release build failed:\n{}",
        String::from_utf8_lossy(&build.stderr)
    );

    // File filtering with --level error
    let filtered = Command::new(&bin)
        .current_dir(&app_dir)
        .args(["--file", "sample/events.jsonl", "--level", "error"])
        .output()
        .unwrap();
    assert!(filtered.status.success());
    let f_json = parse_json(std::str::from_utf8(&filtered.stdout).unwrap()).unwrap();
    assert_eq!(json_obj_get(&f_json, "matched").and_then(json_int), Some(3));
    assert_eq!(
        json_obj_get(&f_json, "skipped_oversized").and_then(json_int),
        Some(1)
    );

    // Stdin streaming via std::io::read_line
    let sample_bytes = fs::read(app_dir.join("sample/events.jsonl")).unwrap();
    let mut child = Command::new(&bin)
        .current_dir(&app_dir)
        .arg("--stdin")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(&sample_bytes)
        .unwrap();
    let stdin_out = child.wait_with_output().unwrap();
    assert!(
        stdin_out.status.success(),
        "tjson --stdin failed:\n{}",
        String::from_utf8_lossy(&stdin_out.stderr)
    );
    let s_json = parse_json(std::str::from_utf8(&stdin_out.stdout).unwrap()).unwrap();
    assert_eq!(json_obj_get(&s_json, "matched").and_then(json_int), Some(7));

    let _ = fs::remove_dir_all(&tmp);
}

#[test]
fn starter_app_imgfilter_verifies_tests_runs_and_writes_valid_ppm() {
    let app_dir = repo_root().join("examples/apps/imgfilter");
    let run_stdout = assert_starter_app_core_gates(&app_dir, "imgfilter", &[]);
    assert!(
        run_stdout.contains("PoolFull handled cleanly") && run_stdout.contains("sample/tiny.ppm"),
        "unexpected imgfilter default run output:\n{run_stdout}"
    );

    let tmp = fresh_temp_dir("imgfilter");
    let bin = tmp
        .join("imgfilter")
        .with_extension(std::env::consts::EXE_EXTENSION);
    let out_ppm = tmp.join("inverted.ppm");
    let build = run_trout_in(
        &app_dir,
        &["build", "--bin", "--release", "-o", bin.to_str().unwrap()],
    );
    assert!(
        build.status.success(),
        "imgfilter release build failed:\n{}",
        String::from_utf8_lossy(&build.stderr)
    );

    let out = Command::new(&bin)
        .current_dir(&app_dir)
        .args([
            "--mode",
            "invert",
            "--input",
            "sample/tiny.ppm",
            "--output",
            out_ppm.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "imgfilter CLI failed:\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let ppm_text = fs::read_to_string(&out_ppm).unwrap();
    assert!(ppm_text.starts_with("P3\n4 4\n255\n"), "{ppm_text}");
    assert!(ppm_text.contains("0 255 255"), "{ppm_text}");

    // Undersized budget fails gracefully with PoolFull
    let tiny_budget = Command::new(&bin)
        .current_dir(&app_dir)
        .args([
            "--mode",
            "invert",
            "--budget",
            "63",
            "--input",
            "sample/tiny.ppm",
            "--output",
            out_ppm.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(!tiny_budget.status.success());
    assert!(
        String::from_utf8_lossy(&tiny_budget.stderr).contains("PoolFull"),
        "expected PoolFull message on stderr, got: {}",
        String::from_utf8_lossy(&tiny_budget.stderr)
    );

    let _ = fs::remove_dir_all(&tmp);
}

#[test]
fn starter_app_sim_client_verifies_tests_with_deterministic_seed42_trace_and_runs() {
    let app_dir = repo_root().join("examples/apps/sim_client");
    let run_stdout =
        assert_starter_app_core_gates(&app_dir, "sim_client", &["--seed", "42", "--trace"]);
    assert!(
        run_stdout.contains("sim_client ok:"),
        "unexpected sim_client run output:\n{run_stdout}"
    );

    // Confirm seed 42 trace explicitly includes deterministic replay and cancellation/reclaim events.
    let trace_out = run_trout_in(&app_dir, &["test", "--seed", "42", "--trace", "--json"]);
    assert!(trace_out.status.success());
    let trace_str = String::from_utf8(trace_out.stdout).unwrap();
    assert!(trace_str.contains("async.cancel"), "{trace_str}");
    assert!(trace_str.contains("async.ack"), "{trace_str}");
    assert!(trace_str.contains("async.reclaim"), "{trace_str}");

    let tmp = fresh_temp_dir("sim_client");
    let bin = tmp
        .join("sim_client")
        .with_extension(std::env::consts::EXE_EXTENSION);
    let build = run_trout_in(
        &app_dir,
        &["build", "--bin", "--release", "-o", bin.to_str().unwrap()],
    );
    assert!(
        build.status.success(),
        "sim_client release build failed:\n{}",
        String::from_utf8_lossy(&build.stderr)
    );
    let run_bin = Command::new(&bin).current_dir(&app_dir).output().unwrap();
    assert!(
        run_bin.status.success(),
        "sim_client binary failed:\n{}",
        String::from_utf8_lossy(&run_bin.stderr)
    );
    assert!(
        String::from_utf8_lossy(&run_bin.stdout).contains("sim_client ok:"),
        "{}",
        String::from_utf8_lossy(&run_bin.stdout)
    );

    let _ = fs::remove_dir_all(&tmp);
}

#[test]
fn demo_artifacts_generator_check_emits_expected_verdicts_and_traces() {
    let root = repo_root();
    let tmp = fresh_temp_dir("demo_artifacts");
    let out_json = tmp.join("demos.json");

    let py = Command::new(if cfg!(windows) { "python" } else { "python3" })
        .current_dir(&root)
        .args([
            "ci/generate-demo-artifacts.py",
            "--check",
            "--trout",
            trout_bin(),
            "--out",
            out_json.to_str().unwrap(),
        ])
        .output()
        .expect("run ci/generate-demo-artifacts.py");
    assert!(
        py.status.success(),
        "generate-demo-artifacts.py --check failed:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&py.stdout),
        String::from_utf8_lossy(&py.stderr)
    );

    let raw = fs::read_to_string(&out_json).expect("read generated demo JSON");
    assert!(!raw.is_empty(), "demo artifacts JSON must be non-empty");
    let doc = parse_json(&raw).expect("generated demo artifacts must be valid JSON");
    assert_eq!(
        json_obj_get(&doc, "schema_version").and_then(json_str),
        Some("1.0")
    );
    assert!(
        json_obj_get(&doc, "trout_version")
            .and_then(json_str)
            .is_some_and(|v| v.contains("trout "))
    );

    let demos = json_obj_get(&doc, "demos").unwrap();

    // 1. budget: proven vs V0101 refuted vs postcondition refuted
    let budget = json_obj_get(demos, "budget").unwrap();
    let JsonVal::Array(budget_variants) = json_obj_get(budget, "variants").unwrap() else {
        panic!("expected budget.variants array");
    };
    assert_eq!(budget_variants.len(), 4);
    fn find_variant<'a>(arr: &'a [JsonVal], id: &str) -> &'a JsonVal {
        arr.iter()
            .find(|v| json_obj_get(v, "id").and_then(json_str) == Some(id))
            .unwrap_or_else(|| panic!("missing variant `{id}`"))
    }
    let v_valid = find_variant(budget_variants, "spend_valid");
    assert_eq!(
        json_obj_get(json_obj_get(v_valid, "verify").unwrap(), "verified").and_then(json_bool),
        Some(true)
    );
    let v_zero = find_variant(budget_variants, "spend_zero_callsite");
    assert_eq!(
        json_obj_get(json_obj_get(v_zero, "verify").unwrap(), "verified").and_then(json_bool),
        Some(false)
    );
    assert!(raw.contains("\"V0101\""), "expected V0101 in demo JSON");

    // 2. pool: 16/24 -> PoolFull, 25/64/256 -> Trout #42
    let pool = json_obj_get(demos, "pool").unwrap();
    let JsonVal::Array(pool_variants) = json_obj_get(pool, "variants").unwrap() else {
        panic!("expected pool.variants array");
    };
    assert_eq!(pool_variants.len(), 5);
    let p24 = find_variant(pool_variants, "pool_24");
    assert_eq!(
        json_obj_get(json_obj_get(p24, "run").unwrap(), "stdout").and_then(json_str),
        Some("PoolFull\n")
    );
    let p25 = find_variant(pool_variants, "pool_25");
    assert_eq!(
        json_obj_get(json_obj_get(p25, "run").unwrap(), "stdout").and_then(json_str),
        Some("Trout #42\n")
    );

    // 3. scope: seed 42 deterministic cancel -> ack -> reclaim trace
    let scope = json_obj_get(demos, "scope").unwrap();
    assert_eq!(json_obj_get(scope, "seed").and_then(json_int), Some(42));
    assert!(raw.contains("async.cancel"), "expected async.cancel trace");
    assert!(raw.contains("async.ack"), "expected async.ack trace");
    assert!(
        raw.contains("async.reclaim"),
        "expected async.reclaim trace"
    );

    let _ = fs::remove_dir_all(&tmp);
}
