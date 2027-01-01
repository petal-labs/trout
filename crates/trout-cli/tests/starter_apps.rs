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
    let mut sample_bytes = fs::read(app_dir.join("sample/events.jsonl")).unwrap();
    // A line over the limit and a line that isn't text are both skipped.
    sample_bytes.extend([b'x'; 5000]);
    sample_bytes.extend(b"\n\xff\n");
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
    for (field, count) in [
        ("matched", 7),
        ("skipped_invalid", 3),
        ("skipped_oversized", 2),
    ] {
        assert_eq!(json_obj_get(&s_json, field).and_then(json_int), Some(count));
    }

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

fn release_app(name: &str) -> (PathBuf, PathBuf, PathBuf) {
    let app_dir = repo_root().join("examples/apps").join(name);
    let tmp = fresh_temp_dir(name);
    let bin = tmp
        .join(name)
        .with_extension(std::env::consts::EXE_EXTENSION);
    let build = run_trout_in(
        &app_dir,
        &["build", "--bin", "--release", "-o", bin.to_str().unwrap()],
    );
    assert!(
        build.status.success(),
        "{name} release build failed:\n{}",
        String::from_utf8_lossy(&build.stderr)
    );
    (app_dir, tmp, bin)
}

fn text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).replace('\r', "")
}

#[test]
fn starter_app_uuids_prints_distinct_ids_of_the_requested_kind() {
    let app_dir = repo_root().join("examples/apps/uuids");
    assert_eq!(
        assert_starter_app_core_gates(&app_dir, "uuids", &[])
            .trim()
            .len(),
        36
    );
    let run = run_trout_in(&app_dir, &["run", "--", "-k", "v7", "-u", "200"]);
    assert!(run.status.success(), "{run:?}");
    let out = text(&run.stdout);
    let ids: std::collections::BTreeSet<_> = out.lines().collect();
    assert_eq!(ids.len(), 200);
    for id in ids {
        assert!(
            id.len() == 36 && &id[14..15] == "7" && id == id.to_uppercase(),
            "{id}"
        );
    }
    let bad = run_trout_in(&app_dir, &["run", "--", "0"]);
    assert_eq!(bad.status.code(), Some(2), "{bad:?}");
}

#[test]
fn starter_app_todo_edits_a_list_in_order() {
    let app_dir = repo_root().join("examples/apps/todo");
    // There is no todo.json in the app's folder.
    assert_eq!(
        assert_starter_app_core_gates(&app_dir, "todo", &[]).replace('\r', ""),
        "nothing to do\n"
    );
    let (_, tmp, bin) = release_app("todo");
    let run = |args: &[&str]| {
        let out = Command::new(&bin)
            .current_dir(&tmp)
            .args(args)
            .output()
            .unwrap();
        (out.status.code().unwrap(), text(&out.stdout))
    };
    for item in ["one", "two", "thr\u{e9}e", "four"] {
        assert_eq!(run(&["add", item]).0, 0);
    }
    assert_eq!(run(&["done", "2"]).0, 0);
    assert_eq!(run(&["rm", "1"]).0, 0);
    assert_eq!(
        run(&["clear"]),
        (0, "1. [ ] thr\u{e9}e\n2. [ ] four\n".into())
    );
    assert_eq!(run(&["rm", "3"]).0, 1);
    assert_eq!(run(&["add", "\u{1b}[2J"]).0, 1);
    assert_eq!(run(&["dance"]).0, 2);
    let saved = fs::read_to_string(tmp.join("todo.json")).unwrap();
    assert!(matches!(parse_json(&saved), Ok(JsonVal::Array(items)) if items.len() == 2));
    fs::write(tmp.join("todo.json"), [0xff]).unwrap();
    assert_eq!(run(&[]).0, 1);
    let _ = fs::remove_dir_all(&tmp);
}

#[test]
fn starter_app_logstat_skips_bad_lines_from_a_file_and_a_pipe() {
    let app_dir = repo_root().join("examples/apps/logstat");
    let run_stdout = assert_starter_app_core_gates(&app_dir, "logstat", &[]).replace('\r', "");
    for part in ["requests  40\n", "skipped   3\n", "\ntop paths\n  /  15\n"] {
        assert!(run_stdout.contains(part), "missing {part:?}:\n{run_stdout}");
    }
    let (_, tmp, bin) = release_app("logstat");
    let mut child = Command::new(&bin)
        .args(["-n", "1", "-"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    // Far more input than any buffer, and more paths than the table holds.
    let mut input = child.stdin.take().unwrap();
    for i in 0..20_000 {
        writeln!(input, "h - - [t] \"GET /p{} HTTP/1.1\" 200 10", i % 500).unwrap();
    }
    drop(input);
    let out = child.wait_with_output().unwrap();
    let out = text(&out.stdout);
    for part in ["requests  20000\n", "  /p0  40\n", "  (other)  9760\n"] {
        assert!(out.contains(part), "missing {part:?}:\n{out}");
    }
    let _ = fs::remove_dir_all(&tmp);
}

#[test]
fn starter_app_snake_plays_itself_without_a_terminal() {
    let app_dir = repo_root().join("examples/apps/snake");
    let out = assert_starter_app_core_gates(&app_dir, "snake", &[]).replace('\r', "");
    assert_eq!(out.lines().count(), 15, "{out}");
    assert!(out.contains('@') && out.contains("score: "), "{out}");
}

#[test]
fn starter_app_snip_shares_links_between_connections() {
    use std::io::{BufRead, BufReader, Read};
    use std::net::{TcpListener, TcpStream};

    let app_dir = repo_root().join("examples/apps/snip");
    let demo = assert_starter_app_core_gates(&app_dir, "snip", &[]);
    assert!(demo.contains("visits: 2"), "{demo}");

    let (_, tmp, bin) = release_app("snip");
    let port = TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let mut server = Command::new(&bin)
        .args(["--listen", &format!("127.0.0.1:{port}")])
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut ready = String::new();
    BufReader::new(server.stdout.take().unwrap())
        .read_line(&mut ready)
        .unwrap();
    let ask = |method: &str, target: &str, body: &str| {
        let mut stream = TcpStream::connect(("127.0.0.1", port)).unwrap();
        write!(
            stream,
            "{method} {target} HTTP/1.1\r\nHost: x\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{body}",
            body.len()
        )
        .unwrap();
        let mut reply = String::new();
        stream.read_to_string(&mut reply).unwrap();
        reply
    };
    let replies = [
        ask("POST", "/", "https://example.com/a"),
        ask("POST", "/", "https://example.com/b"),
        ask("GET", "/0001", ""),
        ask("GET", "/0001", ""),
        ask("GET", "/0001/stats", ""),
        ask("GET", "/0002", ""),
    ];
    let _ = server.kill();
    let _ = server.wait();
    assert!(ready.starts_with("listening on"), "{ready}");
    for (reply, parts) in replies.iter().zip([
        ["201", "/0000"],
        ["201", "/0001"],
        ["302", "https://example.com/b"],
        ["302", "https://example.com/b"],
        ["200", "visits: 2"],
        ["404", "no such link"],
    ]) {
        assert!(
            parts.iter().all(|p| reply.contains(p)),
            "{parts:?}: {reply}"
        );
    }
    let _ = fs::remove_dir_all(&tmp);
}
