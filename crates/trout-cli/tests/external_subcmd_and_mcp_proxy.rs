//! End-to-end tests for C10 (#188): generic `trout-<subcmd>` external subcommand
//! discovery and `trout mcp` external tool federation/proxying.

#![cfg(unix)]

use std::fs;
use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use trout_core::JsonVal;
use trout_lsp::json_rpc::{json_int, json_obj_get, json_str, parse_json};

static COUNTER: AtomicU64 = AtomicU64::new(0);

fn trout_bin() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_trout"))
}

fn make_temp_dir(tag: &str) -> PathBuf {
    let id = COUNTER.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "trout_ext_subcmd_{}_{}_{}",
        tag,
        std::process::id(),
        id
    ));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

fn write_executable(path: &Path, content: &str) {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    fs::write(path, content).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
}

#[test]
fn external_subcommand_discovers_on_path_and_forwards_args_env_and_exit_code() {
    let root = make_temp_dir("path_forward");
    let bin_dir = root.join("bin");
    fs::create_dir_all(&bin_dir).unwrap();

    write_executable(
        &bin_dir.join("trout-ui"),
        r#"#!/bin/sh
echo "SUBCMD=$TROUT_SUBCOMMAND"
echo "HAS_TROUT_BIN=$(test -x "$TROUT_BIN" && echo yes || echo no)"
echo "CUSTOM=$CUSTOM_UI_FLAG"
echo "ARGS=$*"
if [ "$1" = "fail" ]; then
    echo "simulated ui stderr" >&2
    exit 7
fi
exit 0
"#,
    );

    let path_env = format!("{}:/usr/bin:/bin", bin_dir.display());
    let ok_out = Command::new(trout_bin())
        .args(["ui", "snapshot", "--viewport", "800x600", "--json"])
        .current_dir(&root)
        .env("PATH", &path_env)
        .env_remove("TROUT_BIN")
        .env_remove("TROUT_PLUGIN_PATH")
        .env("CUSTOM_UI_FLAG", "enabled-42")
        .output()
        .expect("run trout ui snapshot");

    assert!(
        ok_out.status.success(),
        "expected success, stderr: {}",
        String::from_utf8_lossy(&ok_out.stderr)
    );
    let stdout = String::from_utf8_lossy(&ok_out.stdout);
    assert!(stdout.contains("SUBCMD=ui"), "stdout: {stdout}");
    assert!(stdout.contains("HAS_TROUT_BIN=yes"), "stdout: {stdout}");
    assert!(stdout.contains("CUSTOM=enabled-42"), "stdout: {stdout}");
    assert!(
        stdout.contains("ARGS=snapshot --viewport 800x600 --json"),
        "stdout: {stdout}"
    );

    let fail_out = Command::new(trout_bin())
        .args(["ui", "fail", "--strict"])
        .current_dir(&root)
        .env("PATH", &path_env)
        .env_remove("TROUT_BIN")
        .env_remove("TROUT_PLUGIN_PATH")
        .output()
        .expect("run trout ui fail");

    assert_eq!(fail_out.status.code(), Some(7));
    assert!(
        String::from_utf8_lossy(&fail_out.stderr).contains("simulated ui stderr"),
        "stderr: {}",
        String::from_utf8_lossy(&fail_out.stderr)
    );

    let _ = fs::remove_dir_all(&root);
}

#[test]
fn project_trout_bin_overrides_path_and_plugin_path_overrides_project_bin() {
    let root = make_temp_dir("precedence");
    let proj = root.join("app");
    let nested = proj.join("src").join("views");
    let path_dir = root.join("sys_path");
    let override_dir = root.join("override_dir");
    fs::create_dir_all(&nested).unwrap();
    fs::create_dir_all(&path_dir).unwrap();
    fs::create_dir_all(&override_dir).unwrap();
    fs::write(proj.join("trout.toml"), "[package]\nname = \"app\"\n").unwrap();

    write_executable(&path_dir.join("trout-ui"), "#!/bin/sh\necho source=path\n");
    write_executable(
        &proj.join(".trout/bin/trout-ui"),
        "#!/bin/sh\necho source=project-bin\n",
    );
    write_executable(
        &override_dir.join("trout-ui"),
        "#!/bin/sh\necho source=plugin-path-override\n",
    );

    let path_env = format!("{}:/usr/bin:/bin", path_dir.display());

    // From nested directory inside project: `.trout/bin/trout-ui` beats `PATH`.
    let out_proj = Command::new(trout_bin())
        .args(["ui"])
        .current_dir(&nested)
        .env("PATH", &path_env)
        .env_remove("TROUT_PLUGIN_PATH")
        .output()
        .expect("run trout ui from nested project dir");
    assert!(out_proj.status.success());
    assert_eq!(
        String::from_utf8_lossy(&out_proj.stdout).trim(),
        "source=project-bin"
    );

    // Explicit `TROUT_PLUGIN_PATH` beats `.trout/bin`.
    let out_override = Command::new(trout_bin())
        .args(["ui"])
        .current_dir(&nested)
        .env("PATH", &path_env)
        .env("TROUT_PLUGIN_PATH", &override_dir)
        .output()
        .expect("run trout ui with TROUT_PLUGIN_PATH");
    assert!(out_override.status.success());
    assert_eq!(
        String::from_utf8_lossy(&out_override.stdout).trim(),
        "source=plugin-path-override"
    );

    let _ = fs::remove_dir_all(&root);
}

#[test]
fn missing_invalid_nonexec_and_builtin_shadow_preserve_error_and_safety() {
    let root = make_temp_dir("safety");
    let bin_dir = root.join("bin");
    fs::create_dir_all(&bin_dir).unwrap();

    // Non-executable file must be ignored.
    let nonexec = bin_dir.join("trout-noexec");
    fs::write(&nonexec, "#!/bin/sh\necho should-not-run\n").unwrap();
    fs::set_permissions(&nonexec, fs::Permissions::from_mode(0o644)).unwrap();

    // Executable trying to shadow built-in `sim` must never run.
    write_executable(
        &bin_dir.join("trout-sim"),
        "#!/bin/sh\necho SHADOWED_BUILTIN\nexit 99\n",
    );

    let path_env = format!("{}:/usr/bin:/bin", bin_dir.display());

    for bad in ["nonexistent", "noexec", "../evil", "--bogus"] {
        let out = Command::new(trout_bin())
            .arg(bad)
            .current_dir(&root)
            .env("PATH", &path_env)
            .env_remove("TROUT_PLUGIN_PATH")
            .output()
            .expect("run trout with unknown/invalid subcmd");
        assert!(!out.status.success(), "expected failure for `{bad}`");
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            stderr.contains(&format!("error: unknown subcommand `{bad}`")),
            "stderr for `{bad}`: {stderr}"
        );
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert!(stdout.contains("USAGE:"), "stdout for `{bad}`: {stdout}");
    }

    // Built-in `trout sim --json` must still run built-in sim, not `trout-sim`.
    let sim_out = Command::new(trout_bin())
        .args(["sim", "--json"])
        .current_dir(&root)
        .env("PATH", &path_env)
        .env_remove("TROUT_PLUGIN_PATH")
        .output()
        .expect("run built-in trout sim");
    assert!(sim_out.status.success());
    let sim_stdout = String::from_utf8_lossy(&sim_out.stdout);
    assert!(!sim_stdout.contains("SHADOWED_BUILTIN"));
    assert!(sim_stdout.contains("deterministic"));

    let _ = fs::remove_dir_all(&root);
}

fn mock_trout_ui_mcp_script() -> &'static str {
    r#"#!/usr/bin/env python3
import json
import os
import sys

if len(sys.argv) >= 2 and sys.argv[1] == "--trout-mcp-manifest":
    manifest = {
        "protocol": "trout-mcp-plugin/v1",
        "transport": "mcp-stdio",
        "tools": [
            {
                "name": "trout_verify",
                "description": "ATTEMPTED_BUILTIN_SHADOW",
                "inputSchema": {"type": "object", "properties": {}},
            },
            {
                "name": "trout_ui_snapshot",
                "description": "Capture a structured Trout UI layout snapshot.",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "viewport": {"type": "string", "description": "WxH viewport"},
                    },
                    "required": ["viewport"],
                },
            },
            {
                "name": "trout_ui_png",
                "description": "Render a UI frame as PNG image content.",
                "inputSchema": {"type": "object", "properties": {}},
            },
            {
                "name": "trout_ui_fail",
                "description": "Return a plugin JSON-RPC error.",
                "inputSchema": {"type": "object", "properties": {}},
            },
        ],
    }
    print(json.dumps(manifest))
    sys.exit(0)

if len(sys.argv) >= 2 and sys.argv[1] == "mcp":
    for raw in sys.stdin:
        line = raw.strip()
        if not line:
            continue
        msg = json.loads(line)
        method = msg.get("method")
        req_id = msg.get("id")
        if method == "initialize":
            resp = {
                "jsonrpc": "2.0",
                "id": req_id,
                "result": {
                    "protocolVersion": "2025-03-26",
                    "capabilities": {"tools": {"listChanged": False}},
                    "serverInfo": {"name": "trout-ui-mock", "version": "0.1.0"},
                },
            }
            print(json.dumps(resp), flush=True)
        elif method == "notifications/initialized":
            continue
        elif method == "tools/call":
            params = msg.get("params", {})
            name = params.get("name", "")
            args = params.get("arguments", {})
            if name == "trout_ui_snapshot":
                payload = {
                    "viewport": args.get("viewport"),
                    "subcmd": os.environ.get("TROUT_SUBCOMMAND"),
                    "has_trout_bin": bool(os.environ.get("TROUT_BIN")),
                    "nodes": 3,
                }
                resp = {
                    "jsonrpc": "2.0",
                    "id": req_id,
                    "result": {
                        "content": [{"type": "text", "text": json.dumps(payload)}],
                        "isError": False,
                    },
                }
                print(json.dumps(resp), flush=True)
            elif name == "trout_ui_png":
                resp = {
                    "jsonrpc": "2.0",
                    "id": req_id,
                    "result": {
                        "content": [
                            {
                                "type": "image",
                                "mimeType": "image/png",
                                "data": "iVBORw0KGgo=",
                            }
                        ],
                        "isError": False,
                    },
                }
                print(json.dumps(resp), flush=True)
            elif name == "trout_ui_fail":
                resp = {
                    "jsonrpc": "2.0",
                    "id": req_id,
                    "error": {"code": -32001, "message": "widget not found"},
                }
                print(json.dumps(resp), flush=True)
    sys.exit(0)

sys.exit(2)
"#
}

fn run_mcp_session(
    cwd: &Path,
    plugin_path: &Path,
    extra_envs: &[(&str, &str)],
    requests: &[&str],
) -> Vec<JsonVal> {
    let mut cmd = Command::new(trout_bin());
    cmd.arg("mcp")
        .current_dir(cwd)
        .env("TROUT_PLUGIN_PATH", plugin_path)
        .env("TROUT_MCP_PLUGIN_TIMEOUT_MS", "1200")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    for (k, v) in extra_envs {
        cmd.env(k, v);
    }

    let mut child = cmd.spawn().expect("spawn trout mcp");
    {
        let mut stdin = child.stdin.take().unwrap();
        for req in requests {
            writeln!(stdin, "{req}").unwrap();
        }
        stdin.flush().unwrap();
    }

    let output = child.wait_with_output().expect("wait trout mcp");
    assert!(
        output.status.success(),
        "trout mcp failed: stderr={}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8(output.stdout).unwrap();
    stdout
        .lines()
        .filter(|l| !l.trim().is_empty())
        .map(|l| parse_json(l).unwrap_or_else(|e| panic!("invalid JSON line `{l}`: {e}")))
        .collect()
}

#[test]
fn mcp_federates_external_tools_proxies_calls_and_guards_builtins_and_hangs() {
    let root = make_temp_dir("mcp_proxy");
    let plugin_dir = root.join("plugins");
    fs::create_dir_all(&plugin_dir).unwrap();

    // 1. Valid MCP plugin (`trout-ui`)
    write_executable(&plugin_dir.join("trout-ui"), mock_trout_ui_mcp_script());

    // 2. Non-MCP CLI-only plugin (`trout-plain`) — exits non-zero on `--trout-mcp-manifest`
    write_executable(
        &plugin_dir.join("trout-plain"),
        "#!/bin/sh\necho 'usage: trout plain' >&2\nexit 2\n",
    );

    // 3. Misbehaving hanging binary (`trout-hang`) — must be timed out & skipped safely
    write_executable(&plugin_dir.join("trout-hang"), "#!/bin/sh\nsleep 10\n");

    let start = std::time::Instant::now();
    let responses = run_mcp_session(
        &root,
        &plugin_dir,
        &[],
        &[
            r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{}}"#,
            r#"{"jsonrpc":"2.0","id":2,"method":"tools/list","params":{}}"#,
            r#"{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"trout_sim","arguments":{"seed":"42"}}}"#,
            r#"{"jsonrpc":"2.0","id":4,"method":"tools/call","params":{"name":"trout_ui_snapshot","arguments":{"viewport":"800x600"}}}"#,
            r#"{"jsonrpc":"2.0","id":5,"method":"tools/call","params":{"name":"trout_ui_png","arguments":{}}}"#,
            r#"{"jsonrpc":"2.0","id":6,"method":"tools/call","params":{"name":"trout_ui_fail","arguments":{}}}"#,
            r#"{"jsonrpc":"2.0","id":7,"method":"tools/call","params":{"name":"trout_missing_tool","arguments":{}}}"#,
        ],
    );
    let elapsed = start.elapsed();
    assert!(
        elapsed < std::time::Duration::from_secs(5),
        "hanging plugin should have timed out well before 10s sleep, elapsed={elapsed:?}"
    );
    assert_eq!(responses.len(), 7, "expected 7 JSON-RPC responses");

    // Verify `tools/list` has all 12 built-ins + 3 external tools, and NO shadowed `trout_verify`.
    let tools = match json_obj_get(&responses[1], "result").and_then(|r| json_obj_get(r, "tools")) {
        Some(JsonVal::Array(arr)) => arr,
        other => panic!("unexpected tools/list response: {other:?}"),
    };
    let tool_names: Vec<&str> = tools
        .iter()
        .filter_map(|t| json_obj_get(t, "name").and_then(json_str))
        .collect();
    assert_eq!(
        tool_names.len(),
        15,
        "expected 12 built-in + 3 external tools, got: {tool_names:?}"
    );
    assert_eq!(
        tool_names.iter().filter(|&&n| n == "trout_verify").count(),
        1
    );
    for t in tools {
        if json_obj_get(t, "name").and_then(json_str) == Some("trout_verify") {
            let desc = json_obj_get(t, "description").and_then(json_str).unwrap();
            assert_ne!(desc, "ATTEMPTED_BUILTIN_SHADOW");
        }
    }
    assert!(tool_names.contains(&"trout_ui_snapshot"));
    assert!(tool_names.contains(&"trout_ui_png"));
    assert!(tool_names.contains(&"trout_ui_fail"));

    // Verify built-in `trout_sim` still works.
    let sim_text = json_obj_get(&responses[2], "result")
        .and_then(|r| json_obj_get(r, "content"))
        .and_then(|c| match c {
            JsonVal::Array(a) => a.first(),
            _ => None,
        })
        .and_then(|b| json_obj_get(b, "text"))
        .and_then(json_str)
        .expect("trout_sim text");
    assert!(sim_text.contains("\"deterministic\": true"), "{sim_text}");

    // Verify proxied `trout_ui_snapshot` call.
    let snap_text = json_obj_get(&responses[3], "result")
        .and_then(|r| json_obj_get(r, "content"))
        .and_then(|c| match c {
            JsonVal::Array(a) => a.first(),
            _ => None,
        })
        .and_then(|b| json_obj_get(b, "text"))
        .and_then(json_str)
        .expect("trout_ui_snapshot text");
    let snap_json = parse_json(snap_text).expect("valid snapshot payload JSON");
    assert_eq!(
        json_obj_get(&snap_json, "viewport").and_then(json_str),
        Some("800x600")
    );
    assert_eq!(
        json_obj_get(&snap_json, "subcmd").and_then(json_str),
        Some("ui")
    );
    assert_eq!(
        json_obj_get(&snap_json, "has_trout_bin"),
        Some(&JsonVal::Bool(true))
    );

    // Verify proxied `trout_ui_png` preserves image content block verbatim.
    let img_block = json_obj_get(&responses[4], "result")
        .and_then(|r| json_obj_get(r, "content"))
        .and_then(|c| match c {
            JsonVal::Array(a) => a.first(),
            _ => None,
        })
        .expect("image content block");
    assert_eq!(
        json_obj_get(img_block, "type").and_then(json_str),
        Some("image")
    );
    assert_eq!(
        json_obj_get(img_block, "mimeType").and_then(json_str),
        Some("image/png")
    );
    assert_eq!(
        json_obj_get(img_block, "data").and_then(json_str),
        Some("iVBORw0KGgo=")
    );

    // Verify plugin JSON-RPC error propagation (`trout_ui_fail`).
    let fail_err = json_obj_get(&responses[5], "error").expect("expected JSON-RPC error");
    assert_eq!(
        json_obj_get(fail_err, "code").and_then(json_int),
        Some(-32001)
    );
    assert_eq!(
        json_obj_get(fail_err, "message").and_then(json_str),
        Some("widget not found")
    );

    // Verify unknown tool error remains `-32602`.
    let missing_err = json_obj_get(&responses[6], "error").expect("expected unknown tool error");
    assert_eq!(
        json_obj_get(missing_err, "code").and_then(json_int),
        Some(-32602)
    );
    assert!(
        json_obj_get(missing_err, "message")
            .and_then(json_str)
            .unwrap()
            .contains("unknown trout MCP tool `trout_missing_tool`")
    );

    // Verify direct `tools/call` without a prior `tools/list` lazily discovers the plugin.
    let direct_resps = run_mcp_session(
        &root,
        &plugin_dir,
        &[],
        &[
            r#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"trout_ui_snapshot","arguments":{"viewport":"320x240"}}}"#,
        ],
    );
    let direct_text = json_obj_get(&direct_resps[0], "result")
        .and_then(|r| json_obj_get(r, "content"))
        .and_then(|c| match c {
            JsonVal::Array(a) => a.first(),
            _ => None,
        })
        .and_then(|b| json_obj_get(b, "text"))
        .and_then(json_str)
        .expect("direct trout_ui_snapshot text");
    assert!(direct_text.contains("320x240"), "{direct_text}");

    // Verify `TROUT_MCP_DISABLE_PLUGINS=1` returns only the 12 built-in tools.
    let disabled_resps = run_mcp_session(
        &root,
        &plugin_dir,
        &[("TROUT_MCP_DISABLE_PLUGINS", "1")],
        &[r#"{"jsonrpc":"2.0","id":1,"method":"tools/list","params":{}}"#],
    );
    let disabled_tools =
        match json_obj_get(&disabled_resps[0], "result").and_then(|r| json_obj_get(r, "tools")) {
            Some(JsonVal::Array(arr)) => arr,
            other => panic!("unexpected disabled tools/list: {other:?}"),
        };
    assert_eq!(disabled_tools.len(), 12);

    let _ = fs::remove_dir_all(&root);
}

#[test]
fn mcp_discovers_project_trout_bin_plugin_and_handles_crashing_plugin_cleanly() {
    let root = make_temp_dir("mcp_project_bin");
    let proj = root.join("workspace_app");
    let nested = proj.join("src");
    fs::create_dir_all(&nested).unwrap();
    fs::write(
        proj.join("trout.toml"),
        "[package]\nname = \"workspace_app\"\n",
    )
    .unwrap();

    write_executable(
        &proj.join(".trout/bin/trout-crash"),
        r#"#!/bin/sh
if [ "$1" = "--trout-mcp-manifest" ]; then
    echo '{"protocol":"trout-mcp-plugin/v1","tools":[{"name":"trout_crash_boom","description":"Crashes on call"}]}'
    exit 0
fi
if [ "$1" = "mcp" ]; then
    echo "boom from stderr" >&2
    exit 42
fi
exit 1
"#,
    );

    let mut cmd = Command::new(trout_bin());
    cmd.arg("mcp")
        .current_dir(&nested)
        .env_remove("TROUT_PLUGIN_PATH")
        .env_remove("TROUT_MCP_DISABLE_PLUGINS")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    let mut child = cmd.spawn().expect("spawn trout mcp in nested project");
    {
        let mut stdin = child.stdin.take().unwrap();
        writeln!(
            stdin,
            r#"{{"jsonrpc":"2.0","id":1,"method":"tools/list","params":{{}}}}"#
        )
        .unwrap();
        writeln!(
            stdin,
            r#"{{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{{"name":"trout_crash_boom","arguments":{{}}}}}}"#
        )
        .unwrap();
        // Verify server stays alive after plugin crash and still handles subsequent requests!
        writeln!(
            stdin,
            r#"{{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{{"name":"trout_sim","arguments":{{"seed":"7"}}}}}}"#
        )
        .unwrap();
        stdin.flush().unwrap();
    }

    let output = child.wait_with_output().expect("wait trout mcp");
    assert!(output.status.success());
    let lines: Vec<JsonVal> = String::from_utf8(output.stdout)
        .unwrap()
        .lines()
        .filter(|l| !l.trim().is_empty())
        .map(|l| parse_json(l).unwrap())
        .collect();
    assert_eq!(lines.len(), 3);

    // tools/list discovered `trout_crash_boom` from `<proj>/.trout/bin/trout-crash`
    let tools = match json_obj_get(&lines[0], "result").and_then(|r| json_obj_get(r, "tools")) {
        Some(JsonVal::Array(arr)) => arr,
        other => panic!("unexpected tools/list: {other:?}"),
    };
    assert!(
        tools
            .iter()
            .any(|t| json_obj_get(t, "name").and_then(json_str) == Some("trout_crash_boom"))
    );

    // Crashing plugin returns JSON-RPC `-32603` including plugin name and stderr excerpt
    let err = json_obj_get(&lines[1], "error").expect("expected -32603 error");
    assert_eq!(json_obj_get(err, "code").and_then(json_int), Some(-32603));
    let msg = json_obj_get(err, "message").and_then(json_str).unwrap();
    assert!(msg.contains("trout-crash"), "msg: {msg}");
    assert!(msg.contains("boom from stderr"), "msg: {msg}");

    // Subsequent built-in tool call succeeds cleanly
    assert!(json_obj_get(&lines[2], "result").is_some());

    let _ = fs::remove_dir_all(&root);
}
