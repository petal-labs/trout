//! Regression tests for Issue #55: distinguishing 0-obligation symbols from proven
//! obligations across CLI text, `--json`, `trout query proof`, `trout doc`, LSP, and MCP.

use std::io::{Cursor, Write};
use std::path::PathBuf;
use std::process::{Command, Stdio};
use trout_core::JsonVal;
use trout_lsp::json_rpc::{
    json_bool, json_int, json_obj_get, json_str, parse_json, read_lsp_message, read_mcp_message,
};

fn trout_bin() -> &'static str {
    env!("CARGO_BIN_EXE_trout")
}

fn fresh_temp_dir(label: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("trout_issue55_{label}_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("create temp dir");
    dir
}

fn lsp_frame(json: &str) -> String {
    format!("Content-Length: {}\r\n\r\n{}", json.len(), json)
}

fn escape_json_str(s: &str) -> String {
    s.replace('\\', "\\\\")
        .replace('"', "\\\"")
        .replace('\n', "\\n")
        .replace('\r', "\\r")
        .replace('\t', "\\t")
}

fn find_report<'a>(reports: &'a [JsonVal], sym: &str) -> &'a JsonVal {
    reports
        .iter()
        .find(|r| json_obj_get(r, "symbol").and_then(json_str) == Some(sym))
        .unwrap_or_else(|| panic!("missing report for `{sym}` in {reports:?}"))
}

#[test]
fn zero_obligation_reporting_across_cli_json_query_doc_lsp_and_mcp() {
    let tmp = fresh_temp_dir("all_surfaces");
    let mixed_path = tmp.join("mixed.tr");
    let mixed_src = "\
pub fn spend(left: i64) -> i64
  req left >= 1
  ens ret >= 0
{
    left - 1
}

pub fn helper(a: i64, b: i64) -> i64 {
    a + b
}

pub fn bad_caller() -> i64 {
    spend(0)
}

@rlimit(0)
pub fn budgeted(x: i64) -> i64
  req x >= 0
  ens ret >= 0
{
    x
}
";
    std::fs::write(&mixed_path, mixed_src).unwrap();

    // 1. CLI `trout verify` text output
    let ver_text = Command::new(trout_bin())
        .args(["verify", mixed_path.to_str().unwrap()])
        .output()
        .expect("run trout verify");
    assert!(
        !ver_text.status.success(),
        "mixed file with refuted + unknown symbols must exit non-zero"
    );
    let stdout = String::from_utf8_lossy(&ver_text.stdout);
    let stderr = String::from_utf8_lossy(&ver_text.stderr);
    assert!(
        stdout.contains("spend -> proven (1 obligation)"),
        "expected proven (1 obligation) for spend, got:\n{stdout}"
    );
    assert!(
        stdout.contains("helper -> checked (0 obligations)"),
        "expected checked (0 obligations) for helper, got:\n{stdout}"
    );
    assert!(
        !stdout.contains("helper -> proven"),
        "0-obligation helper must never print bare `proven`, got:\n{stdout}"
    );
    assert!(
        stdout.contains("bad_caller -> refuted (1 obligation)"),
        "expected refuted (1 obligation) for bad_caller, got:\n{stdout}"
    );
    assert!(
        stdout.contains("budgeted -> unknown (1 obligation)"),
        "expected unknown (1 obligation) for budgeted, got:\n{stdout}"
    );
    assert!(
        stdout.contains("summary: 3 symbols with obligations (1 proven, 1 refuted, 1 unknown), 1 symbol with 0 obligations"),
        "expected summary line in stdout, got:\n{stdout}"
    );
    assert!(
        stderr.contains("[V0101]"),
        "expected V0101 diagnostic on stderr for bad_caller, got:\n{stderr}"
    );
    assert!(
        stderr.contains("[V0401]"),
        "expected V0401 diagnostic on stderr for budgeted, got:\n{stderr}"
    );

    // 2. CLI `trout verify --json`
    let ver_json = Command::new(trout_bin())
        .args(["verify", "--json", mixed_path.to_str().unwrap()])
        .output()
        .expect("run trout verify --json");
    assert!(!ver_json.status.success());
    let parsed_ver = parse_json(std::str::from_utf8(&ver_json.stdout).unwrap()).unwrap();
    assert_eq!(
        json_obj_get(&parsed_ver, "verified").and_then(json_bool),
        Some(false)
    );
    assert_eq!(
        json_obj_get(&parsed_ver, "symbols_with_obligations").and_then(json_int),
        Some(3)
    );
    assert_eq!(
        json_obj_get(&parsed_ver, "symbols_without_obligations").and_then(json_int),
        Some(1)
    );
    assert_eq!(
        json_obj_get(&parsed_ver, "total_obligations").and_then(json_int),
        Some(3)
    );
    let Some(JsonVal::Array(reports)) = json_obj_get(&parsed_ver, "reports") else {
        panic!("expected reports array: {parsed_ver:?}");
    };
    let spend = find_report(reports, "spend");
    assert_eq!(
        json_obj_get(spend, "status").and_then(json_str),
        Some("proven")
    );
    assert_eq!(
        json_obj_get(spend, "obligation_count").and_then(json_int),
        Some(1)
    );
    assert_eq!(
        json_obj_get(spend, "has_obligations").and_then(json_bool),
        Some(true)
    );

    let helper = find_report(reports, "helper");
    assert_eq!(
        json_obj_get(helper, "status").and_then(json_str),
        Some("proven")
    );
    assert_eq!(
        json_obj_get(helper, "obligation_count").and_then(json_int),
        Some(0)
    );
    assert_eq!(
        json_obj_get(helper, "has_obligations").and_then(json_bool),
        Some(false)
    );

    let bad = find_report(reports, "bad_caller");
    assert_eq!(
        json_obj_get(bad, "status").and_then(json_str),
        Some("refuted")
    );
    assert_eq!(
        json_obj_get(bad, "obligation_count").and_then(json_int),
        Some(1)
    );
    assert_eq!(
        json_obj_get(bad, "has_obligations").and_then(json_bool),
        Some(true)
    );
    let Some(JsonVal::Array(bad_obs)) = json_obj_get(bad, "obligations") else {
        panic!("expected obligations on bad_caller");
    };
    assert!(
        bad_obs
            .iter()
            .any(|o| json_obj_get(o, "code").and_then(json_str) == Some("V0101"))
    );

    let budgeted = find_report(reports, "budgeted");
    assert_eq!(
        json_obj_get(budgeted, "status").and_then(json_str),
        Some("unknown")
    );
    assert_eq!(
        json_obj_get(budgeted, "obligation_count").and_then(json_int),
        Some(1)
    );
    assert_eq!(
        json_obj_get(budgeted, "has_obligations").and_then(json_bool),
        Some(true)
    );

    // 3. CLI `trout query proof --json` and text output
    let q_json = Command::new(trout_bin())
        .args(["query", "proof", "--json", mixed_path.to_str().unwrap()])
        .output()
        .expect("run trout query proof --json");
    assert!(q_json.status.success());
    let JsonVal::Array(q_reports) =
        parse_json(std::str::from_utf8(&q_json.stdout).unwrap()).unwrap()
    else {
        panic!("expected array from trout query proof --json");
    };
    assert_eq!(
        json_obj_get(find_report(&q_reports, "spend"), "obligation_count").and_then(json_int),
        Some(1)
    );
    assert_eq!(
        json_obj_get(find_report(&q_reports, "spend"), "has_obligations").and_then(json_bool),
        Some(true)
    );
    assert_eq!(
        json_obj_get(find_report(&q_reports, "helper"), "obligation_count").and_then(json_int),
        Some(0)
    );
    assert_eq!(
        json_obj_get(find_report(&q_reports, "helper"), "has_obligations").and_then(json_bool),
        Some(false)
    );

    let q_text = Command::new(trout_bin())
        .args(["query", "proof", mixed_path.to_str().unwrap()])
        .output()
        .expect("run trout query proof");
    assert!(q_text.status.success());
    let q_stdout = String::from_utf8_lossy(&q_text.stdout);
    assert!(q_stdout.contains("spend -> proven (1 obligation)"));
    assert!(q_stdout.contains("helper -> checked (0 obligations)"));
    assert!(q_stdout.contains("summary: 3 symbols with obligations (1 proven, 1 refuted, 1 unknown), 1 symbol with 0 obligations"));

    // 4. `trout doc` Markdown, HTML, and JSON badges
    let doc_md = Command::new(trout_bin())
        .args(["doc", "--format", "markdown", mixed_path.to_str().unwrap()])
        .output()
        .expect("run trout doc markdown");
    assert!(doc_md.status.success());
    let md_out = String::from_utf8_lossy(&doc_md.stdout);
    assert!(
        md_out.contains("## `spend` — `✓ proven (1)`"),
        "expected proven (1) badge in markdown:\n{md_out}"
    );
    assert!(
        md_out.contains("## `helper` — `○ 0 obligations`"),
        "expected 0 obligations badge in markdown:\n{md_out}"
    );
    assert!(
        md_out.contains("## `bad_caller` — `✗ refuted`"),
        "expected refuted badge in markdown:\n{md_out}"
    );
    assert!(
        md_out.contains("## `budgeted` — `? unknown`"),
        "expected unknown badge in markdown:\n{md_out}"
    );
    assert!(
        md_out.contains("| [`mixed`](mixed.md) | 4 | 1 |"),
        "proven functions column should only count symbols with >0 obligations:\n{md_out}"
    );

    let doc_html = Command::new(trout_bin())
        .args(["doc", "--format", "html", mixed_path.to_str().unwrap()])
        .output()
        .expect("run trout doc html");
    assert!(doc_html.status.success());
    let html_out = String::from_utf8_lossy(&doc_html.stdout);
    assert!(
        html_out.contains(r#"<span class="badge badge-proven">✓ proven (1)</span>"#),
        "expected HTML proven (1) badge:\n{html_out}"
    );
    assert!(
        html_out.contains(r#"<span class="badge badge-other">○ 0 obligations</span>"#),
        "expected HTML 0 obligations badge:\n{html_out}"
    );
    assert!(
        html_out.contains(r#"<span class="badge badge-refuted">✗ refuted</span>"#),
        "expected HTML refuted badge:\n{html_out}"
    );
    assert!(
        html_out.contains(r#"<span class="badge badge-unknown">? unknown</span>"#),
        "expected HTML unknown badge:\n{html_out}"
    );

    // 5. `trout lsp` inlay hints & `trout/proofStatus`
    let uri = "file:///mixed.tr";
    let esc = escape_json_str(mixed_src);
    let lsp_input = [
        lsp_frame(r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{}}"#),
        lsp_frame(&format!(
            r#"{{"jsonrpc":"2.0","method":"textDocument/didOpen","params":{{"textDocument":{{"uri":"{uri}","languageId":"trout","version":1,"text":"{esc}"}}}}}}"#
        )),
        lsp_frame(&format!(
            r#"{{"jsonrpc":"2.0","id":2,"method":"textDocument/inlayHint","params":{{"textDocument":{{"uri":"{uri}"}},"range":{{"start":{{"line":0,"character":0}},"end":{{"line":40,"character":0}}}}}}}}"#
        )),
        lsp_frame(&format!(
            r#"{{"jsonrpc":"2.0","id":3,"method":"trout/proofStatus","params":{{"textDocument":{{"uri":"{uri}"}}}}}}"#
        )),
        lsp_frame(r#"{"jsonrpc":"2.0","id":4,"method":"shutdown","params":null}"#),
        lsp_frame(r#"{"jsonrpc":"2.0","method":"exit","params":null}"#),
    ]
    .concat();

    let mut lsp_child = Command::new(trout_bin())
        .arg("lsp")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn trout lsp");
    lsp_child
        .stdin
        .as_mut()
        .unwrap()
        .write_all(lsp_input.as_bytes())
        .unwrap();
    let lsp_out = lsp_child.wait_with_output().unwrap();
    assert!(lsp_out.status.success());

    let mut lsp_reader = Cursor::new(lsp_out.stdout);
    let mut lsp_msgs = Vec::new();
    while let Some(m) = read_lsp_message(&mut lsp_reader).expect("valid lsp frame") {
        lsp_msgs.push(m);
    }

    let hints_resp = lsp_msgs
        .iter()
        .find(|m| json_obj_get(m, "id").and_then(json_int) == Some(2))
        .unwrap();
    let JsonVal::Array(hints) = json_obj_get(hints_resp, "result").unwrap() else {
        panic!("expected inlayHint array");
    };
    let hint_labels: Vec<&str> = hints
        .iter()
        .filter_map(|h| json_obj_get(h, "label").and_then(json_str))
        .collect();
    assert!(
        hint_labels.contains(&"[✓ proven (1)]"),
        "expected [✓ proven (1)] inlay hint, got {hint_labels:?}"
    );
    assert!(
        hint_labels.contains(&"[○ no obligations]"),
        "expected [○ no obligations] inlay hint, got {hint_labels:?}"
    );
    assert!(
        hint_labels.contains(&"[✗ refuted]"),
        "expected [✗ refuted] inlay hint, got {hint_labels:?}"
    );
    assert!(
        hint_labels.contains(&"[? unknown]"),
        "expected [? unknown] inlay hint, got {hint_labels:?}"
    );

    let ps_resp = lsp_msgs
        .iter()
        .find(|m| json_obj_get(m, "id").and_then(json_int) == Some(3))
        .unwrap();
    let ps_res = json_obj_get(ps_resp, "result").unwrap();
    let JsonVal::Array(ps_entries) = json_obj_get(ps_res, "entries").unwrap() else {
        panic!("expected proofStatus entries");
    };
    let ps_find = |sym: &str| {
        ps_entries
            .iter()
            .find(|e| json_obj_get(e, "symbol").and_then(json_str) == Some(sym))
            .unwrap_or_else(|| panic!("missing proofStatus entry for `{sym}`: {ps_entries:?}"))
    };
    assert_eq!(
        json_obj_get(ps_find("spend"), "badge").and_then(json_str),
        Some("✓ proven (1)")
    );
    assert_eq!(
        json_obj_get(ps_find("spend"), "obligationCount").and_then(json_int),
        Some(1)
    );
    assert_eq!(
        json_obj_get(ps_find("spend"), "hasObligations").and_then(json_bool),
        Some(true)
    );
    assert_eq!(
        json_obj_get(ps_find("helper"), "badge").and_then(json_str),
        Some("○ no obligations")
    );
    assert_eq!(
        json_obj_get(ps_find("helper"), "obligationCount").and_then(json_int),
        Some(0)
    );
    assert_eq!(
        json_obj_get(ps_find("helper"), "hasObligations").and_then(json_bool),
        Some(false)
    );
    assert_eq!(
        json_obj_get(ps_find("bad_caller"), "badge").and_then(json_str),
        Some("✗ refuted")
    );
    assert_eq!(
        json_obj_get(ps_find("budgeted"), "badge").and_then(json_str),
        Some("? unknown")
    );

    // 6. `trout mcp` `trout_verify` (both default and explicit `rlimit: 0`)
    let clean_path = tmp.join("clean.tr");
    std::fs::write(
        &clean_path,
        "pub fn spend(left: i64) -> i64\n  req left >= 1\n  ens ret >= 0\n{\n    left - 1\n}\n\npub fn helper(a: i64, b: i64) -> i64 {\n    a + b\n}\n",
    )
    .unwrap();

    let mcp_input = [
        r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{}}"#.to_string(),
        format!(
            r#"{{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{{"name":"trout_verify","arguments":{{"files":["{}"]}}}}}}"#,
            trout_check::paths::file_uri(&mixed_path)
        ),
        format!(
            r#"{{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{{"name":"trout_verify","arguments":{{"files":["{}"],"rlimit":0}}}}}}"#,
            trout_check::paths::file_uri(&clean_path)
        ),
    ]
    .join("\n")
        + "\n";

    let mut mcp_child = Command::new(trout_bin())
        .arg("mcp")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn trout mcp");
    mcp_child
        .stdin
        .as_mut()
        .unwrap()
        .write_all(mcp_input.as_bytes())
        .unwrap();
    let mcp_out = mcp_child.wait_with_output().unwrap();
    assert!(mcp_out.status.success());

    let mut mcp_reader = Cursor::new(mcp_out.stdout);
    let mut mcp_msgs = Vec::new();
    while let Some(m) = read_mcp_message(&mut mcp_reader).expect("valid mcp msg") {
        mcp_msgs.push(m);
    }

    let extract_mcp_payload = |id: i128| {
        let resp = mcp_msgs
            .iter()
            .find(|m| json_obj_get(m, "id").and_then(json_int) == Some(id))
            .unwrap();
        let res = json_obj_get(resp, "result").unwrap();
        let JsonVal::Array(content) = json_obj_get(res, "content").unwrap() else {
            panic!("expected content array");
        };
        parse_json(
            json_obj_get(&content[0], "text")
                .and_then(json_str)
                .unwrap(),
        )
        .unwrap()
    };

    let mcp_mixed = extract_mcp_payload(2);
    assert_eq!(
        json_obj_get(&mcp_mixed, "verified").and_then(json_bool),
        Some(false)
    );
    assert_eq!(
        json_obj_get(&mcp_mixed, "symbols_with_obligations").and_then(json_int),
        Some(3)
    );
    assert_eq!(
        json_obj_get(&mcp_mixed, "symbols_without_obligations").and_then(json_int),
        Some(1)
    );
    assert_eq!(
        json_obj_get(&mcp_mixed, "total_obligations").and_then(json_int),
        Some(3)
    );
    let Some(JsonVal::Array(mcp_reports)) = json_obj_get(&mcp_mixed, "reports") else {
        panic!("expected reports array in MCP trout_verify: {mcp_mixed:?}");
    };
    assert_eq!(
        json_obj_get(find_report(mcp_reports, "spend"), "obligation_count").and_then(json_int),
        Some(1)
    );
    assert_eq!(
        json_obj_get(find_report(mcp_reports, "spend"), "has_obligations").and_then(json_bool),
        Some(true)
    );
    assert_eq!(
        json_obj_get(find_report(mcp_reports, "helper"), "obligation_count").and_then(json_int),
        Some(0)
    );
    assert_eq!(
        json_obj_get(find_report(mcp_reports, "helper"), "has_obligations").and_then(json_bool),
        Some(false)
    );
    assert_eq!(
        json_obj_get(find_report(mcp_reports, "bad_caller"), "status").and_then(json_str),
        Some("refuted")
    );
    assert_eq!(
        json_obj_get(find_report(mcp_reports, "budgeted"), "status").and_then(json_str),
        Some("unknown")
    );

    // 7. CLI `--rlimit 0` and MCP `rlimit: 0` produce deterministic `unknown`
    let cli_rlimit0 = Command::new(trout_bin())
        .args([
            "verify",
            "--rlimit",
            "0",
            "--json",
            clean_path.to_str().unwrap(),
        ])
        .output()
        .expect("run trout verify --rlimit 0");
    assert!(!cli_rlimit0.status.success());
    let parsed_rl0 = parse_json(std::str::from_utf8(&cli_rlimit0.stdout).unwrap()).unwrap();
    assert_eq!(
        json_obj_get(&parsed_rl0, "verified").and_then(json_bool),
        Some(false)
    );
    assert_eq!(
        json_obj_get(&parsed_rl0, "symbols_with_obligations").and_then(json_int),
        Some(2)
    );
    assert_eq!(
        json_obj_get(&parsed_rl0, "symbols_without_obligations").and_then(json_int),
        Some(0)
    );

    let mcp_rl0 = extract_mcp_payload(3);
    assert_eq!(
        json_obj_get(&mcp_rl0, "verified").and_then(json_bool),
        Some(false)
    );
    let Some(JsonVal::Array(rl0_reports)) = json_obj_get(&mcp_rl0, "reports") else {
        panic!("expected reports array");
    };
    assert!(
        rl0_reports
            .iter()
            .all(|r| json_obj_get(r, "status").and_then(json_str) == Some("unknown")),
        "MCP rlimit: 0 must report unknown for all symbols: {rl0_reports:?}"
    );

    let _ = std::fs::remove_dir_all(&tmp);
}
