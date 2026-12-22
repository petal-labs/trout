//! Trout Language Server Protocol (`trout lsp`) & Agent MCP Server (`trout mcp`).

pub mod json_rpc;
pub mod lsp;
pub mod mcp;

pub use lsp::run_lsp;
pub use mcp::run_mcp;

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    fn frame(json: &str) -> String {
        format!("Content-Length: {}\r\n\r\n{}", json.len(), json)
    }

    #[test]
    fn lsp_initialize_did_open_publishes_verification_diagnostics_and_hover() {
        let bad_src =
            "pub fn vacuous(x: i64) -> i64\n  req x > 5 && x < 3\n  ens ret == 0\n{\n    0\n}\n";
        let escaped = bad_src.replace('\n', "\\n");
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
            spec.display(),
            imp.display()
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
}
