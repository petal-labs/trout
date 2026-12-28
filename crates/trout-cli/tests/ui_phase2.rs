//! Phase 2 (`#196`) CI verification for `packages/trout-ui`:
//! 1. API Rules AST enforcement on `View[Msg]` public widgets:
//!    - Uniform argument order: `(key, [content], opts, [msg])`
//!    - No styled / indexed / closure duplicate variants
//!    - Mandatory key + accessibility name on interactive widgets
//! 2. Formatting, strict verification (0 unknowns, 0 refutations, 0 `@unverified`),
//!    and Cranelift + LLVM `--release` tests for `packages/trout-ui` (0-fps idle,
//!    4 frame kinds, hit testing, focus traversal, accessibility tree, UI linter)
//!    and `packages/trout-ui/examples/todo`.
//! 3. End-to-end C10 external subcommand (`trout ui snapshot|act|lint|preview`) and
//!    `trout mcp` federation (`trout_ui_snapshot`, `trout_ui_act`, `trout_ui_lint`,
//!    `trout_ui_preview`) driving the Todo app headlessly with no window.
//! 4. Self-contained Trout UI skill page (`skills/trout/UI.md`) linked from `skills/trout/SKILL.md`.

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Mutex;
use trout_core::JsonVal;
use trout_lsp::json_rpc::{json_bool, json_int, json_obj_get, json_str, parse_json};
use trout_syntax::ast::{ImplMemberKind, Param, ParamType, TopItemKind, TypeKind};
use trout_syntax::parse_source;

static PHASE2_TEST_LOCK: Mutex<()> = Mutex::new(());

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

fn param_type_str(ty: &ParamType) -> String {
    match ty {
        ParamType::Type(te) => match &te.kind {
            TypeKind::Named { path, .. } => path.display_str(),
            _ => String::new(),
        },
        ParamType::StackPool => "@stack".to_string(),
    }
}

#[test]
fn trout_ui_public_widgets_enforce_uniform_argument_order_and_no_variants() {
    let view_path = repo_root().join("packages/trout-ui/src/view.tr");
    let src = fs::read_to_string(&view_path).expect("read view.tr");
    let ast = parse_source(&src).expect("parse view.tr");

    let mut checked_widgets = Vec::new();
    let mut interactive_widgets = Vec::new();
    let forbidden_suffixes = [
        "_styled",
        "_indexed",
        "_closure",
        "_callback",
        "_cb",
        "_with_",
    ];

    for item in &ast.items {
        if let TopItemKind::Impl(imp) = &item.kind {
            if imp.path.display_str() != "View" {
                continue;
            }
            for member in &imp.members {
                if !member.is_pub {
                    continue;
                }
                let ImplMemberKind::Fn(f) = &member.kind else {
                    continue;
                };
                let name = f.sig.name.as_str();
                if matches!(name, "end" | "message_at" | "finish") {
                    continue;
                }
                for bad in forbidden_suffixes {
                    assert!(
                        !name.contains(bad),
                        "widget `{name}` violates API Rule #2 (no styled/indexed/closure variant `{bad}`)"
                    );
                }

                let params: Vec<(&str, &ParamType)> = f
                    .sig
                    .params
                    .iter()
                    .filter_map(|p| match p {
                        Param::Named { name, ty, .. } => Some((name.as_str(), ty)),
                        Param::Receiver { .. } => None,
                    })
                    .collect();
                assert!(
                    params.len() >= 2 && params.len() <= 4,
                    "widget `{name}` has {} params; expected 2..=4 in `(key, [content], opts, [msg])` order",
                    params.len()
                );

                // Rule 1: First non-self parameter MUST be `key: Str`.
                assert_eq!(
                    params[0].0, "key",
                    "widget `{name}` param 0 must be named `key`"
                );
                assert_eq!(
                    param_type_str(params[0].1),
                    "Str",
                    "widget `{name}` `key` param must have type `Str`"
                );

                // Verify exact order of remaining params: optional `content`, required `opts: frame::Opts`, optional `msg: Msg`.
                match params.len() {
                    2 => {
                        // Container: (key, opts)
                        assert_eq!(
                            params[1].0, "opts",
                            "widget `{name}` param 1 must be `opts`"
                        );
                        assert_eq!(param_type_str(params[1].1), "frame::Opts");
                    }
                    3 => {
                        // Content leaf: (key, content, opts)
                        assert_eq!(
                            params[1].0, "content",
                            "widget `{name}` param 1 must be `content`"
                        );
                        assert_eq!(
                            params[2].0, "opts",
                            "widget `{name}` param 2 must be `opts`"
                        );
                        assert_eq!(param_type_str(params[2].1), "frame::Opts");
                    }
                    4 => {
                        // Interactive leaf: (key, content, opts, msg)
                        assert_eq!(
                            params[1].0, "content",
                            "widget `{name}` param 1 must be `content`"
                        );
                        // `text_field` takes the editable UTF-8 value as `Bytes`;
                        // its accessibility label is `key`.
                        let content_ty = if name == "text_field" { "Bytes" } else { "Str" };
                        assert_eq!(
                            param_type_str(params[1].1),
                            content_ty,
                            "interactive widget `{name}` must take an accessibility label `content: Str`"
                        );
                        assert_eq!(
                            params[2].0, "opts",
                            "widget `{name}` param 2 must be `opts`"
                        );
                        assert_eq!(param_type_str(params[2].1), "frame::Opts");
                        assert_eq!(params[3].0, "msg", "widget `{name}` param 3 must be `msg`");
                        assert_eq!(param_type_str(params[3].1), "Msg");
                        interactive_widgets.push(name.to_string());
                    }
                    _ => unreachable!(),
                }
                checked_widgets.push(name.to_string());
            }
        }
    }

    assert!(
        checked_widgets.len() >= 10,
        "expected >= 10 public widgets checked, got {checked_widgets:?}"
    );
    assert!(interactive_widgets.contains(&"button".to_string()));
    assert!(interactive_widgets.contains(&"checkbox".to_string()));
}

fn assert_strict_verified_zero_unknowns(manifest: &Path) {
    let out = Command::new(trout_bin())
        .current_dir(repo_root())
        .args(["verify", "--strict", "--json", manifest.to_str().unwrap()])
        .output()
        .expect("run trout verify --strict --json");
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        out.status.success(),
        "trout verify --strict failed for {}:\nstdout:\n{stdout}\nstderr:\n{stderr}",
        manifest.display()
    );
    let doc = parse_json(&stdout).expect("parse verify JSON");
    assert_eq!(
        json_obj_get(&doc, "verified").and_then(json_bool),
        Some(true)
    );
    let JsonVal::Array(pkgs) = json_obj_get(&doc, "package_counts").unwrap() else {
        panic!("missing package_counts");
    };
    for pkg in pkgs {
        assert_eq!(json_obj_get(pkg, "refuted").and_then(json_int), Some(0));
        assert_eq!(json_obj_get(pkg, "unknown").and_then(json_int), Some(0));
        assert_eq!(
            json_obj_get(pkg, "trust_exempt").and_then(json_int),
            Some(0)
        );
    }
}

#[test]
fn trout_ui_phase2_formats_verifies_strictly_and_passes_todo_tests() {
    let _guard = PHASE2_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let root = repo_root();
    let ui_dir = root.join("packages/trout-ui");
    let files = [
        ui_dir.join("src/frame.tr"),
        ui_dir.join("src/layout.tr"),
        ui_dir.join("src/draw.tr"),
        ui_dir.join("src/core_step.tr"),
        ui_dir.join("src/a11y.tr"),
        ui_dir.join("src/view.tr"),
        ui_dir.join("src/ansi.tr"),
        ui_dir.join("src/test_host.tr"),
        ui_dir.join("src/engine.tr"),
        ui_dir.join("src/inspect.tr"),
        ui_dir.join("src/lib.tr"),
        ui_dir.join("examples/todo/src/main.tr"),
    ];

    let mut fmt_cmd = Command::new(trout_bin());
    fmt_cmd.current_dir(&root).args(["fmt", "--check"]);
    for f in &files {
        fmt_cmd.arg(f);
    }
    let fmt_out = fmt_cmd.output().expect("run trout fmt --check");
    assert!(
        fmt_out.status.success(),
        "trout fmt --check failed:\n{}",
        String::from_utf8_lossy(&fmt_out.stderr)
    );

    assert_strict_verified_zero_unknowns(&ui_dir.join("trout.toml"));
    assert_strict_verified_zero_unknowns(&ui_dir.join("examples/todo/trout.toml"));

    for manifest in [
        ui_dir.join("trout.toml"),
        ui_dir.join("examples/todo/trout.toml"),
    ] {
        for (label, extra) in [
            ("cranelift", vec!["--backend", "cranelift"]),
            ("llvm-release", vec!["--release"]),
        ] {
            let mut cmd = Command::new(trout_bin());
            cmd.current_dir(&root)
                .arg("test")
                .args(&extra)
                .arg(&manifest);
            let out = cmd.output().expect("run trout test");
            assert!(
                out.status.success(),
                "trout test ({label}) failed for {}:\nstdout:\n{}\nstderr:\n{}",
                manifest.display(),
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            );
        }
    }
}

#[cfg(unix)]
#[test]
fn trout_ui_cli_and_mcp_proxy_drive_todo_app_headlessly() {
    let _guard = PHASE2_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let root = repo_root();
    let plugin_dir = root.join("packages/trout-ui/bin");
    let todo_manifest = root.join("packages/trout-ui/examples/todo/trout.toml");
    let session_file = std::env::temp_dir().join(format!(
        "trout_ui_phase2_session_{}.json",
        std::process::id()
    ));
    let _ = fs::remove_file(&session_file);

    // 1. `trout ui lint --json` -> 0 issues
    let lint_out = Command::new(trout_bin())
        .current_dir(&root)
        .env("TROUT_PLUGIN_PATH", &plugin_dir)
        .args([
            "ui",
            "lint",
            "--manifest",
            todo_manifest.to_str().unwrap(),
            "--json",
        ])
        .output()
        .expect("run trout ui lint");
    assert!(
        lint_out.status.success(),
        "trout ui lint failed:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&lint_out.stdout),
        String::from_utf8_lossy(&lint_out.stderr)
    );
    let lint_doc = parse_json(&String::from_utf8_lossy(&lint_out.stdout)).expect("parse lint JSON");
    assert_eq!(
        json_obj_get(&lint_doc, "ok").and_then(json_bool),
        Some(true)
    );
    assert_eq!(
        json_obj_get(&lint_doc, "issue_count").and_then(json_int),
        Some(0)
    );

    // 2. `trout ui snapshot --json` -> initial accessibility tree with integer rects
    let snap_out = Command::new(trout_bin())
        .current_dir(&root)
        .env("TROUT_PLUGIN_PATH", &plugin_dir)
        .args([
            "ui",
            "snapshot",
            "--manifest",
            todo_manifest.to_str().unwrap(),
            "--json",
        ])
        .output()
        .expect("run trout ui snapshot");
    assert!(snap_out.status.success());
    let snap_doc =
        parse_json(&String::from_utf8_lossy(&snap_out.stdout)).expect("parse snapshot JSON");
    let JsonVal::Array(nodes) = json_obj_get(&snap_doc, "nodes").unwrap() else {
        panic!("expected nodes array");
    };
    assert!(
        nodes
            .iter()
            .any(|n| json_obj_get(n, "key_path").and_then(json_str) == Some("root/header/add"))
    );
    assert!(
        nodes
            .iter()
            .any(|n| json_obj_get(n, "key_path").and_then(json_str)
                == Some("root/list/item_0/toggle"))
    );

    // 3. Multi-step stateful `trout ui act`: add task -> toggle item_1 -> clear_done
    let act1 = Command::new(trout_bin())
        .current_dir(&root)
        .env("TROUT_PLUGIN_PATH", &plugin_dir)
        .args([
            "ui",
            "act",
            "root/header/add",
            "--manifest",
            todo_manifest.to_str().unwrap(),
            "--session",
            session_file.to_str().unwrap(),
            "--reset",
            "--json",
        ])
        .output()
        .expect("run trout ui act add");
    assert!(act1.status.success());
    let act1_doc = parse_json(&String::from_utf8_lossy(&act1.stdout)).expect("parse act1");
    assert_eq!(
        json_obj_get(&act1_doc, "message").and_then(json_str),
        Some("AddTask")
    );
    assert_eq!(
        json_obj_get(&act1_doc, "frame_kind").and_then(json_str),
        Some("rebuild")
    );
    assert_eq!(
        json_obj_get(&act1_doc, "state").and_then(json_str),
        Some("total=4 remaining=3 filter=all")
    );

    let act2 = Command::new(trout_bin())
        .current_dir(&root)
        .env("TROUT_PLUGIN_PATH", &plugin_dir)
        .args([
            "ui",
            "act",
            "root/list/item_1/toggle",
            "--manifest",
            todo_manifest.to_str().unwrap(),
            "--session",
            session_file.to_str().unwrap(),
            "--json",
        ])
        .output()
        .expect("run trout ui act toggle");
    assert!(act2.status.success());
    let act2_doc = parse_json(&String::from_utf8_lossy(&act2.stdout)).expect("parse act2");
    assert_eq!(
        json_obj_get(&act2_doc, "state").and_then(json_str),
        Some("total=4 remaining=2 filter=all")
    );

    let act3 = Command::new(trout_bin())
        .current_dir(&root)
        .env("TROUT_PLUGIN_PATH", &plugin_dir)
        .args([
            "ui",
            "act",
            "root/filters/clear_done",
            "--manifest",
            todo_manifest.to_str().unwrap(),
            "--session",
            session_file.to_str().unwrap(),
            "--json",
        ])
        .output()
        .expect("run trout ui act clear_done");
    assert!(act3.status.success());
    let act3_doc = parse_json(&String::from_utf8_lossy(&act3.stdout)).expect("parse act3");
    assert_eq!(
        json_obj_get(&act3_doc, "state").and_then(json_str),
        Some("total=2 remaining=2 filter=all")
    );

    // Unknown key path returns non-zero exit with ok=false
    let bad_act = Command::new(trout_bin())
        .current_dir(&root)
        .env("TROUT_PLUGIN_PATH", &plugin_dir)
        .args([
            "ui",
            "act",
            "root/does/not/exist",
            "--manifest",
            todo_manifest.to_str().unwrap(),
            "--json",
        ])
        .output()
        .expect("run bad act");
    assert!(!bad_act.status.success());

    // 4. `trout ui preview` renders deterministic UTF-8 box-drawing preview
    let prev_out = Command::new(trout_bin())
        .current_dir(&root)
        .env("TROUT_PLUGIN_PATH", &plugin_dir)
        .args([
            "ui",
            "preview",
            "--manifest",
            todo_manifest.to_str().unwrap(),
            "--cols",
            "60",
            "--rows",
            "14",
        ])
        .output()
        .expect("run trout ui preview");
    assert!(prev_out.status.success());
    let prev_s = String::from_utf8(prev_out.stdout).expect("utf8 preview");
    assert!(prev_s.contains("Trout Todo"), "{prev_s}");
    assert!(prev_s.contains("Write spec"), "{prev_s}");

    // 5. `trout mcp` federates all 4 `trout_ui_*` tools alongside the 12 built-ins and executes them
    let mut mcp = Command::new(trout_bin())
        .arg("mcp")
        .current_dir(&root)
        .env("TROUT_PLUGIN_PATH", &plugin_dir)
        .env("TROUT_MCP_PLUGIN_TIMEOUT_MS", "2000")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn trout mcp");

    let manifest_esc = todo_manifest.to_string_lossy().replace('\\', "\\\\");
    {
        let mut stdin = mcp.stdin.take().unwrap();
        writeln!(
            stdin,
            r#"{{"jsonrpc":"2.0","id":1,"method":"initialize","params":{{}}}}"#
        )
        .unwrap();
        writeln!(
            stdin,
            r#"{{"jsonrpc":"2.0","id":2,"method":"tools/list","params":{{}}}}"#
        )
        .unwrap();
        writeln!(
            stdin,
            r#"{{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{{"name":"trout_ui_lint","arguments":{{"manifest":"{manifest_esc}"}}}}}}"#
        )
        .unwrap();
        writeln!(
            stdin,
            r#"{{"jsonrpc":"2.0","id":4,"method":"tools/call","params":{{"name":"trout_ui_act","arguments":{{"manifest":"{manifest_esc}","key_path":"root/header/add"}}}}}}"#
        )
        .unwrap();
        writeln!(
            stdin,
            r#"{{"jsonrpc":"2.0","id":5,"method":"tools/call","params":{{"name":"trout_ui_preview","arguments":{{"manifest":"{manifest_esc}","cols":60,"rows":14}}}}}}"#
        )
        .unwrap();
        stdin.flush().unwrap();
    }
    let mcp_out = mcp.wait_with_output().expect("wait trout mcp");
    assert!(
        mcp_out.status.success(),
        "trout mcp failed: {}",
        String::from_utf8_lossy(&mcp_out.stderr)
    );
    let responses: Vec<JsonVal> = String::from_utf8(mcp_out.stdout)
        .unwrap()
        .lines()
        .filter(|l| !l.trim().is_empty())
        .map(|l| parse_json(l).unwrap())
        .collect();
    assert_eq!(responses.len(), 5);

    let JsonVal::Array(mcp_tools) = json_obj_get(&responses[1], "result")
        .and_then(|r| json_obj_get(r, "tools"))
        .unwrap()
    else {
        panic!("expected tools array");
    };
    let tool_names: Vec<&str> = mcp_tools
        .iter()
        .filter_map(|t| json_obj_get(t, "name").and_then(json_str))
        .collect();
    assert_eq!(
        tool_names.len(),
        16,
        "12 built-ins + 4 UI tools: {tool_names:?}"
    );
    for expected in [
        "trout_verify",
        "trout_ui_snapshot",
        "trout_ui_act",
        "trout_ui_lint",
        "trout_ui_preview",
    ] {
        assert!(tool_names.contains(&expected), "missing {expected}");
    }

    let mcp_lint_text = json_obj_get(&responses[2], "result")
        .and_then(|r| json_obj_get(r, "content"))
        .and_then(|c| match c {
            JsonVal::Array(a) => a.first(),
            _ => None,
        })
        .and_then(|b| json_obj_get(b, "text"))
        .and_then(json_str)
        .unwrap();
    assert!(
        mcp_lint_text.contains("\"issue_count\": 0"),
        "{mcp_lint_text}"
    );

    let mcp_act_text = json_obj_get(&responses[3], "result")
        .and_then(|r| json_obj_get(r, "content"))
        .and_then(|c| match c {
            JsonVal::Array(a) => a.first(),
            _ => None,
        })
        .and_then(|b| json_obj_get(b, "text"))
        .and_then(json_str)
        .unwrap();
    assert!(
        mcp_act_text.contains("total=4 remaining=3"),
        "{mcp_act_text}"
    );

    let mcp_prev_text = json_obj_get(&responses[4], "result")
        .and_then(|r| json_obj_get(r, "content"))
        .and_then(|c| match c {
            JsonVal::Array(a) => a.first(),
            _ => None,
        })
        .and_then(|b| json_obj_get(b, "text"))
        .and_then(json_str)
        .unwrap();
    assert!(mcp_prev_text.contains("Trout Todo"), "{mcp_prev_text}");

    let _ = fs::remove_file(&session_file);
}

#[test]
fn trout_ui_skill_page_exists_and_is_linked_from_main_skill() {
    let root = repo_root();
    let ui_skill = fs::read_to_string(root.join("skills/trout/UI.md")).expect("read UI.md");
    let main_skill = fs::read_to_string(root.join("skills/trout/SKILL.md")).expect("read SKILL.md");

    assert!(main_skill.contains("UI.md"));
    for required in [
        "trout ui snapshot --json",
        "trout ui act",
        "trout ui lint",
        "trout ui preview",
        "trout_ui_snapshot",
        "trout_ui_act",
        "trout_ui_lint",
        "trout_ui_preview",
        "FRAME_IDLE",
        "TodoApp",
    ] {
        assert!(
            ui_skill.contains(required),
            "skills/trout/UI.md missing `{required}`"
        );
    }
}
