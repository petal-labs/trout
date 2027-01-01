use std::collections::BTreeSet;
use std::io::Write;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use trout_core::JsonVal;
use trout_lsp::json_rpc::{json_bool, json_int, json_obj_get, json_str, parse_json};

fn repo_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .parent()
        .unwrap()
        .to_path_buf()
}

fn trout_bin() -> &'static str {
    env!("CARGO_BIN_EXE_trout")
}

fn run_mcp_cli(requests: &[String]) -> Vec<JsonVal> {
    let mut child = Command::new(trout_bin())
        .arg("mcp")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn trout mcp");

    {
        let stdin = child.stdin.as_mut().expect("stdin");
        for line in requests {
            writeln!(stdin, "{line}").expect("write mcp line");
        }
    }

    let output = child.wait_with_output().expect("wait trout mcp");
    assert!(
        output.status.success(),
        "trout mcp failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    let stdout = String::from_utf8(output.stdout).expect("utf8 stdout");
    stdout
        .lines()
        .filter(|l| !l.trim().is_empty())
        .map(|l| parse_json(l).expect("valid MCP JSON-RPC line"))
        .collect()
}

fn extract_tool_json(responses: &[JsonVal], id: i128) -> JsonVal {
    let resp = responses
        .iter()
        .find(|m| json_obj_get(m, "id").and_then(json_int) == Some(id))
        .unwrap_or_else(|| panic!("missing response for id {id}"));
    let result = json_obj_get(resp, "result")
        .unwrap_or_else(|| panic!("expected result for id {id}: {resp:?}"));
    let JsonVal::Array(content) = json_obj_get(result, "content").unwrap() else {
        panic!("expected content array");
    };
    let text = json_obj_get(&content[0], "text")
        .and_then(json_str)
        .expect("text block");
    parse_json(text).expect("structured tool JSON")
}

#[test]
fn trout_mcp_binary_end_to_end_all_tools() {
    let root = repo_root();
    let demo_manifest = root.join("examples/project_demo/trout.toml");
    let stdlib_test_file = root.join("examples/runnable/stdlib_dyn_and_tests.tr");
    let prefix_spec = root.join("examples/prefix_sums/prefix.spec.tr");
    let prefix_impl = root.join("examples/prefix_sums/prefix.tr");

    let requests = vec![
        r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{}}"#.to_string(),
        r#"{"jsonrpc":"2.0","id":2,"method":"tools/list","params":{}}"#.to_string(),
        format!(
            r#"{{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{{"name":"trout_surface","arguments":{{"manifest":"{}"}}}}}}"#,
            trout_check::paths::file_uri(&root.join("examples/prefix_sums/trout.toml"))
        ),
        format!(
            r#"{{"jsonrpc":"2.0","id":4,"method":"tools/call","params":{{"name":"trout_verify","arguments":{{"manifest":"{}"}}}}}}"#,
            trout_check::paths::file_uri(&demo_manifest)
        ),
        format!(
            r#"{{"jsonrpc":"2.0","id":5,"method":"tools/call","params":{{"name":"trout_effects","arguments":{{"manifest":"{}"}}}}}}"#,
            trout_check::paths::file_uri(&demo_manifest)
        ),
        format!(
            r#"{{"jsonrpc":"2.0","id":6,"method":"tools/call","params":{{"name":"trout_layout","arguments":{{"manifest":"{}"}}}}}}"#,
            trout_check::paths::file_uri(&demo_manifest)
        ),
        format!(
            r#"{{"jsonrpc":"2.0","id":7,"method":"tools/call","params":{{"name":"trout_trust_audit","arguments":{{"manifest":"{}"}}}}}}"#,
            trout_check::paths::file_uri(&demo_manifest)
        ),
        format!(
            r#"{{"jsonrpc":"2.0","id":8,"method":"tools/call","params":{{"name":"trout_definition","arguments":{{"manifest":"{}","symbol":"Account::credit"}}}}}}"#,
            trout_check::paths::file_uri(&demo_manifest)
        ),
        format!(
            r#"{{"jsonrpc":"2.0","id":9,"method":"tools/call","params":{{"name":"trout_check","arguments":{{"manifest":"{}"}}}}}}"#,
            trout_check::paths::file_uri(&demo_manifest)
        ),
        format!(
            r#"{{"jsonrpc":"2.0","id":10,"method":"tools/call","params":{{"name":"trout_run","arguments":{{"manifest":"{}","backend":"cranelift"}}}}}}"#,
            trout_check::paths::file_uri(&demo_manifest)
        ),
        format!(
            r#"{{"jsonrpc":"2.0","id":11,"method":"tools/call","params":{{"name":"trout_test","arguments":{{"files":["{}"],"backend":"cranelift","seed":"0xA1B2_C3D4"}}}}}}"#,
            trout_check::paths::file_uri(&stdlib_test_file)
        ),
        r#"{"jsonrpc":"2.0","id":12,"method":"tools/call","params":{"name":"trout_sim","arguments":{"seed":"0xA1B2_C3D4"}}}"#.to_string(),
        format!(
            r#"{{"jsonrpc":"2.0","id":13,"method":"tools/call","params":{{"name":"trout_fmt","arguments":{{"manifest":"{}","check":true}}}}}}"#,
            trout_check::paths::file_uri(&demo_manifest)
        ),
        format!(
            r#"{{"jsonrpc":"2.0","id":14,"method":"tools/call","params":{{"name":"trout_spec_lock","arguments":{{"files":["{}","{}"]}}}}}}"#,
            trout_check::paths::file_uri(&prefix_spec),
            trout_check::paths::file_uri(&prefix_impl)
        ),
        format!(
            r#"{{"jsonrpc":"2.0","id":15,"method":"tools/call","params":{{"name":"trout_namespace","arguments":{{"manifest":"{}","query":"modules","module":"project_demo"}}}}}}"#,
            trout_check::paths::file_uri(&demo_manifest)
        ),
    ];

    let responses = run_mcp_cli(&requests);

    // Verify the catalog and unique tool names.
    let list_res = json_obj_get(&responses[1], "result").unwrap();
    let JsonVal::Array(tools) = json_obj_get(list_res, "tools").unwrap() else {
        panic!("expected tools array");
    };
    assert_eq!(tools.len(), 13);
    let tool_names: BTreeSet<&str> = tools
        .iter()
        .filter_map(|t| json_obj_get(t, "name").and_then(json_str))
        .collect();
    assert_eq!(tool_names.len(), 13);

    let namespace = extract_tool_json(&responses, 15);
    let Some(JsonVal::Array(modules)) = json_obj_get(&namespace, "results") else {
        panic!("expected child modules: {namespace:?}");
    };
    assert!(
        modules
            .iter()
            .any(|m| json_obj_get(m, "public_path").and_then(json_str)
                == Some("project_demo::ledger"))
    );

    // 1. trout_surface
    let surface = extract_tool_json(&responses, 3);
    assert!(matches!(surface, JsonVal::Array(ref a) if !a.is_empty()));

    // 2. trout_verify
    let verify = extract_tool_json(&responses, 4);
    assert_eq!(
        json_obj_get(&verify, "verified").and_then(json_bool),
        Some(true)
    );
    assert!(json_obj_get(&verify, "symbols_with_obligations").is_some());
    assert!(json_obj_get(&verify, "symbols_without_obligations").is_some());
    assert!(json_obj_get(&verify, "total_obligations").is_some());
    let Some(JsonVal::Array(reports)) = json_obj_get(&verify, "reports") else {
        panic!("expected verify reports array inside response object: {verify:?}");
    };
    assert!(!reports.is_empty());
    assert!(
        reports
            .iter()
            .all(|r| json_obj_get(r, "status").and_then(json_str) == Some("proven")),
        "expected all project_demo functions proven: {reports:?}"
    );

    // 3-6. trout_effects, trout_layout, trout_trust_audit, trout_definition
    assert!(json_obj_get(&extract_tool_json(&responses, 5), "main").is_some());
    assert!(
        json_obj_get(
            &extract_tool_json(&responses, 6),
            "pkg__project_demo__ledger__Account"
        )
        .is_some()
    );
    assert!(matches!(
        extract_tool_json(&responses, 7),
        JsonVal::Array(_)
    ));
    let def = extract_tool_json(&responses, 8);
    assert!(matches!(def, JsonVal::Array(ref a) if !a.is_empty()));

    // 7. trout_check
    let check = extract_tool_json(&responses, 9);
    assert_eq!(json_obj_get(&check, "ok").and_then(json_bool), Some(true));

    // 8. trout_run (live native Cranelift execution of examples/project_demo!)
    let run = extract_tool_json(&responses, 10);
    assert_eq!(json_obj_get(&run, "exit_code").and_then(json_int), Some(0));
    assert_eq!(
        json_obj_get(&run, "backend").and_then(json_str),
        Some("cranelift")
    );
    let stdout = json_obj_get(&run, "stdout")
        .and_then(json_str)
        .unwrap_or("");
    assert!(
        !stdout.is_empty(),
        "expected program output from project_demo"
    );

    // 9. trout_test (live native @test + @sim_test execution!)
    let test = extract_tool_json(&responses, 11);
    assert_eq!(json_obj_get(&test, "ok").and_then(json_bool), Some(true));
    assert!(
        json_obj_get(&test, "passed")
            .and_then(json_int)
            .unwrap_or(0)
            >= 4,
        "expected >= 4 passing tests: {test:?}"
    );
    assert_eq!(json_obj_get(&test, "failed").and_then(json_int), Some(0));

    // 10. trout_sim
    let sim = extract_tool_json(&responses, 12);
    assert_eq!(
        json_obj_get(&sim, "deterministic").and_then(json_bool),
        Some(true)
    );
    assert_eq!(json_obj_get(&sim, "ok").and_then(json_bool), Some(true));

    // 11. trout_fmt
    let fmt = extract_tool_json(&responses, 13);
    assert_eq!(
        json_obj_get(&fmt, "formatted_ok").and_then(json_bool),
        Some(true)
    );

    // 12. trout_spec_lock
    let lock = extract_tool_json(&responses, 14);
    assert_eq!(json_obj_get(&lock, "ok").and_then(json_bool), Some(true));
    let closures = json_obj_get(&lock, "spec_closures").unwrap();
    assert!(json_obj_get(closures, "math.prefix").is_some());
}

#[test]
fn official_trout_agent_skill_is_well_formed_and_code_examples_verify_and_test() {
    let root = repo_root();
    let skill_path = root.join("skills/trout/SKILL.md");
    let content = std::fs::read_to_string(&skill_path).expect("read skills/trout/SKILL.md");

    // 1. Frontmatter & conciseness checks
    assert!(
        content.starts_with("---\n"),
        "SKILL.md must begin with YAML frontmatter"
    );
    assert!(content.contains("name: trout\n"));
    assert!(content.contains("description: "));
    let line_count = content.lines().count();
    assert!(
        line_count < 500,
        "SKILL.md must stay concise (<500 lines), got {line_count}"
    );

    // 2. Documents every MCP tool
    for tool in [
        "trout_surface",
        "trout_verify",
        "trout_effects",
        "trout_layout",
        "trout_trust_audit",
        "trout_definition",
        "trout_namespace",
        "trout_check",
        "trout_test",
        "trout_run",
        "trout_sim",
        "trout_fmt",
        "trout_spec_lock",
    ] {
        assert!(
            content.contains(tool),
            "skills/trout/SKILL.md must document `{tool}`"
        );
    }

    // 3. Extract every ```trout fenced block and verify every one parses cleanly
    let mut blocks = Vec::new();
    let mut in_trout_block = false;
    let mut cur = String::new();
    for line in content.lines() {
        if !in_trout_block && line.trim() == "```trout" {
            in_trout_block = true;
            cur.clear();
        } else if in_trout_block && line.trim() == "```" {
            in_trout_block = false;
            blocks.push(cur.clone());
        } else if in_trout_block {
            cur.push_str(line);
            cur.push('\n');
        }
    }
    assert!(
        blocks.len() >= 2,
        "expected at least 2 trout code blocks in SKILL.md, found {}",
        blocks.len()
    );

    for (idx, src) in blocks.iter().enumerate() {
        trout_syntax::parse_source(src).unwrap_or_else(|e| {
            panic!("SKILL.md trout block #{idx} failed to parse: {}", e.message)
        });
    }

    // 4. Verify & run `@test` on the full runnable example block via the real `trout` CLI!
    let runnable_block = blocks
        .iter()
        .find(|b| b.contains("@test"))
        .expect("SKILL.md must include a runnable @test Trout example");
    let tmp_dir = std::env::temp_dir().join(format!("trout_skill_val_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp_dir);
    std::fs::create_dir_all(&tmp_dir).unwrap();
    let sample_file = tmp_dir.join("skill_example.tr");
    std::fs::write(&sample_file, runnable_block).unwrap();

    for subcmd in ["check", "verify", "test"] {
        let out = Command::new(trout_bin())
            .arg(subcmd)
            .arg("--json")
            .arg(&sample_file)
            .output()
            .expect("run trout CLI on SKILL.md example");
        assert!(
            out.status.success(),
            "trout {subcmd} failed on SKILL.md example:\nstdout: {}\nstderr: {}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
    }

    let fmt_out = Command::new(trout_bin())
        .args(["fmt", "--check"])
        .arg(&sample_file)
        .output()
        .expect("run trout fmt --check on SKILL.md example");
    assert!(
        fmt_out.status.success(),
        "SKILL.md runnable example must be canonically formatted:\n{}",
        String::from_utf8_lossy(&fmt_out.stderr)
    );

    let _ = std::fs::remove_dir_all(&tmp_dir);
}

#[test]
fn trout_lsp_binary_end_to_end_v02_intelligence() {
    fn frame(json: &str) -> String {
        format!("Content-Length: {}\r\n\r\n{}", json.len(), json)
    }

    let src = "pub fn safe_inc(x: i64) -> i64\n  req x >= 0 && x <= 100\n  ens ret == x + 1\n{\n    let y = x + 1\n    y\n}\n";
    let esc = src.replace('\n', "\\n");
    let uri = "file:///lsp_e2e.tr";

    let input = [
        frame(r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{}}"#),
        frame(&format!(
            r#"{{"jsonrpc":"2.0","method":"textDocument/didOpen","params":{{"textDocument":{{"uri":"{uri}","languageId":"trout","version":1,"text":"{esc}"}}}}}}"#
        )),
        frame(&format!(
            r#"{{"jsonrpc":"2.0","id":2,"method":"textDocument/semanticTokens/full","params":{{"textDocument":{{"uri":"{uri}"}}}}}}"#
        )),
        frame(&format!(
            r#"{{"jsonrpc":"2.0","id":3,"method":"textDocument/inlayHint","params":{{"textDocument":{{"uri":"{uri}"}},"range":{{"start":{{"line":0,"character":0}},"end":{{"line":10,"character":0}}}}}}}}"#
        )),
        frame(&format!(
            r#"{{"jsonrpc":"2.0","id":4,"method":"trout/proofStatus","params":{{"textDocument":{{"uri":"{uri}"}}}}}}"#
        )),
        frame(r#"{"jsonrpc":"2.0","id":5,"method":"shutdown","params":null}"#),
        frame(r#"{"jsonrpc":"2.0","method":"exit","params":null}"#),
    ]
    .concat();

    let mut child = Command::new(trout_bin())
        .arg("lsp")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn trout lsp");

    {
        let stdin = child.stdin.as_mut().expect("stdin");
        stdin.write_all(input.as_bytes()).expect("write lsp frames");
    }

    let output = child.wait_with_output().expect("wait trout lsp");
    assert!(
        output.status.success(),
        "trout lsp failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let out_str = String::from_utf8(output.stdout).expect("utf8 lsp stdout");
    assert!(out_str.contains("\"semanticTokensProvider\""));
    assert!(out_str.contains("\"inlayHintProvider\":true"));
    assert!(out_str.contains("\"referencesProvider\":true"));
    assert!(out_str.contains("\"renameProvider\""));
    assert!(out_str.contains("\"codeActionProvider\""));
    assert!(out_str.contains("[✓ proven ("));
    assert!(out_str.contains("\": i64\""));
    assert!(out_str.contains("\"status\":\"proven\""));
}
