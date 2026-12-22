//! Trout Language Server Protocol (LSP) server backed directly by `trout-db`.
//!
//! Supports: `initialize`, `initialized`, `textDocument/didOpen`, `textDocument/didChange`,
//! `textDocument/publishDiagnostics` (parse + static check + 3-valued formal verification),
//! `textDocument/hover` (contracts, effects, pools, proof status), `textDocument/formatting`,
//! `shutdown`, and `exit`.

use crate::json_rpc::{
    json_obj_get, json_str, read_lsp_message, rpc_error, rpc_notification, rpc_result,
    write_lsp_message,
};
use std::collections::BTreeMap;
use std::io::{BufRead, Write};
use trout_check::{CheckOptions, VerifierPolicy};
use trout_db::TroutDb;
use trout_kernel::JsonVal;
use trout_syntax::{SourceFileMap, Span, format_file, parse_source};
use trout_verify::verify_workspace;

pub fn run_lsp(reader: &mut impl BufRead, writer: &mut impl Write) -> Result<(), String> {
    let mut db = TroutDb::new();
    let mut raw_docs: BTreeMap<String, String> = BTreeMap::new();
    let mut shutdown_requested = false;

    while let Some(msg) = read_lsp_message(reader)? {
        let method = json_obj_get(&msg, "method")
            .and_then(json_str)
            .unwrap_or("");
        let id = json_obj_get(&msg, "id").cloned();

        match method {
            "initialize" => {
                let mut caps = BTreeMap::new();
                caps.insert("textDocumentSync".into(), JsonVal::Int(1)); // Full sync
                caps.insert("hoverProvider".into(), JsonVal::Bool(true));
                caps.insert("documentFormattingProvider".into(), JsonVal::Bool(true));

                let mut info = BTreeMap::new();
                info.insert("name".into(), JsonVal::Str("trout-lsp".into()));
                info.insert("version".into(), JsonVal::Str("0.1.0".into()));

                let mut res = BTreeMap::new();
                res.insert("capabilities".into(), JsonVal::Object(caps));
                res.insert("serverInfo".into(), JsonVal::Object(info));

                if let Some(req_id) = id {
                    write_lsp_message(writer, &rpc_result(req_id, JsonVal::Object(res)))?;
                }
            }
            "initialized" => {}
            "textDocument/didOpen" => {
                if let Some(params) = json_obj_get(&msg, "params")
                    && let Some(td) = json_obj_get(params, "textDocument")
                    && let (Some(uri), Some(text)) = (
                        json_obj_get(td, "uri").and_then(json_str),
                        json_obj_get(td, "text").and_then(json_str),
                    )
                {
                    raw_docs.insert(uri.to_string(), text.to_string());
                    let diags = update_and_diagnose(&mut db, uri, text);
                    write_lsp_message(writer, &publish_diagnostics_notif(uri, diags))?;
                }
            }
            "textDocument/didChange" => {
                if let Some(params) = json_obj_get(&msg, "params")
                    && let Some(td) = json_obj_get(params, "textDocument")
                    && let Some(uri) = json_obj_get(td, "uri").and_then(json_str)
                    && let Some(JsonVal::Array(changes)) = json_obj_get(params, "contentChanges")
                    && let Some(last) = changes.last()
                    && let Some(text) = json_obj_get(last, "text").and_then(json_str)
                {
                    raw_docs.insert(uri.to_string(), text.to_string());
                    let diags = update_and_diagnose(&mut db, uri, text);
                    write_lsp_message(writer, &publish_diagnostics_notif(uri, diags))?;
                }
            }
            "textDocument/hover" => {
                if let Some(req_id) = id {
                    let uri = json_obj_get(&msg, "params")
                        .and_then(|p| json_obj_get(p, "textDocument"))
                        .and_then(|t| json_obj_get(t, "uri"))
                        .and_then(json_str)
                        .unwrap_or("");
                    let hover = build_hover(&db, uri);
                    write_lsp_message(writer, &rpc_result(req_id, hover))?;
                }
            }
            "textDocument/formatting" => {
                if let Some(req_id) = id {
                    let uri = json_obj_get(&msg, "params")
                        .and_then(|p| json_obj_get(p, "textDocument"))
                        .and_then(|t| json_obj_get(t, "uri"))
                        .and_then(json_str)
                        .unwrap_or("");
                    let edits = build_formatting_edits(&raw_docs, uri);
                    write_lsp_message(writer, &rpc_result(req_id, edits))?;
                }
            }
            "shutdown" => {
                shutdown_requested = true;
                if let Some(req_id) = id {
                    write_lsp_message(writer, &rpc_result(req_id, JsonVal::Null))?;
                }
            }
            "exit" => {
                break;
            }
            _ => {
                if let Some(req_id) = id {
                    let msg_txt = if shutdown_requested {
                        "server is shutting down".to_string()
                    } else {
                        format!("method not supported: `{method}`")
                    };
                    write_lsp_message(writer, &rpc_error(req_id, -32601, msg_txt))?;
                }
            }
        }
    }

    Ok(())
}

fn update_and_diagnose(db: &mut TroutDb, uri: &str, text: &str) -> Vec<JsonVal> {
    let map = SourceFileMap::new(uri, text);
    let mut diags = Vec::new();

    if let Err(err_msg) = db.set_file(uri, text) {
        let span = parse_source(text).err().map(|e| e.span).unwrap_or_default();
        diags.push(lsp_diag("E0101", 1, &err_msg, span, &map));
        return diags;
    }

    let checked = db.check(CheckOptions::default());
    for d in &checked.diagnostics {
        diags.push(lsp_diag(d.code, 1, &d.message, d.span, &map));
    }

    let files = db.files();
    let reports = verify_workspace(&files, &db.trust_modules, &VerifierPolicy::default());
    for r in &reports {
        for ob in &r.obligations {
            if !ob.status.is_proven() {
                diags.push(lsp_diag(ob.code, 1, &ob.message, ob.span, &map));
            }
        }
    }

    diags
}

fn lsp_diag(code: &str, severity: i128, message: &str, span: Span, map: &SourceFileMap) -> JsonVal {
    let start = map.line_col(span.start);
    let end = map.line_col(span.end);

    let mut s_pos = BTreeMap::new();
    s_pos.insert(
        "line".into(),
        JsonVal::Int(start.line.saturating_sub(1) as i128),
    );
    s_pos.insert(
        "character".into(),
        JsonVal::Int(start.col.saturating_sub(1) as i128),
    );

    let mut e_pos = BTreeMap::new();
    e_pos.insert(
        "line".into(),
        JsonVal::Int(end.line.saturating_sub(1) as i128),
    );
    e_pos.insert(
        "character".into(),
        JsonVal::Int(end.col.saturating_sub(1) as i128),
    );

    let mut range = BTreeMap::new();
    range.insert("start".into(), JsonVal::Object(s_pos));
    range.insert("end".into(), JsonVal::Object(e_pos));

    let mut d = BTreeMap::new();
    d.insert("range".into(), JsonVal::Object(range));
    d.insert("severity".into(), JsonVal::Int(severity));
    d.insert("code".into(), JsonVal::Str(code.into()));
    d.insert("source".into(), JsonVal::Str("trout".into()));
    d.insert("message".into(), JsonVal::Str(message.into()));
    JsonVal::Object(d)
}

fn publish_diagnostics_notif(uri: &str, diags: Vec<JsonVal>) -> JsonVal {
    let mut params = BTreeMap::new();
    params.insert("uri".into(), JsonVal::Str(uri.into()));
    params.insert("diagnostics".into(), JsonVal::Array(diags));
    rpc_notification("textDocument/publishDiagnostics", JsonVal::Object(params))
}

fn build_hover(db: &TroutDb, _uri: &str) -> JsonVal {
    let checked = db.check(CheckOptions {
        strict_verify: false,
    });
    let files = db.files();
    let reports = verify_workspace(&files, &db.trust_modules, &VerifierPolicy::default());

    let mut lines = Vec::new();
    for s in &checked.surface {
        let proof_tag = reports
            .iter()
            .find(|r| r.symbol == s.qualified_name)
            .map(|r| r.overall.tag())
            .unwrap_or("spec");
        lines.push(format!(
            "**{}** [`{}`]\n```trout\n{}\n```",
            s.qualified_name, proof_tag, s.signature_summary
        ));
    }
    if lines.is_empty() {
        return JsonVal::Null;
    }

    let mut contents = BTreeMap::new();
    contents.insert("kind".into(), JsonVal::Str("markdown".into()));
    contents.insert("value".into(), JsonVal::Str(lines.join("\n\n")));

    let mut hover = BTreeMap::new();
    hover.insert("contents".into(), JsonVal::Object(contents));
    JsonVal::Object(hover)
}

fn build_formatting_edits(raw_docs: &BTreeMap<String, String>, uri: &str) -> JsonVal {
    let Some(src) = raw_docs.get(uri) else {
        return JsonVal::Array(vec![]);
    };
    let Ok(ast) = parse_source(src) else {
        return JsonVal::Array(vec![]);
    };
    let formatted = format_file(&ast);
    if &formatted == src {
        return JsonVal::Array(vec![]);
    }
    let line_count = src.lines().count();
    let mut s_pos = BTreeMap::new();
    s_pos.insert("line".into(), JsonVal::Int(0));
    s_pos.insert("character".into(), JsonVal::Int(0));
    let mut e_pos = BTreeMap::new();
    e_pos.insert("line".into(), JsonVal::Int(line_count as i128 + 1));
    e_pos.insert("character".into(), JsonVal::Int(0));

    let mut range = BTreeMap::new();
    range.insert("start".into(), JsonVal::Object(s_pos));
    range.insert("end".into(), JsonVal::Object(e_pos));

    let mut edit = BTreeMap::new();
    edit.insert("range".into(), JsonVal::Object(range));
    edit.insert("newText".into(), JsonVal::Str(formatted));
    JsonVal::Array(vec![JsonVal::Object(edit)])
}
