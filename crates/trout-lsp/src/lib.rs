//! Trout Language Server Protocol (`trout lsp`) & Agent MCP Server (`trout mcp`).

pub mod json_rpc;
pub mod lsp;
mod lsp_features;
pub mod mcp;
mod positions;
mod session;

use trout_check::{CheckDiagnostic, CheckOptions};
use trout_db::TroutDb;
use trout_syntax::Span;

pub use lsp::run_lsp;
pub use mcp::run_mcp;

/// Everything `trout check` reports: the checker's diagnostics or, when it finds none, the errors
/// that a build would hit.
pub fn check_program(db: &TroutDb, options: CheckOptions) -> Vec<CheckDiagnostic> {
    let found = db.check(options).diagnostics;
    if found.is_empty() {
        return trout_mir::check_lowering(&db.files());
    }
    found
}

/// Where a diagnostic is, as `path:line:col`.
pub fn diagnostic_location(db: &TroutDb, d: &CheckDiagnostic) -> Option<String> {
    (d.span != Span::default())
        .then(|| db.location(d.file?, d.span))
        .flatten()
}

/// Shared by LSP initializationOptions and MCP workspace arguments.
fn requested_target(
    options: &trout_core::JsonVal,
) -> Result<Option<trout_check::TargetProfile>, String> {
    let Some(value) = json_rpc::json_obj_get(options, "target") else {
        return Ok(None);
    };
    let triple = json_rpc::json_str(value).ok_or("`target` must be a target triple")?;
    trout_check::TargetProfile::for_triple(triple).map(Some)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    fn frame(json: &str) -> String {
        format!("Content-Length: {}\r\n\r\n{}", json.len(), json)
    }

    /// #368: the editor and agents see what only a build used to report.
    #[test]
    fn build_errors_reach_the_editor_and_agents() {
        let source = "fn f() -> Str {\n    pool p = StackPool::fixed(64)\n    match Str::from_lit(mut p, \"x\") {\n        Ok(s) => s,\n        Err(_) => \"\",\n    }\n}\n";
        let text = trout_core::JsonVal::Str(source.into()).to_pretty_string();
        let open = frame(&format!(
            r#"{{"jsonrpc":"2.0","method":"textDocument/didOpen","params":{{"textDocument":{{"uri":"file:///escape.tr","languageId":"trout","version":1,"text":{text}}}}}}}"#
        ));
        let start = frame(r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{}}"#);
        let mut out = Vec::new();
        run_lsp(&mut Cursor::new(start + &open), &mut out).unwrap();
        let out = String::from_utf8(out).unwrap();
        assert!(
            out.contains("E0323") && out.contains("belongs to pool `p`"),
            "{out}"
        );
        // The `match` is on the third line.
        let published = out.split("publishDiagnostics").last().unwrap();
        let compact: String = published.split_whitespace().collect();
        assert!(
            compact.contains(r#""start":{"character":4,"line":2}"#),
            "{out}"
        );

        let path = std::env::temp_dir().join(format!("trout_escape_{}.tr", std::process::id()));
        std::fs::write(&path, source).unwrap();
        let file = trout_core::JsonVal::Str(path.display().to_string()).to_pretty_string();
        let call = format!(
            r#"{{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{{"name":"trout_check","arguments":{{"files":[{file}]}}}}}}"#
        );
        let mut out = Vec::new();
        run_mcp(&mut Cursor::new(format!("{call}\n")), &mut out).unwrap();
        let out = String::from_utf8(out).unwrap();
        assert!(out.contains("E0323") && out.contains(".tr:3:5"), "{out}");
    }

    #[test]
    fn editor_target_policy_is_validated_and_used_for_locks() {
        let request = frame(
            r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"initializationOptions":{"target":"x86_64-pc-windows-gnu"}}}"#,
        );
        let mut out = Vec::new();
        run_lsp(&mut Cursor::new(request), &mut out).unwrap();
        assert!(
            String::from_utf8(out)
                .unwrap()
                .contains("unsupported target")
        );

        let lock = r#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"trout_spec_lock","arguments":{"target":"x86_64-pc-windows-msvc","files":[]}}}"#;
        let mut out = Vec::new();
        run_mcp(&mut Cursor::new(format!("{lock}\n")), &mut out).unwrap();
        assert!(
            String::from_utf8(out)
                .unwrap()
                .contains("llp64-ieee754-strict-v0.3")
        );
    }

    #[test]
    fn lsp_initialize_did_open_publishes_verification_diagnostics_and_hover() {
        let bad_src =
            "pub fn vacuous(x: i64) -> i64\n  req x > 5 && x < 3\n  ens ret == 0\n{\n    0\n}\n";
        let escaped = bad_src.replace('\r', "\\r").replace('\n', "\\n");
        let input = [
            frame(r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{}}"#),
            frame(&format!(
                r#"{{"jsonrpc":"2.0","method":"textDocument/didOpen","params":{{"textDocument":{{"uri":"file:///vac.tr","languageId":"trout","version":1,"text":"{escaped}"}}}}}}"#
            )),
            frame(
                r#"{"jsonrpc":"2.0","id":2,"method":"textDocument/hover","params":{"textDocument":{"uri":"file:///vac.tr"},"position":{"line":0,"character":7}}}"#,
            ),
            frame(r#"{"jsonrpc":"2.0","id":3,"method":"shutdown","params":null}"#),
            frame(r#"{"jsonrpc":"2.0","method":"exit","params":null}"#),
        ]
        .concat();

        let mut reader = Cursor::new(input.as_bytes());
        let mut out = Vec::new();
        run_lsp(&mut reader, &mut out).unwrap();

        let out_str = String::from_utf8(out).unwrap();
        assert!(out_str.contains("\"trout-lsp\""));
        assert!(out_str.contains("textDocument/publishDiagnostics"));
        assert!(out_str.contains("\"V0201\""));
        assert!(out_str.contains("vacuous"));
    }

    #[test]
    fn mcp_lists_tools_and_verifies_milestone1() {
        let root = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .unwrap()
            .parent()
            .unwrap()
            .join("examples/prefix_sums");
        let spec = root.join("prefix.spec.tr");
        let imp = root.join("prefix.tr");

        let input = format!(
            "{{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"initialize\",\"params\":{{}}}}\n\
             {{\"jsonrpc\":\"2.0\",\"id\":2,\"method\":\"tools/list\",\"params\":{{}}}}\n\
             {{\"jsonrpc\":\"2.0\",\"id\":3,\"method\":\"tools/call\",\"params\":{{\"name\":\"trout_verify\",\"arguments\":{{\"files\":[\"{}\",\"{}\"]}}}}}}\n",
            trout_check::paths::file_uri(&spec),
            trout_check::paths::file_uri(&imp)
        );

        let mut reader = Cursor::new(input.as_bytes());
        let mut out = Vec::new();
        run_mcp(&mut reader, &mut out).unwrap();

        let out_str = String::from_utf8(out).unwrap();
        assert!(out_str.contains("trout-mcp"));
        assert!(out_str.contains("trout_surface"));
        assert!(out_str.contains("trout_verify"));
        assert!(out_str.contains("proven"));
    }

    #[test]
    fn lsp_multi_file_trout_toml_workspace_definition_hover_completion_and_symbols() {
        let fixture = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .unwrap()
            .parent()
            .unwrap()
            .join("examples/project_demo");
        let proj_dir = std::env::temp_dir().join(format!("trout LSP #{}", std::process::id()));
        std::fs::create_dir_all(proj_dir.join("src")).unwrap();
        for rel in ["trout.toml", "src/main.tr", "src/ledger.tr", "src/math.tr"] {
            std::fs::copy(fixture.join(rel), proj_dir.join(rel)).unwrap();
        }
        let main_path = proj_dir.join("src/main.tr");
        let main_src = std::fs::read_to_string(&main_path).unwrap();
        let main_escaped = main_src
            .replace('\\', "\\\\")
            .replace('"', "\\\"")
            .replace('\r', "\\r")
            .replace('\n', "\\n");
        let root_uri = trout_check::paths::file_uri(&proj_dir);
        let main_uri = trout_check::paths::file_uri(&main_path);

        // In examples/project_demo/src/main.tr:
        // Line 0:  `use ledger::Account`
        // Line 14: `    let mut acct = Account { balance: 100, tx_count: 0 }`
        // Line 15: `    let _c = acct.credit(40)`
        // Line 20: `    let clamped = math::clamp[i64](rem, 0, 100)`
        let input = [
            frame(&format!(
                r#"{{"jsonrpc":"2.0","id":1,"method":"initialize","params":{{"rootUri":"{root_uri}"}}}}"#
            )),
            frame(&format!(
                r#"{{"jsonrpc":"2.0","method":"textDocument/didOpen","params":{{"textDocument":{{"uri":"{main_uri}","languageId":"trout","version":1,"text":"{main_escaped}"}}}}}}"#
            )),
            // Go-to-definition on `clamp` (line 20, col 26) -> must jump to src/math.tr!
            frame(&format!(
                r#"{{"jsonrpc":"2.0","id":2,"method":"textDocument/definition","params":{{"textDocument":{{"uri":"{main_uri}"}},"position":{{"line":20,"character":26}}}}}}"#
            )),
            // Go-to-definition on `credit` (line 15, col 20) -> must jump to src/ledger.tr!
            frame(&format!(
                r#"{{"jsonrpc":"2.0","id":3,"method":"textDocument/definition","params":{{"textDocument":{{"uri":"{main_uri}"}},"position":{{"line":15,"character":20}}}}}}"#
            )),
            // Go-to-definition on `use ledger::Account` (line 0, col 6) -> must jump to src/ledger.tr!
            frame(&format!(
                r#"{{"jsonrpc":"2.0","id":4,"method":"textDocument/definition","params":{{"textDocument":{{"uri":"{main_uri}"}},"position":{{"line":0,"character":6}}}}}}"#
            )),
            // Hover on `credit` (line 15, col 20) -> must include Account::credit signature!
            frame(&format!(
                r#"{{"jsonrpc":"2.0","id":5,"method":"textDocument/hover","params":{{"textDocument":{{"uri":"{main_uri}"}},"position":{{"line":15,"character":20}}}}}}"#
            )),
            // Completion on dot `acct.` (line 15, col 18) -> must suggest `credit` and `try_alloc_slice`
            frame(&format!(
                r#"{{"jsonrpc":"2.0","id":6,"method":"textDocument/completion","params":{{"textDocument":{{"uri":"{main_uri}"}},"position":{{"line":15,"character":18}}}}}}"#
            )),
            // Workspace symbol search for "debit" -> finds Account::debit in src/ledger.tr!
            frame(
                r#"{"jsonrpc":"2.0","id":7,"method":"workspace/symbol","params":{"query":"debit"}}"#,
            ),
            // Document symbols for src/main.tr -> includes double_slice & main
            frame(&format!(
                r#"{{"jsonrpc":"2.0","id":8,"method":"textDocument/documentSymbol","params":{{"textDocument":{{"uri":"{main_uri}"}}}}}}"#
            )),
            frame(r#"{"jsonrpc":"2.0","id":9,"method":"shutdown","params":null}"#),
            frame(r#"{"jsonrpc":"2.0","method":"exit","params":null}"#),
        ]
        .concat();

        let mut reader = Cursor::new(input.as_bytes());
        let mut out = Vec::new();
        run_lsp(&mut reader, &mut out).unwrap();
        let out_str = String::from_utf8(out).unwrap();

        assert!(out_str.contains(&format!("{root_uri}/src/math.tr")));
        std::fs::remove_dir_all(proj_dir).unwrap();
        assert!(out_str.contains("\"definitionProvider\":true"));
        assert!(out_str.contains("\"workspaceSymbolProvider\":true"));
        assert!(
            out_str.contains("src/math.tr"),
            "definition of clamp must jump to math.tr: {out_str}"
        );
        assert!(
            out_str.contains("src/ledger.tr"),
            "definition of credit/ledger must jump to ledger.tr: {out_str}"
        );
        assert!(
            out_str.contains("Account::credit"),
            "hover must report Account::credit: {out_str}"
        );
        assert!(
            out_str.contains("Account::debit"),
            "workspace/symbol must locate Account::debit: {out_str}"
        );
        assert!(
            out_str.contains("double_slice"),
            "documentSymbol must list double_slice: {out_str}"
        );
        assert!(
            out_str.contains("try_alloc_slice"),
            "dot completion must include pool APIs: {out_str}"
        );
    }

    #[test]
    fn mcp_supports_trout_toml_manifest_and_cross_file_definition_tool() {
        let manifest = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .unwrap()
            .parent()
            .unwrap()
            .join("examples/project_demo/trout.toml");

        let input = format!(
            "{{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"initialize\",\"params\":{{}}}}\n\
             {{\"jsonrpc\":\"2.0\",\"id\":2,\"method\":\"tools/call\",\"params\":{{\"name\":\"trout_surface\",\"arguments\":{{\"manifest\":\"{}\"}}}}}}\n\
             {{\"jsonrpc\":\"2.0\",\"id\":3,\"method\":\"tools/call\",\"params\":{{\"name\":\"trout_definition\",\"arguments\":{{\"manifest\":\"{}\",\"symbol\":\"Account::credit\"}}}}}}\n",
            trout_check::paths::file_uri(&manifest),
            trout_check::paths::file_uri(&manifest)
        );

        let mut reader = Cursor::new(input.as_bytes());
        let mut out = Vec::new();
        run_mcp(&mut reader, &mut out).unwrap();
        let out_str = String::from_utf8(out).unwrap();

        assert!(
            !out_str.contains("double_slice"),
            "private helper appeared in the public surface: {out_str}"
        );
        assert!(out_str.contains("Account::credit"));
        assert!(out_str.contains("ledger.tr"));
    }
}
