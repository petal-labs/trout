use std::collections::BTreeSet;
use std::io::Cursor;
use std::path::PathBuf;
use trout_core::JsonVal;
use trout_lsp::json_rpc::{
    json_bool, json_int, json_obj_get, json_str, parse_json, read_mcp_message,
};
use trout_lsp::run_mcp;

fn repo_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .parent()
        .unwrap()
        .to_path_buf()
}

fn call_mcp_lines(lines: &[String]) -> Vec<JsonVal> {
    let joined = lines.join("\n") + "\n";
    let mut reader = Cursor::new(joined.as_bytes());
    let mut out = Vec::new();
    run_mcp(&mut reader, &mut out).expect("run_mcp must succeed");

    let mut out_reader = Cursor::new(out);
    let mut msgs = Vec::new();
    while let Some(m) = read_mcp_message(&mut out_reader).expect("valid MCP response") {
        msgs.push(m);
    }
    msgs
}

fn tool_payload(msgs: &[JsonVal], id: i128) -> JsonVal {
    let resp = msgs
        .iter()
        .find(|m| json_obj_get(m, "id").and_then(json_int) == Some(id))
        .unwrap_or_else(|| panic!("missing MCP response {id}: {msgs:?}"));
    let result = json_obj_get(resp, "result")
        .unwrap_or_else(|| panic!("expected result for id {id}, got {resp:?}"));
    let JsonVal::Array(content) = json_obj_get(result, "content").unwrap() else {
        panic!("expected content array");
    };
    let txt = json_obj_get(&content[0], "text")
        .and_then(json_str)
        .expect("expected text block");
    parse_json(txt).expect("tool payload must be valid JSON")
}

#[test]
fn mcp_exposes_all_12_tools_and_executes_in_process_tools() {
    let root = repo_root();
    let project_manifest = root.join("examples/project_demo/trout.toml");
    let prefix_spec = root.join("examples/prefix_sums/prefix.spec.tr");
    let prefix_impl = root.join("examples/prefix_sums/prefix.tr");
    let prefix_baseline = root.join("examples/prefix_sums/trout.lock.spec");

    let tmp_dir = std::env::temp_dir().join(format!("trout_mcp_test_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp_dir);
    std::fs::create_dir_all(&tmp_dir).unwrap();
    let fmt_file = tmp_dir.join("unformatted.tr");
    std::fs::write(&fmt_file, "pub fn add(a:i64,b:i64)->i64{a+b}\n").unwrap();
    let lock_out = tmp_dir.join("generated.lock.spec");

    let requests = vec![
        r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{}}"#.to_string(),
        r#"{"jsonrpc":"2.0","id":2,"method":"tools/list","params":{}}"#.to_string(),
        format!(
            r#"{{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{{"name":"trout_check","arguments":{{"manifest":"{}"}}}}}}"#,
            trout_check::paths::file_uri(&project_manifest)
        ),
        r#"{"jsonrpc":"2.0","id":4,"method":"tools/call","params":{"name":"trout_sim","arguments":{"seed":"0xA1B2_C3D4"}}}"#.to_string(),
        r#"{"jsonrpc":"2.0","id":5,"method":"tools/call","params":{"name":"trout_fmt","arguments":{"source":"pub fn f(x:i64)->i64{x+1}"}}}"#.to_string(),
        format!(
            r#"{{"jsonrpc":"2.0","id":6,"method":"tools/call","params":{{"name":"trout_fmt","arguments":{{"files":["{}"],"check":true}}}}}}"#,
            trout_check::paths::file_uri(&fmt_file)
        ),
        format!(
            r#"{{"jsonrpc":"2.0","id":7,"method":"tools/call","params":{{"name":"trout_fmt","arguments":{{"files":["{}"],"check":false,"write":true}}}}}}"#,
            trout_check::paths::file_uri(&fmt_file)
        ),
        format!(
            r#"{{"jsonrpc":"2.0","id":8,"method":"tools/call","params":{{"name":"trout_spec_lock","arguments":{{"target":"x86_64-unknown-linux-gnu","files":["{}","{}"],"baseline":"{}","output":"{}"}}}}}}"#,
            trout_check::paths::file_uri(&prefix_spec),
            trout_check::paths::file_uri(&prefix_impl),
            trout_check::paths::file_uri(&prefix_baseline),
            trout_check::paths::file_uri(&lock_out)
        ),
        format!(
            r#"{{"jsonrpc":"2.0","id":9,"method":"tools/call","params":{{"name":"trout_effects","arguments":{{"manifest":"{}"}}}}}}"#,
            trout_check::paths::file_uri(&project_manifest)
        ),
        format!(
            r#"{{"jsonrpc":"2.0","id":10,"method":"tools/call","params":{{"name":"trout_layout","arguments":{{"manifest":"{}"}}}}}}"#,
            trout_check::paths::file_uri(&project_manifest)
        ),
        format!(
            r#"{{"jsonrpc":"2.0","id":11,"method":"tools/call","params":{{"name":"trout_trust_audit","arguments":{{"manifest":"{}"}}}}}}"#,
            trout_check::paths::file_uri(&project_manifest)
        ),
        format!(
            r#"{{"jsonrpc":"2.0","id":12,"method":"tools/call","params":{{"name":"trout_spec_lock","arguments":{{"target":"x86_64-pc-windows-msvc","files":["{}","{}"],"baseline":"{}"}}}}}}"#,
            trout_check::paths::file_uri(&prefix_spec),
            trout_check::paths::file_uri(&prefix_impl),
            trout_check::paths::file_uri(&prefix_baseline)
        ),
    ];

    let msgs = call_mcp_lines(&requests);

    // 1. Verify exact 12 MCP tools listed
    let list_res = json_obj_get(&msgs[1], "result").unwrap();
    let JsonVal::Array(tools) = json_obj_get(list_res, "tools").unwrap() else {
        panic!("expected tools array");
    };
    assert_eq!(tools.len(), 13, "expected exactly 13 MCP tools");
    let names: BTreeSet<&str> = tools
        .iter()
        .filter_map(|t| json_obj_get(t, "name").and_then(json_str))
        .collect();
    for expected in [
        "trout_surface",
        "trout_verify",
        "trout_effects",
        "trout_layout",
        "trout_trust_audit",
        "trout_namespace",
        "trout_definition",
        "trout_check",
        "trout_test",
        "trout_run",
        "trout_sim",
        "trout_fmt",
        "trout_spec_lock",
    ] {
        assert!(names.contains(expected), "missing MCP tool `{expected}`");
    }

    // 2. trout_check
    let check_val = tool_payload(&msgs, 3);
    assert_eq!(
        json_obj_get(&check_val, "ok").and_then(json_bool),
        Some(true)
    );
    assert_eq!(
        json_obj_get(&check_val, "diagnostic_count").and_then(json_int),
        Some(0)
    );

    // 3. trout_sim
    let sim_val = tool_payload(&msgs, 4);
    assert_eq!(
        json_obj_get(&sim_val, "deterministic").and_then(json_bool),
        Some(true)
    );
    assert_eq!(json_obj_get(&sim_val, "ok").and_then(json_bool), Some(true));
    assert!(json_obj_get(&sim_val, "trace").is_some());

    // 4. trout_fmt (inline source + check + write)
    let fmt_inline = tool_payload(&msgs, 5);
    assert_eq!(
        json_obj_get(&fmt_inline, "changed").and_then(json_bool),
        Some(true)
    );
    let formatted_src = json_obj_get(&fmt_inline, "formatted")
        .and_then(json_str)
        .unwrap();
    assert!(formatted_src.contains("pub fn f(x: i64) -> i64"));

    let fmt_check = tool_payload(&msgs, 6);
    assert_eq!(
        json_obj_get(&fmt_check, "formatted_ok").and_then(json_bool),
        Some(false)
    );

    let fmt_write = tool_payload(&msgs, 7);
    assert_eq!(
        json_obj_get(&fmt_write, "formatted_ok").and_then(json_bool),
        Some(true)
    );
    let written = std::fs::read_to_string(&fmt_file).unwrap();
    assert!(written.contains("pub fn add(a: i64, b: i64) -> i64"));

    // 5. trout_spec_lock (baseline + output file)
    let lock_val = tool_payload(&msgs, 8);
    assert_eq!(
        json_obj_get(&lock_val, "ok").and_then(json_bool),
        Some(true)
    );
    assert!(
        json_obj_get(&lock_val, "manifest_hash")
            .and_then(json_str)
            .is_some_and(|h| h.starts_with("sha256:"))
    );
    // The checked-in lock uses LP64, regardless of the host running MCP.
    assert_eq!(
        std::fs::read_to_string(&lock_out).unwrap(),
        std::fs::read_to_string(&prefix_baseline)
            .unwrap()
            .replace("\r\n", "\n")
    );
    let windows = tool_payload(&msgs, 12);
    assert_eq!(
        json_obj_get(&windows, "ok").and_then(json_bool),
        Some(false)
    );
    let Some(JsonVal::Array(violations)) = json_obj_get(&windows, "violations") else {
        panic!("expected a lock policy mismatch: {windows:?}");
    };
    assert!(
        violations
            .iter()
            .any(|v| json_obj_get(v, "code").and_then(json_str) == Some("L0101"))
    );

    // 6. trout_effects, trout_layout, trout_trust_audit
    let effs = tool_payload(&msgs, 9);
    assert!(json_obj_get(&effs, "double_slice").is_some());
    let layout = tool_payload(&msgs, 10);
    assert!(json_obj_get(&layout, "pkg__project_demo__ledger__Account").is_some());
    let audit = tool_payload(&msgs, 11);
    assert!(matches!(audit, JsonVal::Array(_)));

    let _ = std::fs::remove_dir_all(&tmp_dir);
}

/// `trout_verify` never reads a dependency's `proofs/` folder and reports no
/// `bundle_diagnostics`, like `trout verify --json`.
#[test]
fn mcp_verify_ignores_dependency_proofs() {
    let dir = std::env::temp_dir().join(format!("trout_mcp_bundle_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("calc/src")).unwrap();
    std::fs::create_dir_all(dir.join("calc/proofs")).unwrap();
    std::fs::create_dir_all(dir.join("app/src")).unwrap();
    let dir = dir.canonicalize().unwrap();
    std::fs::write(
        dir.join("calc/trout.toml"),
        "[package]\nname = \"calc\"\nversion = \"0.1.0\"\nentry = \"src/lib.tr\"\n",
    )
    .unwrap();
    std::fs::write(
        dir.join("calc/src/lib.tr"),
        "pub fn inc(x: i64) -> i64\n  req x >= 0 && x <= 1000\n  ens ret == x + 1\n{\n    x + 1\n}\n",
    )
    .unwrap();
    std::fs::write(
        dir.join("app/trout.toml"),
        "[package]\nname = \"app\"\nversion = \"0.1.0\"\nentry = \"src/main.tr\"\n\n[dependencies]\ncalc = { path = \"../calc\" }\n",
    )
    .unwrap();
    std::fs::write(
        dir.join("app/src/main.tr"),
        "use calc\npub fn main() -> i64 { calc::inc(1) }\n",
    )
    .unwrap();
    let legacy = dir.join("calc/proofs/inc.alethe");
    std::fs::write(
        &legacy,
        "; trout-proof-bundle-v1\n; package: calc\n; symbol: inc\n(assume h0 (<= x 1))\n",
    )
    .unwrap();

    let msgs = call_mcp_lines(&[
        r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{}}"#.to_string(),
        format!(
            r#"{{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{{"name":"trout_verify","arguments":{{"manifest":"{}"}}}}}}"#,
            trout_check::paths::file_uri(&dir.join("app/trout.toml"))
        ),
    ]);
    let verify = tool_payload(&msgs, 2);
    assert_eq!(
        json_obj_get(&verify, "verified").and_then(json_bool),
        Some(true)
    );
    assert!(
        json_obj_get(&verify, "bundle_diagnostics").is_none(),
        "{verify:?}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// A runtime-checked index (#212) is marked on its obligation and counted on its report;
/// reports without one keep both keys out.
#[test]
fn mcp_verify_reports_runtime_checked_obligations() {
    let dir = std::env::temp_dir().join(format!("trout_mcp_rc_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("src")).unwrap();
    let dir = dir.canonicalize().unwrap();
    std::fs::write(
        dir.join("trout.toml"),
        "[package]\nname = \"rc\"\nversion = \"0.1.0\"\nentry = \"src/main.tr\"\n",
    )
    .unwrap();
    std::fs::write(
        dir.join("src/main.tr"),
        "fn at(xs: Slice[i64], i: i64) -> i64 {\n    xs[i]\n}\n\nfn plain(x: i64) -> i64\n  req x >= 0 && x <= 10\n  ens ret == x + 1\n{\n    x + 1\n}\n",
    )
    .unwrap();
    let msgs = call_mcp_lines(&[
        r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{}}"#.to_string(),
        format!(
            r#"{{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{{"name":"trout_verify","arguments":{{"manifest":"{}"}}}}}}"#,
            trout_check::paths::file_uri(&dir.join("trout.toml"))
        ),
    ]);
    let verify = tool_payload(&msgs, 2);
    let JsonVal::Array(reports) = json_obj_get(&verify, "reports").expect("reports") else {
        panic!("reports must be an array");
    };
    let find = |name: &str| {
        reports
            .iter()
            .find(|r| json_obj_get(r, "symbol").and_then(json_str) == Some(name))
            .unwrap_or_else(|| panic!("no report for `{name}`"))
    };
    let obligations = |r: &JsonVal| match json_obj_get(r, "obligations") {
        Some(JsonVal::Array(a)) => a.clone(),
        _ => panic!("obligations must be an array"),
    };
    let at = find("at");
    assert_eq!(
        json_obj_get(at, "runtime_checked_count").and_then(json_int),
        Some(1)
    );
    let marked = obligations(at)
        .iter()
        .filter(|o| json_obj_get(o, "runtime_checked").and_then(json_bool) == Some(true))
        .count();
    assert_eq!(marked, 1);
    let plain = find("plain");
    assert!(json_obj_get(plain, "runtime_checked_count").is_none());
    assert!(
        obligations(plain)
            .iter()
            .all(|o| json_obj_get(o, "runtime_checked").is_none())
    );
    let _ = std::fs::remove_dir_all(&dir);
}
