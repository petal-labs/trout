//! Trout Multi-File Workspace Language Server Protocol (`trout lsp`) backed by `trout-db`.
//!
//! Supports:
//! - `initialize` (auto-discovers `trout.toml` from `rootUri` / `rootPath` / `workspaceFolders`
//!   or opened document ancestors via `trout_check::manifest::resolve_project`)
//! - `textDocument/didOpen`, `textDocument/didChange`, `textDocument/didClose`
//! - `textDocument/publishDiagnostics` (parse + static check + `[trust]` + 3-valued verification)
//! - `textDocument/hover` (position-aware cross-file signature, effects, contracts, and proof badge)
//! - `textDocument/definition` (cross-file go-to-definition for `use`, functions, structs, enums, methods)
//! - `textDocument/completion` (workspace symbols, `.` member/pool methods, `::` paths, keywords)
//! - `textDocument/documentSymbol` & `workspace/symbol`
//! - `textDocument/semanticTokens/full` (lexical + AST semantic highlighting)
//! - `textDocument/inlayHint` (inferred types, `@p` regions, `FutureFrame` sizes, proof badges)
//! - `textDocument/references`, `textDocument/prepareRename`, `textDocument/rename`
//! - `textDocument/codeAction` (quick-fixes for missing `! Effect` / `mut @stack` and formatting)
//! - `trout/proofStatus` (structured proof badge metadata for editor decorations)
//! - `textDocument/formatting` (`trout fmt`), `shutdown`, and `exit`.

use crate::json_rpc::{
    json_int, json_obj_get, json_str, read_lsp_message, rpc_error, rpc_notification, rpc_result,
    write_lsp_message,
};
use crate::lsp_features::{
    build_code_actions, build_inlay_hints, build_prepare_rename, build_proof_status,
    build_references, build_rename, build_semantic_tokens_full, semantic_tokens_capability,
};
use std::collections::BTreeMap;
use std::io::{BufRead, Write};
use std::path::{Path, PathBuf};
use trout_check::manifest::resolve_project;
use trout_check::{CheckOptions, VerifierPolicy};
use trout_core::JsonVal;
use trout_db::TroutDb;
use trout_syntax::ast::*;
use trout_syntax::{SourceFileMap, Span, format_file, parse_source};
use trout_verify::{VerificationReport, verify_workspace};

#[derive(Debug, Clone)]
pub(crate) struct IndexedSymbol {
    pub(crate) name: String,
    pub(crate) qualified_name: String,
    pub(crate) container: Option<String>,
    pub(crate) lsp_kind: i128,
    pub(crate) uri: String,
    pub(crate) span: Span,
    pub(crate) signature: String,
    pub(crate) effects: Vec<String>,
    pub(crate) contracts: Vec<String>,
}

pub(crate) struct LspState {
    pub(crate) db: TroutDb,
    pub(crate) raw_docs: BTreeMap<String, String>,
    pub(crate) workspace_root: Option<PathBuf>,
    pub(crate) manifest_loaded: Option<PathBuf>,
}

impl LspState {
    fn new() -> Self {
        Self {
            db: TroutDb::new(),
            raw_docs: BTreeMap::new(),
            workspace_root: None,
            manifest_loaded: None,
        }
    }

    /// Discovers `trout.toml` from `dir` or its ancestors and loads all project modules into `db`.
    fn maybe_load_manifest_for_path(&mut self, start: &Path) {
        let mut cur = if start.is_dir() {
            Some(start)
        } else {
            start.parent()
        };
        while let Some(dir) = cur {
            let candidate = dir.join("trout.toml");
            if candidate.is_file() {
                if self.manifest_loaded.as_deref() == Some(candidate.as_path()) {
                    return;
                }
                if let Ok(proj) = resolve_project(&candidate) {
                    self.db.trust_modules = proj.manifest.effective_trust_entries();
                    self.db.policy.rlimit = proj.manifest.rlimit;
                    self.db.package_policy = proj.package_policy.clone();
                    self.workspace_root = Some(proj.root_dir.clone());
                    self.manifest_loaded = Some(candidate);
                    for (fpath, src, _) in proj.files {
                        let uri = trout_check::paths::file_uri(&fpath);
                        if !self.raw_docs.contains_key(&uri) {
                            let _ = self.db.set_file(&uri, &src);
                            self.raw_docs.insert(uri, src);
                        }
                    }
                }
                return;
            }
            cur = dir.parent();
        }
    }

    pub(crate) fn index_symbols(&self) -> Vec<IndexedSymbol> {
        let mut out = Vec::new();
        for (uri, src, ast) in self.db.parsed_entries() {
            for item in &ast.items {
                match &item.kind {
                    TopItemKind::Fn(decl) => {
                        out.push(IndexedSymbol {
                            name: decl.sig.name.clone(),
                            qualified_name: decl.sig.name.clone(),
                            container: None,
                            lsp_kind: 12, // Function
                            uri: uri.to_string(),
                            span: decl.sig.span,
                            signature: fmt_sig_one_line(&decl.sig),
                            effects: decl.sig.effects.iter().map(|e| e.name.clone()).collect(),
                            contracts: fmt_contracts(&decl.sig.contracts, src),
                        });
                    }
                    TopItemKind::Struct(st) => {
                        out.push(IndexedSymbol {
                            name: st.name.clone(),
                            qualified_name: st.name.clone(),
                            container: None,
                            lsp_kind: 23, // Struct
                            uri: uri.to_string(),
                            span: item.span,
                            signature: format!("struct {}", st.name),
                            effects: Vec::new(),
                            contracts: Vec::new(),
                        });
                        for f in &st.fields {
                            out.push(IndexedSymbol {
                                name: f.name.clone(),
                                qualified_name: format!("{}.{}", st.name, f.name),
                                container: Some(st.name.clone()),
                                lsp_kind: 8, // Field
                                uri: uri.to_string(),
                                span: f.span,
                                signature: format!("{}.{}: {}", st.name, f.name, fmt_type(&f.ty)),
                                effects: Vec::new(),
                                contracts: Vec::new(),
                            });
                        }
                    }
                    TopItemKind::Enum(en) => {
                        out.push(IndexedSymbol {
                            name: en.name.clone(),
                            qualified_name: en.name.clone(),
                            container: None,
                            lsp_kind: 10, // Enum
                            uri: uri.to_string(),
                            span: item.span,
                            signature: format!("enum {}", en.name),
                            effects: Vec::new(),
                            contracts: Vec::new(),
                        });
                        for v in &en.variants {
                            out.push(IndexedSymbol {
                                name: v.name.clone(),
                                qualified_name: format!("{}::{}", en.name, v.name),
                                container: Some(en.name.clone()),
                                lsp_kind: 22, // EnumMember
                                uri: uri.to_string(),
                                span: v.span,
                                signature: format!("{}::{}", en.name, v.name),
                                effects: Vec::new(),
                                contracts: Vec::new(),
                            });
                        }
                    }
                    TopItemKind::Spec(sp) => {
                        let sname = sp.path.display_str();
                        out.push(IndexedSymbol {
                            name: sname.clone(),
                            qualified_name: sname.clone(),
                            container: None,
                            lsp_kind: 11, // Interface
                            uri: uri.to_string(),
                            span: item.span,
                            signature: format!("spec {sname}"),
                            effects: Vec::new(),
                            contracts: Vec::new(),
                        });
                        for m in &sp.members {
                            if let SpecMemberKind::FnSig(sig) = &m.kind {
                                out.push(IndexedSymbol {
                                    name: sig.name.clone(),
                                    qualified_name: format!("{sname}::{}", sig.name),
                                    container: Some(sname.clone()),
                                    lsp_kind: 6, // Method
                                    uri: uri.to_string(),
                                    span: sig.span,
                                    signature: fmt_sig_one_line(sig),
                                    effects: sig.effects.iter().map(|e| e.name.clone()).collect(),
                                    contracts: fmt_contracts(&sig.contracts, src),
                                });
                            }
                        }
                    }
                    TopItemKind::Impl(imp) => {
                        let pname = imp.path.display_str();
                        for m in &imp.members {
                            if let ImplMemberKind::Fn(decl) = &m.kind {
                                out.push(IndexedSymbol {
                                    name: decl.sig.name.clone(),
                                    qualified_name: format!("{pname}::{}", decl.sig.name),
                                    container: Some(pname.clone()),
                                    lsp_kind: 6, // Method
                                    uri: uri.to_string(),
                                    span: decl.sig.span,
                                    signature: fmt_sig_one_line(&decl.sig),
                                    effects: decl
                                        .sig
                                        .effects
                                        .iter()
                                        .map(|e| e.name.clone())
                                        .collect(),
                                    contracts: fmt_contracts(&decl.sig.contracts, src),
                                });
                            }
                        }
                    }
                    TopItemKind::Const(c) => {
                        out.push(IndexedSymbol {
                            name: c.name.clone(),
                            qualified_name: c.name.clone(),
                            container: None,
                            lsp_kind: 14, // Constant
                            uri: uri.to_string(),
                            span: item.span,
                            signature: format!("const {}: {}", c.name, fmt_type(&c.ty)),
                            effects: Vec::new(),
                            contracts: Vec::new(),
                        });
                    }
                    TopItemKind::TypeAlias(t) => {
                        out.push(IndexedSymbol {
                            name: t.name.clone(),
                            qualified_name: t.name.clone(),
                            container: None,
                            lsp_kind: 26, // TypeParameter/Alias
                            uri: uri.to_string(),
                            span: item.span,
                            signature: format!("type {}", t.name),
                            effects: Vec::new(),
                            contracts: Vec::new(),
                        });
                    }
                    _ => {}
                }
            }
        }
        out
    }
}

pub fn run_lsp(reader: &mut impl BufRead, writer: &mut impl Write) -> Result<(), String> {
    let mut state = LspState::new();
    let mut shutdown_requested = false;

    while let Some(msg) = read_lsp_message(reader)? {
        let method = json_obj_get(&msg, "method")
            .and_then(json_str)
            .unwrap_or("");
        let id = json_obj_get(&msg, "id").cloned();

        match method {
            "initialize" => {
                // Discover trout.toml from rootUri / rootPath / workspaceFolders[0].uri
                if let Some(params) = json_obj_get(&msg, "params") {
                    if let Some(options) = json_obj_get(params, "initializationOptions") {
                        match crate::requested_target(options) {
                            Ok(Some(target)) => state.db.set_target(target),
                            Ok(None) => {}
                            Err(message) => {
                                if let Some(id) = id {
                                    write_lsp_message(writer, &rpc_error(id, -32602, message))?;
                                }
                                continue;
                            }
                        }
                    }
                    let root_str = json_obj_get(params, "rootUri")
                        .and_then(json_str)
                        .or_else(|| json_obj_get(params, "rootPath").and_then(json_str))
                        .or_else(|| {
                            if let Some(JsonVal::Array(ws)) =
                                json_obj_get(params, "workspaceFolders")
                            {
                                ws.first()
                                    .and_then(|w| json_obj_get(w, "uri"))
                                    .and_then(json_str)
                            } else {
                                None
                            }
                        });
                    if let Some(p) = root_str.and_then(|rs| {
                        if rs.contains("://") {
                            trout_check::paths::path_from_uri(rs)
                        } else {
                            Some(PathBuf::from(rs))
                        }
                    }) {
                        state.workspace_root = Some(p.clone());
                        state.maybe_load_manifest_for_path(&p);
                    }
                }

                let mut comp_opts = BTreeMap::new();
                comp_opts.insert(
                    "triggerCharacters".into(),
                    JsonVal::Array(vec![JsonVal::Str(".".into()), JsonVal::Str(":".into())]),
                );

                let mut rename_opts = BTreeMap::new();
                rename_opts.insert("prepareProvider".into(), JsonVal::Bool(true));

                let mut code_action_opts = BTreeMap::new();
                code_action_opts.insert(
                    "codeActionKinds".into(),
                    JsonVal::Array(vec![
                        JsonVal::Str("quickfix".into()),
                        JsonVal::Str("source.format".into()),
                    ]),
                );

                let mut caps = BTreeMap::new();
                caps.insert("textDocumentSync".into(), JsonVal::Int(1)); // Full sync
                caps.insert("hoverProvider".into(), JsonVal::Bool(true));
                caps.insert("definitionProvider".into(), JsonVal::Bool(true));
                caps.insert("referencesProvider".into(), JsonVal::Bool(true));
                caps.insert("renameProvider".into(), JsonVal::Object(rename_opts));
                caps.insert(
                    "codeActionProvider".into(),
                    JsonVal::Object(code_action_opts),
                );
                caps.insert("inlayHintProvider".into(), JsonVal::Bool(true));
                caps.insert(
                    "semanticTokensProvider".into(),
                    semantic_tokens_capability(),
                );
                caps.insert("completionProvider".into(), JsonVal::Object(comp_opts));
                caps.insert("documentSymbolProvider".into(), JsonVal::Bool(true));
                caps.insert("workspaceSymbolProvider".into(), JsonVal::Bool(true));
                caps.insert("documentFormattingProvider".into(), JsonVal::Bool(true));

                let mut info = BTreeMap::new();
                info.insert("name".into(), JsonVal::Str("trout-lsp".into()));
                info.insert("version".into(), JsonVal::Str("0.2.0".into()));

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
                    if let Some(path) = trout_check::paths::path_from_uri(uri) {
                        state.maybe_load_manifest_for_path(&path);
                    }
                    let norm_uri = canonicalize_uri(uri);
                    state.raw_docs.insert(norm_uri.clone(), text.to_string());
                    let diags = update_and_diagnose(&mut state.db, &norm_uri, text);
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
                    let norm_uri = canonicalize_uri(uri);
                    state.raw_docs.insert(norm_uri.clone(), text.to_string());
                    let diags = update_and_diagnose(&mut state.db, &norm_uri, text);
                    write_lsp_message(writer, &publish_diagnostics_notif(uri, diags))?;
                }
            }
            "textDocument/didClose" => {}
            "textDocument/hover" => {
                if let Some(req_id) = id {
                    let params = json_obj_get(&msg, "params");
                    let uri = params
                        .and_then(|p| json_obj_get(p, "textDocument"))
                        .and_then(|t| json_obj_get(t, "uri"))
                        .and_then(json_str)
                        .unwrap_or("");
                    let pos = extract_position(params);
                    let hover = build_hover(&state, &canonicalize_uri(uri), pos);
                    write_lsp_message(writer, &rpc_result(req_id, hover))?;
                }
            }
            "textDocument/definition" => {
                if let Some(req_id) = id {
                    let params = json_obj_get(&msg, "params");
                    let uri = params
                        .and_then(|p| json_obj_get(p, "textDocument"))
                        .and_then(|t| json_obj_get(t, "uri"))
                        .and_then(json_str)
                        .unwrap_or("");
                    let pos = extract_position(params);
                    let loc = build_definition(&state, &canonicalize_uri(uri), pos);
                    write_lsp_message(writer, &rpc_result(req_id, loc))?;
                }
            }
            "textDocument/completion" => {
                if let Some(req_id) = id {
                    let params = json_obj_get(&msg, "params");
                    let uri = params
                        .and_then(|p| json_obj_get(p, "textDocument"))
                        .and_then(|t| json_obj_get(t, "uri"))
                        .and_then(json_str)
                        .unwrap_or("");
                    let pos = extract_position(params);
                    let items = build_completions(&state, &canonicalize_uri(uri), pos);
                    write_lsp_message(writer, &rpc_result(req_id, items))?;
                }
            }
            "textDocument/documentSymbol" => {
                if let Some(req_id) = id {
                    let uri = json_obj_get(&msg, "params")
                        .and_then(|p| json_obj_get(p, "textDocument"))
                        .and_then(|t| json_obj_get(t, "uri"))
                        .and_then(json_str)
                        .unwrap_or("");
                    let syms = build_document_symbols(&state, &canonicalize_uri(uri));
                    write_lsp_message(writer, &rpc_result(req_id, syms))?;
                }
            }
            "workspace/symbol" => {
                if let Some(req_id) = id {
                    let query = json_obj_get(&msg, "params")
                        .and_then(|p| json_obj_get(p, "query"))
                        .and_then(json_str)
                        .unwrap_or("");
                    let syms = build_workspace_symbols(&state, query);
                    write_lsp_message(writer, &rpc_result(req_id, syms))?;
                }
            }
            "textDocument/formatting" => {
                if let Some(req_id) = id {
                    let uri = json_obj_get(&msg, "params")
                        .and_then(|p| json_obj_get(p, "textDocument"))
                        .and_then(|t| json_obj_get(t, "uri"))
                        .and_then(json_str)
                        .unwrap_or("");
                    let edits = build_formatting_edits(&state.raw_docs, &canonicalize_uri(uri));
                    write_lsp_message(writer, &rpc_result(req_id, edits))?;
                }
            }
            "textDocument/semanticTokens/full" => {
                if let Some(req_id) = id {
                    let uri = json_obj_get(&msg, "params")
                        .and_then(|p| json_obj_get(p, "textDocument"))
                        .and_then(|t| json_obj_get(t, "uri"))
                        .and_then(json_str)
                        .unwrap_or("");
                    let tokens = build_semantic_tokens_full(&state, &canonicalize_uri(uri));
                    write_lsp_message(writer, &rpc_result(req_id, tokens))?;
                }
            }
            "textDocument/inlayHint" => {
                if let Some(req_id) = id {
                    let params = json_obj_get(&msg, "params");
                    let uri = params
                        .and_then(|p| json_obj_get(p, "textDocument"))
                        .and_then(|t| json_obj_get(t, "uri"))
                        .and_then(json_str)
                        .unwrap_or("");
                    let hints = build_inlay_hints(&state, &canonicalize_uri(uri), params);
                    write_lsp_message(writer, &rpc_result(req_id, hints))?;
                }
            }
            "textDocument/references" => {
                if let Some(req_id) = id {
                    let params = json_obj_get(&msg, "params");
                    let uri = params
                        .and_then(|p| json_obj_get(p, "textDocument"))
                        .and_then(|t| json_obj_get(t, "uri"))
                        .and_then(json_str)
                        .unwrap_or("");
                    let pos = extract_position(params);
                    let refs = build_references(&state, &canonicalize_uri(uri), pos, params);
                    write_lsp_message(writer, &rpc_result(req_id, refs))?;
                }
            }
            "textDocument/prepareRename" => {
                if let Some(req_id) = id {
                    let params = json_obj_get(&msg, "params");
                    let uri = params
                        .and_then(|p| json_obj_get(p, "textDocument"))
                        .and_then(|t| json_obj_get(t, "uri"))
                        .and_then(json_str)
                        .unwrap_or("");
                    let pos = extract_position(params);
                    let prep = build_prepare_rename(&state, &canonicalize_uri(uri), pos);
                    write_lsp_message(writer, &rpc_result(req_id, prep))?;
                }
            }
            "textDocument/rename" => {
                if let Some(req_id) = id {
                    let params = json_obj_get(&msg, "params");
                    let uri = params
                        .and_then(|p| json_obj_get(p, "textDocument"))
                        .and_then(|t| json_obj_get(t, "uri"))
                        .and_then(json_str)
                        .unwrap_or("");
                    let pos = extract_position(params);
                    let new_name = params
                        .and_then(|p| json_obj_get(p, "newName"))
                        .and_then(json_str)
                        .unwrap_or("");
                    match build_rename(&state, &canonicalize_uri(uri), pos, new_name) {
                        Ok(edit) => write_lsp_message(writer, &rpc_result(req_id, edit))?,
                        Err(e) => write_lsp_message(writer, &rpc_error(req_id, -32602, e))?,
                    }
                }
            }
            "textDocument/codeAction" => {
                if let Some(req_id) = id {
                    let params = json_obj_get(&msg, "params");
                    let uri = params
                        .and_then(|p| json_obj_get(p, "textDocument"))
                        .and_then(|t| json_obj_get(t, "uri"))
                        .and_then(json_str)
                        .unwrap_or("");
                    let actions = build_code_actions(&state, &canonicalize_uri(uri), uri, params);
                    write_lsp_message(writer, &rpc_result(req_id, actions))?;
                }
            }
            "trout/proofStatus" => {
                if let Some(req_id) = id {
                    let uri = json_obj_get(&msg, "params")
                        .and_then(|p| json_obj_get(p, "textDocument"))
                        .and_then(|t| json_obj_get(t, "uri"))
                        .and_then(json_str)
                        .unwrap_or("");
                    let status = build_proof_status(&state, &canonicalize_uri(uri));
                    write_lsp_message(writer, &rpc_result(req_id, status))?;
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

fn canonicalize_uri(uri: &str) -> String {
    trout_check::paths::path_from_uri(uri)
        .map_or_else(|| uri.to_owned(), |p| trout_check::paths::file_uri(&p))
}

fn extract_position(params: Option<&JsonVal>) -> (usize, usize) {
    let pos = params.and_then(|p| json_obj_get(p, "position"));
    let line = pos
        .and_then(|p| json_obj_get(p, "line"))
        .and_then(json_int)
        .unwrap_or(0)
        .max(0) as usize;
    let col = pos
        .and_then(|p| json_obj_get(p, "character"))
        .and_then(json_int)
        .unwrap_or(0)
        .max(0) as usize;
    (line, col)
}

fn token_at_position(src: &str, line: usize, character: usize) -> Option<(String, String)> {
    let line_str = src.lines().nth(line)?;
    let bytes = line_str.as_bytes();
    if bytes.is_empty() {
        return None;
    }
    let idx = character.min(bytes.len().saturating_sub(1));
    let is_ident = |b: u8| b.is_ascii_alphanumeric() || b == b'_';
    let mut s = idx;
    if !is_ident(bytes[s]) && s > 0 && is_ident(bytes[s - 1]) {
        s -= 1;
    }
    if !is_ident(bytes[s]) {
        return None;
    }
    let mut start = s;
    while start > 0 && is_ident(bytes[start - 1]) {
        start -= 1;
    }
    let mut end = s + 1;
    while end < bytes.len() && is_ident(bytes[end]) {
        end += 1;
    }
    let word = line_str[start..end].to_string();
    let prefix = line_str[..start].trim_end().to_string();
    Some((word, prefix))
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
    let reports = verify_workspace(&files, &db.trust_modules, &db.policy);
    for r in &reports {
        for ob in &r.obligations {
            if !ob.status.is_proven() {
                diags.push(lsp_diag(ob.code, 1, &ob.message, ob.span, &map));
            }
        }
    }

    diags
}

pub(crate) fn span_to_lsp_range(span: Span, map: &SourceFileMap) -> JsonVal {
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
    JsonVal::Object(range)
}

fn lsp_diag(code: &str, severity: i128, message: &str, span: Span, map: &SourceFileMap) -> JsonVal {
    let mut d = BTreeMap::new();
    d.insert("range".into(), span_to_lsp_range(span, map));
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

fn build_hover(state: &LspState, uri: &str, pos: (usize, usize)) -> JsonVal {
    let symbols = state.index_symbols();
    let files = state.db.files();
    let reports: Vec<VerificationReport> =
        verify_workspace(&files, &state.db.trust_modules, &state.db.policy);

    let matched: Vec<&IndexedSymbol> = if let Some(src) = state.raw_docs.get(uri)
        && let Some((word, _)) = token_at_position(src, pos.0, pos.1)
    {
        symbols
            .iter()
            .filter(|s| s.name == word || s.qualified_name == word)
            .collect()
    } else {
        Vec::new()
    };

    let targets: Vec<&IndexedSymbol> = if !matched.is_empty() {
        matched
    } else {
        symbols.iter().filter(|s| s.uri == uri).collect()
    };

    if targets.is_empty() {
        // Fall back to full workspace surface if file has no local symbols
        let checked = state.db.check(CheckOptions {
            strict_verify: false,
        });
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
        return make_markdown_hover(lines.join("\n\n"));
    }

    let mut sections = Vec::new();
    for sym in targets {
        let proof_tag = reports
            .iter()
            .find(|r| r.symbol == sym.qualified_name || r.symbol == sym.name)
            .map(|r| r.overall.tag())
            .unwrap_or("symbol");
        let mut block = format!(
            "**{}** [`{}`]\n```trout\n{}\n```",
            sym.qualified_name, proof_tag, sym.signature
        );
        if !sym.effects.is_empty() {
            block.push_str(&format!("\n- Effects: `! {}`", sym.effects.join(", ")));
        }
        for c in &sym.contracts {
            block.push_str(&format!("\n- Contract: `{c}`"));
        }
        sections.push(block);
    }

    make_markdown_hover(sections.join("\n\n"))
}

fn make_markdown_hover(value: String) -> JsonVal {
    let mut contents = BTreeMap::new();
    contents.insert("kind".into(), JsonVal::Str("markdown".into()));
    contents.insert("value".into(), JsonVal::Str(value));
    let mut hover = BTreeMap::new();
    hover.insert("contents".into(), JsonVal::Object(contents));
    JsonVal::Object(hover)
}

fn build_definition(state: &LspState, uri: &str, pos: (usize, usize)) -> JsonVal {
    let Some(src) = state.raw_docs.get(uri) else {
        return JsonVal::Null;
    };
    let Some((word, prefix)) = token_at_position(src, pos.0, pos.1) else {
        return JsonVal::Null;
    };

    // 1. If cursor is on `use <module_name>`, jump directly to `<src_dir>/<module_name>.tr`!
    if prefix == "use" || prefix.ends_with(" use") {
        let suffix = format!("/{word}.tr");
        if let Some(target_uri) = state.raw_docs.keys().find(|u| u.ends_with(&suffix)) {
            let map = SourceFileMap::new(target_uri, &state.raw_docs[target_uri]);
            return make_location(target_uri, Span::new(0, 0), &map);
        }
    }

    // 2. Look up symbol across all files in the multi-file workspace
    let symbols = state.index_symbols();
    let best = symbols
        .iter()
        .find(|s| s.qualified_name == word)
        .or_else(|| {
            // Prefer exact method match if preceded by `.`
            if prefix.ends_with('.') {
                symbols.iter().find(|s| s.name == word && s.lsp_kind == 6)
            } else {
                None
            }
        })
        .or_else(|| symbols.iter().find(|s| s.name == word));

    if let Some(sym) = best
        && let Some(target_src) = state.raw_docs.get(&sym.uri)
    {
        let map = SourceFileMap::new(&sym.uri, target_src);
        return make_location(&sym.uri, sym.span, &map);
    }

    JsonVal::Null
}

pub(crate) fn make_location(uri: &str, span: Span, map: &SourceFileMap) -> JsonVal {
    let mut loc = BTreeMap::new();
    loc.insert("uri".into(), JsonVal::Str(uri.into()));
    loc.insert("range".into(), span_to_lsp_range(span, map));
    JsonVal::Object(loc)
}

fn build_completions(state: &LspState, uri: &str, pos: (usize, usize)) -> JsonVal {
    let symbols = state.index_symbols();
    let line_prefix = state
        .raw_docs
        .get(uri)
        .and_then(|s| s.lines().nth(pos.0))
        .map(|l| &l[..pos.1.min(l.len())])
        .unwrap_or("");
    let is_dot = line_prefix.trim_end().ends_with('.');
    let is_colon = line_prefix.trim_end().ends_with("::");

    let mut items = Vec::new();
    let mut seen = std::collections::BTreeSet::new();

    if is_dot {
        for sym in &symbols {
            if (sym.lsp_kind == 6 || sym.lsp_kind == 8) && seen.insert(sym.name.clone()) {
                items.push(make_completion_item(
                    &sym.name,
                    if sym.lsp_kind == 6 { 2 } else { 5 }, // Method=2, Field=5
                    &sym.signature,
                ));
            }
        }
        for (name, detail) in [
            ("remaining", "fn remaining(self) -> usize (@stack)"),
            (
                "alloc_slice",
                "fn alloc_slice[T](mut self, len: usize, init: T) -> Slice[T]",
            ),
            (
                "try_alloc_slice",
                "fn try_alloc_slice[T](mut self, len: usize, init: T) -> Result[Slice[T], PoolFull]",
            ),
            (
                "try_split",
                "fn try_split(mut self, a: usize, b: usize) -> Result[(SubPool, SubPool), PoolFull]",
            ),
            ("freeze", "fn freeze(move self) -> Slice[T]"),
            ("len", "len: usize"),
        ] {
            if seen.insert(name.to_string()) {
                items.push(make_completion_item(name, 2, detail));
            }
        }
    } else if is_colon {
        for sym in &symbols {
            if (sym.lsp_kind == 6 || sym.lsp_kind == 22) && seen.insert(sym.name.clone()) {
                items.push(make_completion_item(&sym.name, 2, &sym.signature));
            }
        }
        for (name, detail) in [
            ("fixed", "StackPool::fixed(bytes: usize) -> @stack"),
            (
                "virtual",
                "StackPool::virtual(bytes: usize) -> @stack ! Mem",
            ),
        ] {
            if seen.insert(name.to_string()) {
                items.push(make_completion_item(name, 3, detail));
            }
        }
    } else {
        for sym in &symbols {
            if sym.lsp_kind != 8 && seen.insert(sym.name.clone()) {
                let ckind = match sym.lsp_kind {
                    12 | 6 => 3, // Function
                    23 => 22,    // Struct
                    10 => 13,    // Enum
                    11 => 8,     // Interface/Spec
                    14 => 21,    // Constant
                    _ => 1,
                };
                items.push(make_completion_item(&sym.name, ckind, &sym.signature));
            }
        }
        for kw in [
            "fn", "pub", "struct", "enum", "spec", "impl", "use", "let", "mut", "pool", "req",
            "ens", "inv", "old", "async", "scope", "match", "if", "else", "for", "while", "return",
        ] {
            if seen.insert(kw.to_string()) {
                items.push(make_completion_item(kw, 14, "Trout keyword"));
            }
        }
    }

    JsonVal::Array(items)
}

fn make_completion_item(label: &str, kind: i128, detail: &str) -> JsonVal {
    let mut o = BTreeMap::new();
    o.insert("label".into(), JsonVal::Str(label.into()));
    o.insert("kind".into(), JsonVal::Int(kind));
    o.insert("detail".into(), JsonVal::Str(detail.into()));
    JsonVal::Object(o)
}

fn build_document_symbols(state: &LspState, uri: &str) -> JsonVal {
    let Some(src) = state.raw_docs.get(uri) else {
        return JsonVal::Array(vec![]);
    };
    let map = SourceFileMap::new(uri, src);
    let syms = state.index_symbols();
    JsonVal::Array(
        syms.into_iter()
            .filter(|s| s.uri == uri)
            .map(|s| make_symbol_info(&s, &map))
            .collect(),
    )
}

fn build_workspace_symbols(state: &LspState, query: &str) -> JsonVal {
    let q = query.to_ascii_lowercase();
    let syms = state.index_symbols();
    let mut out = Vec::new();
    for s in syms {
        if !q.is_empty()
            && !s.name.to_ascii_lowercase().contains(&q)
            && !s.qualified_name.to_ascii_lowercase().contains(&q)
        {
            continue;
        }
        if let Some(src) = state.raw_docs.get(&s.uri) {
            let map = SourceFileMap::new(&s.uri, src);
            out.push(make_symbol_info(&s, &map));
        }
    }
    JsonVal::Array(out)
}

fn make_symbol_info(sym: &IndexedSymbol, map: &SourceFileMap) -> JsonVal {
    let mut o = BTreeMap::new();
    o.insert("name".into(), JsonVal::Str(sym.qualified_name.clone()));
    o.insert("kind".into(), JsonVal::Int(sym.lsp_kind));
    if let Some(c) = &sym.container {
        o.insert("containerName".into(), JsonVal::Str(c.clone()));
    }
    o.insert("location".into(), make_location(&sym.uri, sym.span, map));
    JsonVal::Object(o)
}

pub(crate) fn build_formatting_edits(raw_docs: &BTreeMap<String, String>, uri: &str) -> JsonVal {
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

fn fmt_sig_one_line(sig: &FnSig) -> String {
    let params: Vec<String> = sig
        .params
        .iter()
        .map(|p| match p {
            Param::Receiver { mode, .. } => match mode {
                ParamMode::In => "self".into(),
                ParamMode::Mut => "mut self".into(),
                ParamMode::Move => "move self".into(),
            },
            Param::Named { mode, name, ty, .. } => {
                let m = match mode {
                    ParamMode::In => "",
                    ParamMode::Mut => "mut ",
                    ParamMode::Move => "move ",
                };
                let t_str = match ty {
                    ParamType::Type(t) => fmt_type(t),
                    ParamType::StackPool => "@stack".into(),
                };
                format!("{m}{name}: {t_str}")
            }
        })
        .collect();
    let ret = sig
        .ret_type
        .as_ref()
        .map(|t| format!(" -> {}", fmt_type(t)))
        .unwrap_or_default();
    let eff = if sig.effects.is_empty() {
        String::new()
    } else {
        let es: Vec<&str> = sig.effects.iter().map(|e| e.name.as_str()).collect();
        format!(" ! {}", es.join(", "))
    };
    format!("fn {}({}){ret}{eff}", sig.name, params.join(", "))
}

pub(crate) fn fmt_type(ty: &TypeExpr) -> String {
    match &ty.kind {
        TypeKind::Named {
            path, args, region, ..
        } => {
            let mut s = path.display_str();
            if !args.is_empty() {
                let a: Vec<String> = args
                    .iter()
                    .map(|ta| match ta {
                        TypeArg::Type(t) => fmt_type(t),
                        TypeArg::Effect(e) => e.name.clone(),
                    })
                    .collect();
                s.push_str(&format!("[{}]", a.join(", ")));
            }
            if let Some(r) = region {
                s.push_str(&format!(" @{r}"));
            }
            s
        }
        TypeKind::Tuple(ts) => {
            let inner: Vec<String> = ts.iter().map(fmt_type).collect();
            format!("({})", inner.join(", "))
        }
        TypeKind::Dyn(p) => format!("dyn {}", p.display_str()),
        TypeKind::Array { elem, .. } => format!("[{}; _]", fmt_type(elem)),
        TypeKind::Fn { params, ret, .. } => {
            let ps: Vec<String> = params.iter().map(fmt_type).collect();
            let r = ret
                .as_ref()
                .map(|t| format!(" -> {}", fmt_type(t)))
                .unwrap_or_default();
            format!("fn({}){r}", ps.join(", "))
        }
    }
}

fn fmt_contracts(clauses: &[ContractClause], src: &str) -> Vec<String> {
    clauses
        .iter()
        .map(|c| {
            let s = c.span.start.min(src.len());
            let e = c.span.end.min(src.len());
            if s < e {
                src[s..e].trim().to_string()
            } else {
                format!("{:?}", c.kind)
            }
        })
        .collect()
}

/// Ensures VerifierPolicy remains imported cleanly.
#[allow(dead_code)]
fn _policy_ref(_: VerifierPolicy) {}
