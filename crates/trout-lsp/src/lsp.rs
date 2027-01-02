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
use crate::positions::{EditorMap, byte_column};
use crate::session::{Session, document_uri};
use std::collections::BTreeMap;
use std::io::{BufRead, Write};
use std::path::PathBuf;
use trout_check::{CheckOptions, VerifierPolicy};
use trout_core::JsonVal;
use trout_db::TroutDb;
use trout_syntax::ast::*;
use trout_syntax::{Span, format_source, parse_source};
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
    pub(crate) open: BTreeMap<String, String>,
    pub(crate) manifest: Option<PathBuf>,
    pub(crate) target: Option<trout_check::TargetProfile>,
    pub(crate) error: Option<String>,
}

impl LspState {
    pub(crate) fn document_key(&self, path: &std::path::Path) -> String {
        let raw = path.to_string_lossy();
        if self.raw_docs.contains_key(raw.as_ref()) || !path.is_absolute() {
            raw.into_owned()
        } else {
            trout_check::paths::file_uri(path)
        }
    }

    /// Manifest bindings use canonical filesystem paths (including verbatim Windows
    /// paths). Loose editor buffers can instead be keyed by the original URI.
    pub(crate) fn binding_path(&self, uri: &str) -> std::path::PathBuf {
        let resolutions = self.db.resolutions();
        let uri_path = std::path::Path::new(uri);
        if resolutions.module(uri_path).is_some() {
            return uri_path.to_owned();
        }
        let path = trout_check::paths::path_from_uri(uri).unwrap_or_else(|| uri_path.to_owned());
        if resolutions.module(&path).is_some() {
            path
        } else {
            path.canonicalize().unwrap_or(path)
        }
    }

    pub(crate) fn index_symbols(&self) -> Vec<IndexedSymbol> {
        self.collect_symbols(None)
    }

    fn visible_symbols(&self, uri: &str) -> Vec<IndexedSymbol> {
        self.collect_symbols(self.db.resolutions().module(&self.binding_path(uri)))
    }

    fn collect_symbols(&self, from: Option<&str>) -> Vec<IndexedSymbol> {
        let mut out = Vec::new();
        for (file, src, ast) in self.db.parsed_entries() {
            let normalized;
            let uri = if std::path::Path::new(file).is_absolute() {
                normalized = trout_check::paths::file_uri(std::path::Path::new(file));
                &normalized
            } else {
                file
            };
            let owner = self
                .db
                .resolutions()
                .module(std::path::Path::new(file))
                .unwrap_or("");
            let visible =
                |v: trout_syntax::ast::Visibility| from.is_none_or(|f| v.accessible_from(owner, f));
            for item in &ast.items {
                if !matches!(item.kind, TopItemKind::Impl(_)) && !visible(item.visibility) {
                    continue;
                }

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
                        for f in st.fields.iter().filter(|f| visible(f.visibility)) {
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
                        for m in sp.members.iter().filter(|m| visible(m.visibility)) {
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
                        for m in imp.members.iter().filter(|m| visible(m.visibility)) {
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
    trout_syntax::documents::with_editor_documents(|| serve(reader, writer))
}

fn serve(reader: &mut impl BufRead, writer: &mut impl Write) -> Result<(), String> {
    let mut session = Session::default();
    let mut shutdown_requested = false;

    while let Some(msg) = read_lsp_message(reader)? {
        let method = json_obj_get(&msg, "method")
            .and_then(json_str)
            .unwrap_or("");
        let id = json_obj_get(&msg, "id").cloned();

        if method == "exit" {
            break;
        }
        if shutdown_requested {
            if let Some(id) = id {
                write_lsp_message(writer, &rpc_error(id, -32600, "server is shutting down"))?;
            }
            continue;
        }
        let params = json_obj_get(&msg, "params");
        let client = params
            .and_then(|p| json_obj_get(p, "textDocument"))
            .and_then(|td| json_obj_get(td, "uri"))
            .and_then(json_str)
            .unwrap_or("");
        let Some(uri) = document_uri(client) else {
            if let Some(id) = id {
                write_lsp_message(writer, &rpc_error(id, -32602, "invalid file URI"))?;
            }
            continue;
        };
        let state = session.project(&uri);
        match method {
            "initialize" => {
                if let Some(params) = params
                    && let Err(message) = session.initialize(params)
                {
                    if let Some(id) = id {
                        write_lsp_message(writer, &rpc_error(id, -32602, message))?;
                    }
                    continue;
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
                caps.insert("positionEncoding".into(), JsonVal::Str("utf-16".into()));
                caps.insert(
                    "textDocumentSync".into(),
                    crate::json_rpc::parse_json(
                        r#"{"openClose":true,"change":1,"save":{"includeText":true}}"#,
                    )?,
                );
                caps.insert("workspace".into(), crate::json_rpc::parse_json(
                    r#"{"fileOperations":{"didRename":{"filters":[{"scheme":"file","pattern":{"glob":"**/*.tr"}}]}}}"#)?);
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
            "textDocument/didOpen"
            | "textDocument/didChange"
            | "textDocument/didSave"
            | "textDocument/didClose" => {
                if let Some(params) = params
                    && !uri.is_empty()
                {
                    state.sync(method, &uri, client, params, writer)?;
                }
            }
            "workspace/didChangeConfiguration" => {
                if let Some(params) = params {
                    session.configure(params, writer)?;
                }
            }
            "workspace/didRenameFiles" => {
                if let Some(params) = params {
                    session.rename(params, writer)?;
                }
            }
            "textDocument/hover" => {
                if let Some(req_id) = id {
                    let pos = extract_position(params);
                    let hover = build_hover(state, &uri, pos);
                    write_lsp_message(writer, &rpc_result(req_id, hover))?;
                }
            }
            "textDocument/definition" => {
                if let Some(req_id) = id {
                    let pos = extract_position(params);
                    let loc = build_definition(state, &uri, pos);
                    write_lsp_message(writer, &rpc_result(req_id, loc))?;
                }
            }
            "textDocument/completion" => {
                if let Some(req_id) = id {
                    let pos = extract_position(params);
                    let items = build_completions(state, &uri, pos);
                    write_lsp_message(writer, &rpc_result(req_id, items))?;
                }
            }
            "textDocument/documentSymbol" => {
                if let Some(req_id) = id {
                    let syms = build_document_symbols(state, &uri);
                    write_lsp_message(writer, &rpc_result(req_id, syms))?;
                }
            }
            "workspace/symbol" => {
                if let Some(req_id) = id {
                    let query = json_obj_get(&msg, "params")
                        .and_then(|p| json_obj_get(p, "query"))
                        .and_then(json_str)
                        .unwrap_or("");
                    let syms = build_workspace_symbols(state, query);
                    write_lsp_message(writer, &rpc_result(req_id, syms))?;
                }
            }
            "textDocument/formatting" => {
                if let Some(req_id) = id {
                    let edits = build_formatting_edits(&state.raw_docs, &uri);
                    write_lsp_message(writer, &rpc_result(req_id, edits))?;
                }
            }
            "textDocument/semanticTokens/full" => {
                if let Some(req_id) = id {
                    let tokens = build_semantic_tokens_full(state, &uri);
                    write_lsp_message(writer, &rpc_result(req_id, tokens))?;
                }
            }
            "textDocument/inlayHint" => {
                if let Some(req_id) = id {
                    let hints = build_inlay_hints(state, &uri, params);
                    write_lsp_message(writer, &rpc_result(req_id, hints))?;
                }
            }
            "trout/namespaceStats" => {
                if let Some(req_id) = id {
                    write_lsp_message(
                        writer,
                        &rpc_result(
                            req_id,
                            JsonVal::Object(BTreeMap::from([(
                                "parsed_units".into(),
                                JsonVal::Int(trout_syntax::documents::parse_count() as i128),
                            )])),
                        ),
                    )?;
                }
            }
            "textDocument/references" => {
                if let Some(req_id) = id {
                    let pos = extract_position(params);
                    let refs = build_references(state, &uri, pos, params);
                    write_lsp_message(writer, &rpc_result(req_id, refs))?;
                }
            }
            "textDocument/prepareRename" => {
                if let Some(req_id) = id {
                    let pos = extract_position(params);
                    let prep = build_prepare_rename(state, &uri, pos);
                    write_lsp_message(writer, &rpc_result(req_id, prep))?;
                }
            }
            "textDocument/rename" => {
                if let Some(req_id) = id {
                    let pos = extract_position(params);
                    let new_name = params
                        .and_then(|p| json_obj_get(p, "newName"))
                        .and_then(json_str)
                        .unwrap_or("");
                    match build_rename(state, &uri, pos, new_name) {
                        Ok(edit) => write_lsp_message(writer, &rpc_result(req_id, edit))?,
                        Err(e) => write_lsp_message(writer, &rpc_error(req_id, -32602, e))?,
                    }
                }
            }
            "textDocument/codeAction" => {
                if let Some(req_id) = id {
                    let actions = build_code_actions(state, &uri, client, params);
                    write_lsp_message(writer, &rpc_result(req_id, actions))?;
                }
            }
            "trout/proofStatus" => {
                if let Some(req_id) = id {
                    let status = build_proof_status(state, &uri);
                    write_lsp_message(writer, &rpc_result(req_id, status))?;
                }
            }
            "shutdown" => {
                shutdown_requested = true;
                if let Some(req_id) = id {
                    write_lsp_message(writer, &rpc_result(req_id, JsonVal::Null))?;
                }
            }
            _ => {
                if let Some(req_id) = id {
                    let msg_txt = format!("method not supported: `{method}`");
                    write_lsp_message(writer, &rpc_error(req_id, -32601, msg_txt))?;
                }
            }
        }
    }

    Ok(())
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
    let idx = byte_column(line_str, character).min(bytes.len().saturating_sub(1));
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

fn diagnostic_byte_range(text: &str) -> Option<Span> {
    let (start, rest) = text.split_once("..")?;
    let end = rest.split(|c: char| !c.is_ascii_digit()).next()?;
    Some(Span {
        start: start.parse().ok()?,
        end: end.parse().ok()?,
    })
}

impl LspState {
    pub(crate) fn publish(&self, primary: &str, writer: &mut impl Write) -> Result<(), String> {
        let Some(first) = self.open.keys().next() else {
            return Ok(());
        };
        let primary = if self.open.contains_key(primary) {
            primary
        } else {
            first
        };
        let mut diagnostics: BTreeMap<&str, Vec<JsonVal>> = BTreeMap::new();
        if let Some(error) = &self.error {
            let mut binding = None;
            for uri in self.open.keys() {
                let text = &self.raw_docs[uri];
                let key = if self.manifest.is_some() {
                    self.binding_path(uri)
                } else {
                    std::path::PathBuf::from(uri)
                };
                match trout_syntax::documents::parse_document(&key, text) {
                    Ok(ast) => {
                        let path = self.binding_path(uri);
                        // Manifest diagnostics carry file-local byte ranges. Match only
                        // an actual import so a declaration in another buffer cannot win.
                        for p in [path.to_string_lossy().as_ref(), uri.as_str()] {
                            for (at, marker) in error.match_indices(&format!("{p}:")) {
                                let tail = &error[at + marker.len()..];
                                if let Some(span) = diagnostic_byte_range(tail)
                                    && ast.module_imports().any(|i| i.span == span)
                                    && binding.is_none_or(|(position, _, _)| at < position)
                                {
                                    binding = Some((at, uri.as_str(), span));
                                }
                            }
                        }
                    }
                    Err(err) => {
                        diagnostics.entry(uri).or_default().push(lsp_diag(
                            "E0101",
                            1,
                            &err.message,
                            err.span,
                            &EditorMap::new(uri, text),
                        ));
                    }
                }
            }
            if diagnostics.is_empty() {
                let (_, uri, span) = binding.unwrap_or((0, primary, Span::default()));
                diagnostics.entry(uri).or_default().push(lsp_diag(
                    "E0101",
                    1,
                    error,
                    span,
                    &EditorMap::new(uri, &self.raw_docs[uri]),
                ));
            }
        } else {
            // Avoid building signatures and line maps on clean edits.
            let symbols = std::cell::LazyCell::new(|| self.index_symbols());
            let mut maps = BTreeMap::new();
            let mut add = |name: &str, file: Option<&str>, code: &str, message: &str, span| {
                let by_path = file.and_then(|path| {
                    self.open.keys().find(|uri| {
                        *uri == path || self.binding_path(uri) == std::path::Path::new(path)
                    })
                });
                let owner = match (by_path, file) {
                    (Some(uri), _) => uri,
                    // The error is in a file that isn't open.
                    (None, Some(_)) => return,
                    (None, None) => symbols
                        .iter()
                        .find(|s| s.qualified_name == name)
                        .map_or(primary, |s| s.uri.as_str()),
                };
                // A source span is local to its defining file.
                if let Some((uri, _)) = self.open.get_key_value(owner) {
                    let map = maps
                        .entry(uri)
                        .or_insert_with(|| EditorMap::new(uri, &self.raw_docs[uri]));
                    diagnostics
                        .entry(uri.as_str())
                        .or_default()
                        .push(lsp_diag(code, 1, message, span, map));
                }
            };
            let paths = self.db.parsed_entries();
            for d in crate::check_program(&self.db, CheckOptions::default()) {
                let file = d.file.map(|i| paths[i].0);
                add(&d.symbol, file, d.code, &d.message, d.span);
            }
            for r in verify_workspace(&self.db.files(), &self.db.trust_modules, &self.db.policy) {
                for ob in r.obligations {
                    if !ob.status.is_proven() {
                        add(&r.symbol, None, ob.code, &ob.message, ob.span);
                    }
                }
            }
        }
        for uri in std::iter::once(primary).chain(
            self.open
                .keys()
                .map(String::as_str)
                .filter(|u| *u != primary),
        ) {
            write_lsp_message(
                writer,
                &publish_diagnostics_notif(
                    &self.open[uri],
                    diagnostics.remove(uri).unwrap_or_default(),
                ),
            )?;
        }
        Ok(())
    }
}

pub(crate) fn span_to_lsp_range(span: Span, map: &EditorMap) -> JsonVal {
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

fn lsp_diag(code: &str, severity: i128, message: &str, span: Span, map: &EditorMap) -> JsonVal {
    let mut d = BTreeMap::new();
    d.insert("range".into(), span_to_lsp_range(span, map));
    d.insert("severity".into(), JsonVal::Int(severity));
    d.insert("code".into(), JsonVal::Str(code.into()));
    d.insert("source".into(), JsonVal::Str("trout".into()));
    d.insert("message".into(), JsonVal::Str(message.into()));
    JsonVal::Object(d)
}

pub(crate) fn publish_diagnostics_notif(uri: &str, diags: Vec<JsonVal>) -> JsonVal {
    let mut params = BTreeMap::new();
    params.insert("uri".into(), JsonVal::Str(uri.into()));
    params.insert("diagnostics".into(), JsonVal::Array(diags));
    rpc_notification("textDocument/publishDiagnostics", JsonVal::Object(params))
}

fn build_hover(state: &LspState, uri: &str, pos: (usize, usize)) -> JsonVal {
    if let Some(src) = state.raw_docs.get(uri)
        && let Ok(ns) = state.db.namespace()
        && let Some(n) = ns
            .at(
                &state.binding_path(uri),
                crate::positions::lsp_pos_to_offset(src, pos.0, pos.1),
            )
            .and_then(|o| o.symbol)
    {
        let sym = &ns.symbols[n];
        let mut value = format!("**{}**\n```trout\n{}\n```", sym.canonical, sym.detail);
        if let Some(name) = &sym.linked_function
            && let Some(report) =
                verify_workspace(&state.db.files(), &state.db.trust_modules, &state.db.policy)
                    .iter()
                    .find(|r| &r.symbol == name)
        {
            value.push_str(&format!("\nProof: {}", report.overall.tag()));
        }
        return make_markdown_hover(value);
    }
    let symbols = state.visible_symbols(uri);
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

    // Imports, public aliases and their uses all navigate to the canonical definition.
    let offset = crate::positions::lsp_pos_to_offset(src, pos.0, pos.1);
    let path = state.binding_path(uri);
    let resolutions = state.db.resolutions();
    // A resolved use in an implementation file already points to its definition.
    // Do not rebuild a workspace-wide occurrence index just to follow one leaf.
    if let Some((span, binding)) = resolutions.reference_at(&path, offset)
        && binding.remaining_segments == 0
        && src
            .get(offset..span.end)
            .is_some_and(|rest| !rest.contains("::"))
        && !binding
            .declaration
            .file
            .to_string_lossy()
            .ends_with(".spec.tr")
    {
        let dest = state.document_key(&binding.declaration.file);
        if let Some(text) = state.raw_docs.get(&dest) {
            return make_location(
                &dest,
                binding.declaration.span,
                &EditorMap::new(&dest, text),
            );
        }
    }
    if let Ok(ns) = state.db.namespace()
        && let Some(n) = ns.at(&path, offset).and_then(|o| o.symbol)
    {
        let loc = ns.symbols[n].location();
        let dest = state.document_key(&loc.file);
        if let Some(text) = state.raw_docs.get(&dest) {
            return make_location(&dest, loc.span, &EditorMap::new(&dest, text));
        }
    }
    let imported = resolutions
        .imports()
        .get(&path)
        .into_iter()
        .flat_map(|scope| scope.values().flatten())
        .find(|target| target.use_span.start <= offset && offset < target.use_span.end)
        .map(|target| {
            (
                &target.definition,
                target
                    .declaration
                    .as_ref()
                    .map_or(Span::default(), |d| d.span),
            )
        });
    let resolved = imported.or_else(|| {
        resolutions
            .references(&path)
            .find(|(span, r)| {
                span.start <= offset && offset < span.end && r.remaining_segments == 0
            })
            .map(|(_, r)| (&r.declaration.file, r.declaration.span))
    });
    if let Some((dest, declaration)) = resolved {
        let target_uri = if dest.is_absolute() {
            trout_check::paths::file_uri(dest)
        } else {
            dest.display().to_string()
        };
        if let Some(source) = state.raw_docs.get(&target_uri) {
            let span = state
                .db
                .parsed_entries()
                .into_iter()
                .find(|(file, _, _)| std::path::Path::new(file) == dest.as_ref())
                .and_then(|(_, _, ast)| ast.items.iter().find(|item| item.span == declaration))
                .map(|item| match &item.kind {
                    TopItemKind::Fn(f) | TopItemKind::GhostFn(f) => f.sig.span,
                    _ => declaration,
                })
                .unwrap_or(declaration);
            return make_location(&target_uri, span, &EditorMap::new(&target_uri, source));
        }
    }

    // 2. Look up symbol across all files in the multi-file workspace
    let symbols = state.visible_symbols(uri);
    let mut candidates = symbols.iter().filter(|s| {
        (s.qualified_name == word || s.name == word)
            && (!prefix.ends_with('.') || matches!(s.lsp_kind, 6 | 8))
    });
    let best = candidates.next().filter(|_| candidates.next().is_none());
    if let Some(sym) = best
        && let Some(target_src) = state.raw_docs.get(&sym.uri)
    {
        let map = EditorMap::new(&sym.uri, target_src);
        return make_location(&sym.uri, sym.span, &map);
    }

    JsonVal::Null
}

pub(crate) fn make_location(uri: &str, span: Span, map: &EditorMap) -> JsonVal {
    let mut loc = BTreeMap::new();
    loc.insert("uri".into(), JsonVal::Str(uri.into()));
    loc.insert("range".into(), span_to_lsp_range(span, map));
    JsonVal::Object(loc)
}

fn build_completions(state: &LspState, uri: &str, pos: (usize, usize)) -> JsonVal {
    let line_prefix = state
        .raw_docs
        .get(uri)
        .and_then(|s| s.lines().nth(pos.0))
        .map(|l| &l[..byte_column(l, pos.1)])
        .unwrap_or("");
    let is_dot = line_prefix.trim_end().ends_with('.');
    let is_colon = line_prefix.trim_end().ends_with("::");

    let mut items = Vec::new();
    let mut seen = std::collections::BTreeSet::new();

    if is_colon {
        let prefix = line_prefix
            .trim_end()
            .strip_suffix("::")
            .unwrap()
            .trim_end();
        let qualifier = prefix
            .rsplit(|c: char| !c.is_alphanumeric() && c != '_' && c != ':')
            .next()
            .unwrap_or("");
        if qualifier != "StackPool" {
            let path = state.binding_path(uri);
            let repaired;
            let db = if state.error.is_some() {
                repaired = state.completion_overlay(uri, pos);
                repaired.as_ref().unwrap_or(&state.db)
            } else {
                &state.db
            };
            let path = if db.resolutions().module(std::path::Path::new(uri)).is_some() {
                std::path::Path::new(uri)
            } else {
                &path
            };
            let candidates = db
                .namespace()
                .map(|ns| ns.completions(db, path, qualifier))
                .unwrap_or_default();
            return JsonVal::Array(
                candidates
                    .into_iter()
                    .map(|(name, detail)| {
                        make_completion_item(
                            &name,
                            if detail.starts_with("module ") { 9 } else { 6 },
                            &detail,
                        )
                    })
                    .collect(),
            );
        }
    }
    if is_dot {
        let symbols = state.visible_symbols(uri);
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
        if let Ok(ns) = state.db.namespace() {
            for (name, detail) in ns.local_completions(&state.db, &state.binding_path(uri)) {
                seen.insert(name.clone());
                items.push(make_completion_item(&name, 6, &detail));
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
    let map = EditorMap::new(uri, src);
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
            let map = EditorMap::new(&s.uri, src);
            out.push(make_symbol_info(&s, &map));
        }
    }
    JsonVal::Array(out)
}

fn make_symbol_info(sym: &IndexedSymbol, map: &EditorMap) -> JsonVal {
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
    let formatted = format_source(&ast, src);
    if &formatted == src {
        return JsonVal::Array(vec![]);
    }
    let range = span_to_lsp_range(Span::new(0, src.len()), &EditorMap::new(uri, src));
    let mut edit = BTreeMap::new();
    edit.insert("range".into(), range);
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
    let text = format!("fn {}({}){ret}{eff}", sig.name, params.join(", "));
    trout_check::without_shadow_marks(&text)
}

pub(crate) fn fmt_type(ty: &TypeExpr) -> String {
    match &ty.kind {
        TypeKind::Named {
            path, args, region, ..
        } => {
            let mut s = trout_check::without_shadow_marks(&path.display_str());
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
        TypeKind::Fn {
            params, modes, ret, ..
        } => {
            let ps: Vec<String> = params
                .iter()
                .zip(modes)
                .map(|(t, mode)| format!("{}{}", mode.prefix(), fmt_type(t)))
                .collect();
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

#[cfg(test)]
mod export_navigation_tests {
    use super::*;

    #[test]
    fn retargeting_a_public_binding_moves_import_and_call_definitions() {
        let main = "use api::{other, run as call}\nfn main() -> i64 { call() }";
        let mut state = LspState {
            db: TroutDb::new(),
            raw_docs: BTreeMap::new(),
            open: BTreeMap::new(),
            manifest: None,
            target: None,
            error: None,
        };
        for module in ["first", "second"] {
            let files = vec![
                ("main.tr".into(), main.into()),
                (
                    "api.tr".into(),
                    format!("pub use first::value as other\npub use {module}::{{value as run}}"),
                ),
                ("first.tr".into(), "pub fn value() -> i64 { 1 }".into()),
                ("second.tr".into(), "pub fn value() -> i64 { 2 }".into()),
            ];
            state.db.set_files(files.clone()).unwrap();
            state.raw_docs = files.into_iter().collect();
            for (file, pos, owner) in [
                ("main.tr", (0, main.find("other").unwrap()), "first"),
                ("main.tr", (0, main.find("run").unwrap()), module),
                ("main.tr", (0, main.find("call").unwrap()), module),
                ("main.tr", (1, 21), module),
                (
                    "api.tr",
                    (
                        1,
                        state.raw_docs["api.tr"]
                            .lines()
                            .nth(1)
                            .unwrap()
                            .find("run")
                            .unwrap(),
                    ),
                    module,
                ),
            ] {
                let JsonVal::Object(location) = build_definition(&state, file, pos) else {
                    panic!("missing definition at {file}:{pos:?}")
                };
                assert_eq!(location["uri"], JsonVal::Str(format!("{owner}.tr")));
            }
        }
    }
}
