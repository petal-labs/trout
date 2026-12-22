//! Agent Semantic Introspection MCP Server (`trout mcp`) over stdio JSON-RPC 2.0.
//!
//! Exposes `trout-db` & multi-file `trout.toml` workspace queries as first-class Model Context
//! Protocol tools so AI coding agents inspect public contracts, 3-valued proofs, effects,
//! layouts, symbol definitions, and trust boundaries directly instead of grepping raw source files.

use crate::json_rpc::{
    json_obj_get, json_str, read_mcp_message, rpc_error, rpc_result, write_mcp_message,
};
use std::collections::BTreeMap;
use std::io::{BufRead, Write};
use std::path::Path;
use trout_check::CheckOptions;
use trout_check::manifest::resolve_project;
use trout_db::TroutDb;
use trout_kernel::JsonVal;
use trout_syntax::SourceFileMap;
use trout_syntax::ast::*;
use trout_verify::verify_workspace;

pub fn run_mcp(reader: &mut impl BufRead, writer: &mut impl Write) -> Result<(), String> {
    while let Some(msg) = read_mcp_message(reader)? {
        let method = json_obj_get(&msg, "method")
            .and_then(json_str)
            .unwrap_or("");
        let id = json_obj_get(&msg, "id").cloned();

        match method {
            "initialize" => {
                let mut tools_cap = BTreeMap::new();
                tools_cap.insert("listChanged".into(), JsonVal::Bool(false));
                let mut caps = BTreeMap::new();
                caps.insert("tools".into(), JsonVal::Object(tools_cap));

                let mut info = BTreeMap::new();
                info.insert("name".into(), JsonVal::Str("trout-mcp".into()));
                info.insert("version".into(), JsonVal::Str("0.1.0".into()));

                let mut res = BTreeMap::new();
                res.insert("protocolVersion".into(), JsonVal::Str("2025-03-26".into()));
                res.insert("capabilities".into(), JsonVal::Object(caps));
                res.insert("serverInfo".into(), JsonVal::Object(info));

                if let Some(req_id) = id {
                    write_mcp_message(writer, &rpc_result(req_id, JsonVal::Object(res)))?;
                }
            }
            "notifications/initialized" => {}
            "tools/list" => {
                let tools = vec![
                    tool_schema(
                        "trout_surface",
                        "Return token-minimal public signatures, contracts, pools, and effects for Trout files or a trout.toml workspace.",
                        false,
                    ),
                    tool_schema(
                        "trout_verify",
                        "Run deterministic Tier 0/1 verification (including general AST-to-SMT proofs) and return 3-valued proven/refuted/unknown verdicts.",
                        false,
                    ),
                    tool_schema(
                        "trout_effects",
                        "Inspect explicit effect sets per symbol across files or a trout.toml project.",
                        false,
                    ),
                    tool_schema(
                        "trout_layout",
                        "Inspect struct byte layouts and Async FutureFrame sizes.",
                        false,
                    ),
                    tool_schema(
                        "trout_trust_audit",
                        "Audit every trusted extern, @unverified symbol, [trust] module, and transitive taint edge.",
                        false,
                    ),
                    tool_schema(
                        "trout_definition",
                        "Resolve cross-file definition location (file, line, column) and signature for a symbol in a Trout workspace.",
                        true,
                    ),
                ];
                let mut res = BTreeMap::new();
                res.insert("tools".into(), JsonVal::Array(tools));
                if let Some(req_id) = id {
                    write_mcp_message(writer, &rpc_result(req_id, JsonVal::Object(res)))?;
                }
            }
            "tools/call" => {
                let Some(req_id) = id else {
                    continue;
                };
                let params = json_obj_get(&msg, "params");
                let name = params
                    .and_then(|p| json_obj_get(p, "name"))
                    .and_then(json_str)
                    .unwrap_or("");
                let args = params.and_then(|p| json_obj_get(p, "arguments"));
                match dispatch_tool(name, args) {
                    Ok(payload) => {
                        let mut text_block = BTreeMap::new();
                        text_block.insert("type".into(), JsonVal::Str("text".into()));
                        text_block.insert("text".into(), JsonVal::Str(payload.to_pretty_string()));
                        let mut res = BTreeMap::new();
                        res.insert(
                            "content".into(),
                            JsonVal::Array(vec![JsonVal::Object(text_block)]),
                        );
                        res.insert("isError".into(), JsonVal::Bool(false));
                        write_mcp_message(writer, &rpc_result(req_id, JsonVal::Object(res)))?;
                    }
                    Err(e) => {
                        write_mcp_message(writer, &rpc_error(req_id, -32602, e))?;
                    }
                }
            }
            _ => {
                if let Some(req_id) = id {
                    write_mcp_message(
                        writer,
                        &rpc_error(req_id, -32601, format!("unknown MCP method `{method}`")),
                    )?;
                }
            }
        }
    }
    Ok(())
}

fn tool_schema(name: &str, description: &str, requires_symbol: bool) -> JsonVal {
    let mut files_prop = BTreeMap::new();
    files_prop.insert("type".into(), JsonVal::Str("array".into()));
    let mut item_ty = BTreeMap::new();
    item_ty.insert("type".into(), JsonVal::Str("string".into()));
    files_prop.insert("items".into(), JsonVal::Object(item_ty));

    let mut manifest_prop = BTreeMap::new();
    manifest_prop.insert("type".into(), JsonVal::Str("string".into()));

    let mut props = BTreeMap::new();
    props.insert("files".into(), JsonVal::Object(files_prop));
    props.insert("manifest".into(), JsonVal::Object(manifest_prop));
    if requires_symbol {
        let mut sym_prop = BTreeMap::new();
        sym_prop.insert("type".into(), JsonVal::Str("string".into()));
        props.insert("symbol".into(), JsonVal::Object(sym_prop));
    }

    let mut schema = BTreeMap::new();
    schema.insert("type".into(), JsonVal::Str("object".into()));
    schema.insert("properties".into(), JsonVal::Object(props));
    if requires_symbol {
        schema.insert(
            "required".into(),
            JsonVal::Array(vec![JsonVal::Str("symbol".into())]),
        );
    }

    let mut t = BTreeMap::new();
    t.insert("name".into(), JsonVal::Str(name.into()));
    t.insert("description".into(), JsonVal::Str(description.into()));
    t.insert("inputSchema".into(), JsonVal::Object(schema));
    JsonVal::Object(t)
}

fn load_db_from_args(args: Option<&JsonVal>) -> Result<TroutDb, String> {
    let mut db = TroutDb::new();
    if let Some(manifest_str) = args
        .and_then(|a| json_obj_get(a, "manifest"))
        .and_then(json_str)
    {
        let proj = resolve_project(Path::new(manifest_str))
            .map_err(|e| format!("failed resolving manifest `{manifest_str}`: {e}"))?;
        db.policy = proj.manifest.verifier_policy();
        db.trust_modules = proj.manifest.trust_modules;
        for (path, src, _) in proj.files {
            db.set_file(path.display().to_string(), src)?;
        }
        return Ok(db);
    }

    let Some(JsonVal::Array(file_vals)) = args.and_then(|a| json_obj_get(a, "files")) else {
        return Err("provide either `manifest` (trout.toml or directory) or `files` array".into());
    };
    for fv in file_vals {
        let p = json_str(fv).ok_or_else(|| "`files` elements must be path strings".to_string())?;
        let path = Path::new(p);
        if path.is_dir() || path.file_name().is_some_and(|n| n == "trout.toml") {
            let proj = resolve_project(path).map_err(|e| format!("failed resolving `{p}`: {e}"))?;
            db.policy = proj.manifest.verifier_policy();
            db.trust_modules = proj.manifest.trust_modules;
            for (fp, src, _) in proj.files {
                db.set_file(fp.display().to_string(), src)?;
            }
        } else {
            let src =
                std::fs::read_to_string(p).map_err(|e| format!("failed to read `{p}`: {e}"))?;
            db.set_file(p, src)?;
        }
    }
    Ok(db)
}

fn dispatch_tool(name: &str, args: Option<&JsonVal>) -> Result<JsonVal, String> {
    let db = load_db_from_args(args)?;

    let checked = db.check(CheckOptions {
        strict_verify: false,
    });
    match name {
        "trout_surface" => Ok(JsonVal::Array(
            checked
                .surface
                .iter()
                .map(|s| {
                    let mut o = BTreeMap::new();
                    o.insert("symbol".into(), JsonVal::Str(s.qualified_name.clone()));
                    o.insert(
                        "signature".into(),
                        JsonVal::Str(s.signature_summary.clone()),
                    );
                    o.insert(
                        "effects".into(),
                        JsonVal::Array(s.effects.iter().cloned().map(JsonVal::Str).collect()),
                    );
                    o.insert(
                        "pools".into(),
                        JsonVal::Array(s.pools.iter().cloned().map(JsonVal::Str).collect()),
                    );
                    JsonVal::Object(o)
                })
                .collect(),
        )),
        "trout_verify" => {
            let files = db.files();
            let reports = verify_workspace(&files, &db.trust_modules, &db.policy);
            Ok(JsonVal::Array(
                reports
                    .iter()
                    .map(|r| {
                        let mut o = BTreeMap::new();
                        o.insert("symbol".into(), JsonVal::Str(r.symbol.clone()));
                        o.insert("status".into(), JsonVal::Str(r.overall.tag().into()));
                        o.insert(
                            "spec_closure_hash".into(),
                            JsonVal::Str(r.spec_closure_hash.clone()),
                        );
                        JsonVal::Object(o)
                    })
                    .collect(),
            ))
        }
        "trout_effects" => {
            let mut o = BTreeMap::new();
            for (k, v) in checked.effect_map {
                o.insert(k, JsonVal::Array(v.into_iter().map(JsonVal::Str).collect()));
            }
            Ok(JsonVal::Object(o))
        }
        "trout_layout" => {
            let mut o = BTreeMap::new();
            for (k, v) in checked.struct_layouts {
                let mut m = BTreeMap::new();
                m.insert("size".into(), JsonVal::Int(v.size as i128));
                m.insert("align".into(), JsonVal::Int(v.align as i128));
                o.insert(k, JsonVal::Object(m));
            }
            for (k, v) in checked.async_frames {
                let mut m = BTreeMap::new();
                m.insert(
                    "future_frame_size".into(),
                    JsonVal::Int(v.total_size as i128),
                );
                o.insert(k, JsonVal::Object(m));
            }
            Ok(JsonVal::Object(o))
        }
        "trout_trust_audit" => Ok(JsonVal::Array(
            checked
                .trust_audit
                .into_iter()
                .map(|t| {
                    let mut o = BTreeMap::new();
                    o.insert("symbol".into(), JsonVal::Str(t.symbol));
                    o.insert("kind".into(), JsonVal::Str(t.kind));
                    o.insert("detail".into(), JsonVal::Str(t.detail));
                    JsonVal::Object(o)
                })
                .collect(),
        )),
        "trout_definition" => {
            let query = args
                .and_then(|a| json_obj_get(a, "symbol"))
                .and_then(json_str)
                .ok_or_else(|| "missing required `symbol` string argument".to_string())?;
            let mut matches = Vec::new();
            for (file_path, src, ast) in db.parsed_entries() {
                let map = SourceFileMap::new(file_path, src);
                for item in &ast.items {
                    let found: Vec<(String, &'static str, trout_syntax::Span)> = match &item.kind {
                        TopItemKind::Fn(d) if d.sig.name == query => {
                            vec![(d.sig.name.clone(), "fn", d.sig.span)]
                        }
                        TopItemKind::Struct(s) if s.name == query => {
                            vec![(s.name.clone(), "struct", item.span)]
                        }
                        TopItemKind::Enum(e) if e.name == query => {
                            vec![(e.name.clone(), "enum", item.span)]
                        }
                        TopItemKind::Impl(imp) => {
                            let pname = imp.path.display_str();
                            imp.members
                                .iter()
                                .filter_map(|m| {
                                    if let ImplMemberKind::Fn(d) = &m.kind {
                                        let qn = format!("{pname}::{}", d.sig.name);
                                        if d.sig.name == query || qn == query {
                                            return Some((qn, "method", d.sig.span));
                                        }
                                    }
                                    None
                                })
                                .collect()
                        }
                        _ => Vec::new(),
                    };
                    for (sym_name, kind, sp) in found {
                        let lc = map.line_col(sp.start);
                        let mut o = BTreeMap::new();
                        o.insert("symbol".into(), JsonVal::Str(sym_name));
                        o.insert("kind".into(), JsonVal::Str(kind.into()));
                        o.insert("file".into(), JsonVal::Str(file_path.to_string()));
                        o.insert("line".into(), JsonVal::Int(lc.line as i128));
                        o.insert("column".into(), JsonVal::Int(lc.col as i128));
                        matches.push(JsonVal::Object(o));
                    }
                }
            }
            Ok(JsonVal::Array(matches))
        }
        other => Err(format!("unknown trout MCP tool `{other}`")),
    }
}
