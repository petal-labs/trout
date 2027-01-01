//! Documentation generator (`trout doc [--format html|markdown] [-o DIR]`).
//!
//! Extracts public APIs, leading doc comments, `spec` & inline contracts (`req`/`ens`/`inv`/`dec`),
//! `@stack` pool parameters, explicit effect sets (`! ...`), and verified proof badges into
//! self-contained Markdown or HTML documentation.

use crate::{load_db_with_options, verify_with_cache};
use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use trout_check::ResolveOptions;
use trout_core::JsonVal;
use trout_kernel::ProofStatus;
use trout_syntax::ast::*;
use trout_verify::VerificationReport;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DocFormat {
    Markdown,
    Html,
}

impl DocFormat {
    fn as_str(self) -> &'static str {
        match self {
            Self::Markdown => "markdown",
            Self::Html => "html",
        }
    }

    fn ext(self) -> &'static str {
        match self {
            Self::Markdown => "md",
            Self::Html => "html",
        }
    }
}

#[derive(Debug, Clone)]
struct DocItem {
    kind: &'static str,
    name: String,
    qualified_name: String,
    signature: String,
    docs: Vec<String>,
    pools: Vec<String>,
    effects: Vec<String>,
    contracts: Vec<String>,
    fields_or_variants: Vec<String>,
    proof_status: String,
    obligation_count: Option<usize>,
    runtime_checked: usize,
    has_obligations: Option<bool>,
    proof_detail: Option<String>,
    spec_closure_hash: Option<String>,
}

#[derive(Debug, Clone)]
struct DocModule {
    module_name: String,
    slug: String,
    file_path: String,
    items: Vec<DocItem>,
}

pub(crate) fn cmd_doc(args: &[String]) -> ExitCode {
    let mut format = DocFormat::Markdown;
    let mut out_dir: Option<PathBuf> = None;
    let mut json = false;
    let mut skip_verify = false;
    let mut include_private = false;
    let mut resolve_opts = ResolveOptions::default();
    let mut paths: Vec<String> = Vec::new();

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--format" => {
                i += 1;
                match args.get(i).map(String::as_str) {
                    Some("markdown" | "md") => format = DocFormat::Markdown,
                    Some("html") => format = DocFormat::Html,
                    other => {
                        eprintln!(
                            "error: `--format` expects `markdown` or `html`, got {:?}",
                            other.unwrap_or("")
                        );
                        return ExitCode::FAILURE;
                    }
                }
            }
            "-o" | "--out" | "--output" => {
                i += 1;
                let Some(d) = args.get(i) else {
                    eprintln!("error: `-o` requires an output directory path");
                    return ExitCode::FAILURE;
                };
                out_dir = Some(PathBuf::from(d));
            }
            "--json" => json = true,
            "--no-verify" => skip_verify = true,
            "--include-private" => include_private = true,
            "--offline" => resolve_opts.offline = true,
            "--locked" => resolve_opts.locked = true,
            "--package" | "-p" => {
                i += 1;
                let Some(p) = args.get(i) else {
                    eprintln!("error: `--package` requires a workspace member name");
                    return ExitCode::FAILURE;
                };
                resolve_opts.target_package = Some(p.clone());
            }
            "--manifest" => {
                i += 1;
                let Some(m) = args.get(i) else {
                    eprintln!("error: `--manifest` requires a path to `trout.toml`");
                    return ExitCode::FAILURE;
                };
                paths.push(m.clone());
            }
            other => paths.push(other.to_string()),
        }
        i += 1;
    }

    if paths.is_empty() {
        let default_manifest = Path::new("trout.toml");
        if default_manifest.is_file() {
            paths.push("trout.toml".to_string());
        } else {
            eprintln!(
                "usage: trout doc [--format html|markdown] [-o DIR] [--json] [--manifest trout.toml | <files...>]"
            );
            return ExitCode::FAILURE;
        }
    }

    let mut db = match load_db_with_options(&paths, &resolve_opts) {
        Ok(db) => db,
        Err(e) => {
            eprintln!("error: {e}");
            return ExitCode::FAILURE;
        }
    };

    if let Some(error) = db
        .check(trout_check::CheckOptions::default())
        .diagnostics
        .iter()
        .find(|d| d.code == "E0150")
    {
        eprintln!("error: {}", error.message);
        return ExitCode::FAILURE;
    }

    let reports: Vec<VerificationReport> = if skip_verify {
        Vec::new()
    } else {
        verify_with_cache(&db.files(), &mut db)
    };
    let report_map: BTreeMap<String, &VerificationReport> =
        reports.iter().map(|r| (r.symbol.clone(), r)).collect();

    // Index spec signatures so `impl` items inherit spec contracts & docs if present
    let mut spec_contracts: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for (_, src, ast) in db.parsed_entries() {
        for item in &ast.items {
            if let TopItemKind::Spec(sp) = &item.kind {
                let prefix = sp.path.display_str();
                for m in &sp.members {
                    if let SpecMemberKind::FnSig(sig) = &m.kind {
                        let qn = format!("{prefix}::{}", sig.name);
                        let cs = extract_contracts(&sig.contracts, src);
                        spec_contracts.insert(qn, cs);
                    }
                }
            }
        }
    }

    let mut modules: Vec<DocModule> = Vec::new();
    let entries = db.root_entries();
    let iter_entries: Vec<(String, String, SourceFile)> = if entries.is_empty() {
        db.parsed_entries()
            .into_iter()
            .map(|(p, s, a)| (p.to_string(), s.to_string(), a.clone()))
            .collect()
    } else {
        entries
            .into_iter()
            .map(|(p, s, a)| (p.to_string(), s.to_string(), a.clone()))
            .collect()
    };

    for (path_str, src, ast) in &iter_entries {
        let mod_name = derive_module_name(path_str, ast);
        let slug = slugify(&mod_name);
        let items = extract_module_items(
            &mod_name,
            src,
            ast,
            include_private,
            &report_map,
            &spec_contracts,
        );
        modules.push(DocModule {
            module_name: mod_name,
            slug,
            file_path: path_str.clone(),
            items,
        });
    }
    modules.sort_by(|a, b| a.module_name.cmp(&b.module_name));

    let mut written_files: Vec<String> = Vec::new();
    if let Some(dir) = &out_dir {
        if let Err(e) = fs::create_dir_all(dir) {
            eprintln!("error creating doc directory `{}`: {e}", dir.display());
            return ExitCode::FAILURE;
        }
        let index_path = dir.join(format!("index.{}", format.ext()));
        let index_body = match format {
            DocFormat::Markdown => render_markdown_index(&modules),
            DocFormat::Html => render_html_index(&modules),
        };
        if let Err(e) = fs::write(&index_path, index_body) {
            eprintln!("error writing `{}`: {e}", index_path.display());
            return ExitCode::FAILURE;
        }
        written_files.push(index_path.display().to_string());

        for m in &modules {
            let file_path = dir.join(format!("{}.{}", m.slug, format.ext()));
            let body = match format {
                DocFormat::Markdown => render_markdown_module(m),
                DocFormat::Html => render_html_module(m, &modules),
            };
            if let Err(e) = fs::write(&file_path, body) {
                eprintln!("error writing `{}`: {e}", file_path.display());
                return ExitCode::FAILURE;
            }
            written_files.push(file_path.display().to_string());
        }
    }

    if json {
        let mut root = BTreeMap::new();
        root.insert("format".into(), JsonVal::Str(format.as_str().into()));
        if let Some(dir) = &out_dir {
            root.insert("output_dir".into(), JsonVal::Str(dir.display().to_string()));
        }
        root.insert(
            "written_files".into(),
            JsonVal::Array(written_files.into_iter().map(JsonVal::Str).collect()),
        );
        root.insert(
            "modules".into(),
            JsonVal::Array(modules.iter().map(module_to_json).collect()),
        );
        println!("{}", JsonVal::Object(root).to_pretty_string());
    } else if let Some(dir) = &out_dir {
        let total_items: usize = modules.iter().map(|m| m.items.len()).sum();
        println!(
            "generated {} documentation for {} module(s) ({total_items} public item(s)) in {}",
            format.as_str(),
            modules.len(),
            dir.display()
        );
    } else {
        let combined = match format {
            DocFormat::Markdown => render_markdown_combined(&modules),
            DocFormat::Html => render_html_combined(&modules),
        };
        print!("{combined}");
    }

    ExitCode::SUCCESS
}

fn derive_module_name(path_str: &str, ast: &SourceFile) -> String {
    if let Some(std_mod) = &ast.std_module {
        return std_mod.clone();
    }
    let p = Path::new(path_str);
    let stem = p
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("module")
        .to_string();
    if let Some(pkg) = &ast.package_id {
        if stem == "main" || stem == "lib" {
            return pkg.clone();
        }
        return format!("{pkg}::{stem}");
    }
    stem
}

fn slugify(name: &str) -> String {
    name.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() {
                c.to_ascii_lowercase()
            } else {
                '_'
            }
        })
        .collect()
}

fn clean_doc_comments(comments: &[String]) -> Vec<String> {
    comments
        .iter()
        .map(|c| {
            let trimmed = c.trim();
            let stripped = trimmed
                .strip_prefix("///")
                .or_else(|| trimmed.strip_prefix("//"))
                .unwrap_or(trimmed);
            stripped.trim().to_string()
        })
        .filter(|s| !s.is_empty())
        .collect()
}

fn extract_contracts(clauses: &[ContractClause], src: &str) -> Vec<String> {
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

fn extract_pools(sig: &FnSig) -> Vec<String> {
    sig.params
        .iter()
        .filter_map(|p| match p {
            Param::Named {
                mode,
                name,
                ty: ParamType::StackPool,
                ..
            } => {
                let m = match mode {
                    ParamMode::In => "",
                    ParamMode::Mut => "mut ",
                    ParamMode::Move => "move ",
                };
                Some(format!("{m}{name}: @stack"))
            }
            _ => None,
        })
        .collect()
}

fn extract_effects(sig: &FnSig) -> Vec<String> {
    sig.effects
        .iter()
        .map(|e| match &e.arg {
            Some(a) => format!("{}({a})", e.name),
            None => e.name.clone(),
        })
        .collect()
}

fn demangle_std_name(raw: &str, current_mod: Option<&str>) -> String {
    if let Some(m) = current_mod {
        let same_prefix = format!("{}__", m.replace("::", "__"));
        if let Some(rest) = raw.strip_prefix(&same_prefix) {
            return rest.to_string();
        }
    }
    if let Some(rest) = raw.strip_prefix("std__")
        && let Some((mod_seg, item)) = rest.split_once("__")
    {
        return format!("{mod_seg}::{item}");
    }
    raw.to_string()
}

fn format_sig(
    sig: &FnSig,
    visibility: Visibility,
    is_ghost: bool,
    std_mod: Option<&str>,
) -> String {
    let mut out = String::new();
    out.push_str(visibility.prefix());
    if is_ghost {
        out.push_str("ghost ");
    }
    out.push_str("fn ");
    out.push_str(&sig.name);
    if !sig.generics.is_empty() {
        let gs: Vec<String> = sig
            .generics
            .iter()
            .map(|g| {
                let mut s = String::new();
                if g.is_effect {
                    s.push('!');
                }
                s.push_str(&g.name);
                if !g.bounds.is_empty() {
                    let bs: Vec<String> = g.bounds.iter().map(|b| b.display_str()).collect();
                    s.push_str(": ");
                    s.push_str(&bs.join(" + "));
                }
                s
            })
            .collect();
        let _ = write!(out, "[{}]", gs.join(", "));
    }
    let ps: Vec<String> = sig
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
                let t = match ty {
                    ParamType::StackPool => "@stack".into(),
                    ParamType::Type(t) => format_type(t, std_mod),
                };
                format!("{m}{name}: {t}")
            }
        })
        .collect();
    let _ = write!(out, "({})", ps.join(", "));
    if let Some(rt) = &sig.ret_type {
        let _ = write!(out, " -> {}", format_type(rt, std_mod));
    }
    let effs = extract_effects(sig);
    if !effs.is_empty() {
        let _ = write!(out, " ! {}", effs.join(", "));
    }
    out
}

fn format_type(ty: &TypeExpr, std_mod: Option<&str>) -> String {
    match &ty.kind {
        TypeKind::Named {
            path,
            args,
            member,
            region,
        } => {
            let mut s = demangle_std_name(&path.display_str(), std_mod);
            if !args.is_empty() {
                let a: Vec<String> = args
                    .iter()
                    .map(|ta| match ta {
                        TypeArg::Type(t) => format_type(t, std_mod),
                        TypeArg::Effect(e) => format!("!{}", e.name),
                    })
                    .collect();
                let _ = write!(s, "[{}]", a.join(", "));
            }
            if let Some(m) = member {
                let _ = write!(s, ".{m}");
            }
            if let Some(r) = region {
                let _ = write!(s, " @{r}");
            }
            s
        }
        TypeKind::Tuple(ts) => {
            let inner: Vec<String> = ts.iter().map(|t| format_type(t, std_mod)).collect();
            format!("({})", inner.join(", "))
        }
        TypeKind::Dyn(p) => format!("dyn {}", demangle_std_name(&p.display_str(), std_mod)),
        TypeKind::Array { elem, .. } => format!("[{}; _]", format_type(elem, std_mod)),
        TypeKind::Fn {
            params,
            ret,
            effects,
        } => {
            let ps: Vec<String> = params.iter().map(|t| format_type(t, std_mod)).collect();
            let mut s = format!("fn({})", ps.join(", "));
            if let Some(r) = ret {
                let _ = write!(s, " -> {}", format_type(r, std_mod));
            }
            if !effects.is_empty() {
                let es: Vec<String> = effects.iter().map(|e| e.name.clone()).collect();
                let _ = write!(s, " ! {}", es.join(", "));
            }
            s
        }
    }
}

struct ProofFields {
    status: String,
    obligation_count: Option<usize>,
    runtime_checked: usize,
    has_obligations: Option<bool>,
    detail: Option<String>,
    spec_closure_hash: Option<String>,
}

fn proof_fields_for(
    symbol: &str,
    bare: &str,
    attrs: &[Attr],
    report_map: &BTreeMap<String, &VerificationReport>,
) -> ProofFields {
    if attrs.iter().any(|a| a.name == "unverified") {
        return ProofFields {
            status: "unverified".into(),
            obligation_count: None,
            runtime_checked: 0,
            has_obligations: None,
            detail: Some("Marked @unverified".into()),
            spec_closure_hash: None,
        };
    }
    if attrs
        .iter()
        .any(|a| a.name == "test" || a.name == "sim_test")
    {
        return ProofFields {
            status: "test".into(),
            obligation_count: None,
            runtime_checked: 0,
            has_obligations: None,
            detail: None,
            spec_closure_hash: None,
        };
    }
    if let Some(rep) = report_map.get(symbol).or_else(|| report_map.get(bare)) {
        let count = rep.total_obligations();
        let has_obs = rep.has_obligations();
        let detail = match &rep.overall {
            ProofStatus::Proven { .. } if !has_obs => Some("0 obligations (no contracts)".into()),
            ProofStatus::Proven { cert } => {
                let noun = if count == 1 {
                    "obligation"
                } else {
                    "obligations"
                };
                let rc = match rep.runtime_checked_obligations() {
                    0 => String::new(),
                    k => format!(", {k} runtime-checked"),
                };
                Some(match cert {
                    Some(c) => format!("{count} {noun}{rc}, {} ({})", c.tier.as_str(), c.hash),
                    None => format!("{count} {noun}{rc}"),
                })
            }
            ProofStatus::Refuted { .. } => rep
                .obligations
                .iter()
                .find(|o| !o.status.is_proven())
                .map(|o| format!("[{}] {}", o.code, o.message)),
            ProofStatus::Unknown { reason, detail } => {
                Some(format!("{}: {detail}", reason.as_str()))
            }
        };
        return ProofFields {
            status: rep.overall.tag().to_string(),
            obligation_count: Some(count),
            runtime_checked: rep.runtime_checked_obligations(),
            has_obligations: Some(has_obs),
            detail,
            spec_closure_hash: Some(rep.spec_closure_hash.clone()),
        };
    }
    ProofFields {
        status: "unchecked".into(),
        obligation_count: None,
        runtime_checked: 0,
        has_obligations: None,
        detail: None,
        spec_closure_hash: None,
    }
}

fn module_has_any_pub(ast: &SourceFile) -> bool {
    ast.items.iter().any(|item| {
        if item.visibility.is_public() {
            return true;
        }
        match &item.kind {
            TopItemKind::Impl(imp) => imp.members.iter().any(|m| m.visibility.is_public()),
            TopItemKind::Spec(_) => false,
            _ => false,
        }
    })
}

fn extract_module_items(
    mod_name: &str,
    src: &str,
    ast: &SourceFile,
    include_private: bool,
    report_map: &BTreeMap<String, &VerificationReport>,
    spec_contracts: &BTreeMap<String, Vec<String>>,
) -> Vec<DocItem> {
    let mut items = Vec::new();
    let is_std = ast.std_module.is_some();
    let std_mod = ast.std_module.as_deref();
    // If a module declares explicit `pub` items (e.g. `std/*.tr` or library modules),
    // document public items only unless `--include-private` is passed; otherwise (app
    // modules with no `pub` markers), document all non-test module items.
    let show_all = include_private || (!is_std && !module_has_any_pub(ast));

    for top in &ast.items {
        if top
            .attrs
            .iter()
            .any(|a| a.name == "test" || a.name == "sim_test")
        {
            continue;
        }
        let docs = clean_doc_comments(&top.comments);
        match &top.kind {
            TopItemKind::Fn(decl) if top.visibility.is_public() || show_all => {
                let raw_name = decl.sig.name.clone();
                let display_name = demangle_std_name(&raw_name, std_mod);
                let qn = if is_std {
                    format!("{mod_name}::{display_name}")
                } else {
                    display_name.clone()
                };
                let pf = proof_fields_for(&raw_name, &display_name, &top.attrs, report_map);
                let mut sig_for_fmt = decl.sig.clone();
                sig_for_fmt.name = display_name.clone();
                items.push(DocItem {
                    kind: "fn",
                    name: display_name,
                    qualified_name: qn,
                    signature: format_sig(&sig_for_fmt, top.visibility, false, std_mod),
                    docs,
                    pools: extract_pools(&decl.sig),
                    effects: extract_effects(&decl.sig),
                    contracts: extract_contracts(&decl.sig.contracts, src),
                    fields_or_variants: Vec::new(),
                    proof_status: pf.status,
                    obligation_count: pf.obligation_count,
                    runtime_checked: pf.runtime_checked,
                    has_obligations: pf.has_obligations,
                    proof_detail: pf.detail,
                    spec_closure_hash: pf.spec_closure_hash,
                });
            }
            TopItemKind::GhostFn(decl) if top.visibility.is_public() || show_all => {
                let display_name = demangle_std_name(&decl.sig.name, std_mod);
                let mut sig_for_fmt = decl.sig.clone();
                sig_for_fmt.name = display_name.clone();
                items.push(DocItem {
                    kind: "ghost_fn",
                    name: display_name.clone(),
                    qualified_name: format!("{mod_name}::{display_name}"),
                    signature: format_sig(&sig_for_fmt, top.visibility, true, std_mod),
                    docs,
                    pools: extract_pools(&decl.sig),
                    effects: Vec::new(),
                    contracts: extract_contracts(&decl.sig.contracts, src),
                    fields_or_variants: Vec::new(),
                    proof_status: "ghost".into(),
                    obligation_count: None,
                    runtime_checked: 0,
                    has_obligations: None,
                    proof_detail: Some(
                        "Specification-only mathematical helper (erased at codegen)".into(),
                    ),
                    spec_closure_hash: None,
                });
            }
            TopItemKind::Struct(st) if top.visibility.is_public() || show_all => {
                let display_name = demangle_std_name(&st.name, std_mod);
                let vis = top.visibility.prefix();
                let mut sig = format!("{vis}struct {display_name}");
                if !st.generics.is_empty() {
                    let gs: Vec<&str> = st.generics.iter().map(|g| g.name.as_str()).collect();
                    let _ = write!(sig, "[{}]", gs.join(", "));
                }
                if let Some(r) = &st.region {
                    let _ = write!(sig, " @{r}");
                }
                let fields: Vec<String> = st
                    .fields
                    .iter()
                    .map(|f| {
                        let fvis = f.visibility.prefix();
                        format!("{fvis}{}: {}", f.name, format_type(&f.ty, std_mod))
                    })
                    .collect();
                items.push(DocItem {
                    kind: "struct",
                    name: display_name.clone(),
                    qualified_name: if is_std {
                        format!("{mod_name}::{display_name}")
                    } else {
                        display_name
                    },
                    signature: sig,
                    docs,
                    pools: st.region.iter().map(|r| format!("@{r}")).collect(),
                    effects: Vec::new(),
                    contracts: extract_contracts(&st.invariants, src),
                    fields_or_variants: fields,
                    proof_status: "type".into(),
                    obligation_count: None,
                    runtime_checked: 0,
                    has_obligations: None,
                    proof_detail: None,
                    spec_closure_hash: None,
                });
            }
            TopItemKind::Enum(en) if top.visibility.is_public() || show_all => {
                let display_name = demangle_std_name(&en.name, std_mod);
                let vis = top.visibility.prefix();
                let mut sig = format!("{vis}enum {display_name}");
                if !en.generics.is_empty() {
                    let gs: Vec<&str> = en.generics.iter().map(|g| g.name.as_str()).collect();
                    let _ = write!(sig, "[{}]", gs.join(", "));
                }
                if let Some(r) = &en.region {
                    let _ = write!(sig, " @{r}");
                }
                let variants: Vec<String> = en
                    .variants
                    .iter()
                    .map(|v| {
                        let vname = demangle_std_name(&v.name, std_mod);
                        if v.fields.is_empty() {
                            vname
                        } else {
                            let fs: Vec<String> =
                                v.fields.iter().map(|t| format_type(t, std_mod)).collect();
                            format!("{vname}({})", fs.join(", "))
                        }
                    })
                    .collect();
                items.push(DocItem {
                    kind: "enum",
                    name: display_name.clone(),
                    qualified_name: if is_std {
                        format!("{mod_name}::{display_name}")
                    } else {
                        display_name
                    },
                    signature: sig,
                    docs,
                    pools: en.region.iter().map(|r| format!("@{r}")).collect(),
                    effects: Vec::new(),
                    contracts: Vec::new(),
                    fields_or_variants: variants,
                    proof_status: "type".into(),
                    obligation_count: None,
                    runtime_checked: 0,
                    has_obligations: None,
                    proof_detail: None,
                    spec_closure_hash: None,
                });
            }
            TopItemKind::TypeAlias(ta) if top.visibility.is_public() || show_all => {
                let display_name = demangle_std_name(&ta.name, std_mod);
                let vis = top.visibility.prefix();
                let target = ta
                    .target
                    .as_ref()
                    .map(|t| format!(" = {}", format_type(t, std_mod)))
                    .unwrap_or_default();
                items.push(DocItem {
                    kind: "type",
                    name: display_name.clone(),
                    qualified_name: display_name.clone(),
                    signature: format!("{vis}type {display_name}{target}"),
                    docs,
                    pools: Vec::new(),
                    effects: Vec::new(),
                    contracts: Vec::new(),
                    fields_or_variants: Vec::new(),
                    proof_status: "type".into(),
                    obligation_count: None,
                    runtime_checked: 0,
                    has_obligations: None,
                    proof_detail: None,
                    spec_closure_hash: None,
                });
            }
            TopItemKind::Const(c) if top.visibility.is_public() || show_all => {
                let display_name = demangle_std_name(&c.name, std_mod);
                let vis = top.visibility.prefix();
                items.push(DocItem {
                    kind: "const",
                    name: display_name.clone(),
                    qualified_name: display_name.clone(),
                    signature: format!(
                        "{vis}const {display_name}: {}",
                        format_type(&c.ty, std_mod)
                    ),
                    docs,
                    pools: Vec::new(),
                    effects: Vec::new(),
                    contracts: Vec::new(),
                    fields_or_variants: Vec::new(),
                    proof_status: "const".into(),
                    obligation_count: None,
                    runtime_checked: 0,
                    has_obligations: None,
                    proof_detail: None,
                    spec_closure_hash: None,
                });
            }
            TopItemKind::Spec(sp) if top.visibility.is_public() || show_all => {
                let prefix = sp.path.display_str();
                items.push(DocItem {
                    kind: "spec",
                    name: prefix.clone(),
                    qualified_name: prefix.clone(),
                    signature: format!("spec {prefix}"),
                    docs,
                    pools: Vec::new(),
                    effects: Vec::new(),
                    contracts: Vec::new(),
                    fields_or_variants: Vec::new(),
                    proof_status: "spec".into(),
                    obligation_count: None,
                    runtime_checked: 0,
                    has_obligations: None,
                    proof_detail: None,
                    spec_closure_hash: None,
                });
                for m in &sp.members {
                    if !m.visibility.is_public() && !show_all {
                        continue;
                    }
                    let mdocs = clean_doc_comments(&m.comments);
                    match &m.kind {
                        SpecMemberKind::FnSig(sig) => {
                            let qn = format!("{prefix}::{}", sig.name);
                            let pf = if report_map.contains_key(&qn) {
                                proof_fields_for(&qn, &sig.name, &m.attrs, report_map)
                            } else {
                                ProofFields {
                                    status: "spec".into(),
                                    obligation_count: None,
                                    runtime_checked: 0,
                                    has_obligations: None,
                                    detail: None,
                                    spec_closure_hash: None,
                                }
                            };
                            items.push(DocItem {
                                kind: "spec_fn",
                                name: sig.name.clone(),
                                qualified_name: qn,
                                signature: format_sig(sig, m.visibility, false, std_mod),
                                docs: mdocs,
                                pools: extract_pools(sig),
                                effects: extract_effects(sig),
                                contracts: extract_contracts(&sig.contracts, src),
                                fields_or_variants: Vec::new(),
                                proof_status: pf.status,
                                obligation_count: pf.obligation_count,
                                runtime_checked: pf.runtime_checked,
                                has_obligations: pf.has_obligations,
                                proof_detail: pf.detail,
                                spec_closure_hash: pf.spec_closure_hash,
                            });
                        }
                        SpecMemberKind::GhostFn(g) => {
                            items.push(DocItem {
                                kind: "ghost_fn",
                                name: g.sig.name.clone(),
                                qualified_name: format!("{prefix}::{}", g.sig.name),
                                signature: format_sig(&g.sig, m.visibility, true, std_mod),
                                docs: mdocs,
                                pools: Vec::new(),
                                effects: Vec::new(),
                                contracts: extract_contracts(&g.sig.contracts, src),
                                fields_or_variants: Vec::new(),
                                proof_status: "ghost".into(),
                                obligation_count: None,
                                runtime_checked: 0,
                                has_obligations: None,
                                proof_detail: None,
                                spec_closure_hash: None,
                            });
                        }
                        _ => {}
                    }
                }
            }
            TopItemKind::Impl(imp) => {
                let prefix = imp.path.display_str();
                let display_owner = match std_mod {
                    Some(module) => {
                        format!("{module}::{}", demangle_std_name(&prefix, Some(module)))
                    }
                    None => prefix.clone(),
                };
                for m in &imp.members {
                    if !m.visibility.is_public() && !show_all {
                        continue;
                    }
                    if let ImplMemberKind::Fn(decl) = &m.kind {
                        let qn = trout_check::callable_keys::member_symbol(imp, &decl.sig.name);
                        let mut combined_attrs = top.attrs.clone();
                        combined_attrs.extend(m.attrs.clone());
                        let pf = proof_fields_for(&qn, &decl.sig.name, &combined_attrs, report_map);
                        let mut contracts = extract_contracts(&decl.sig.contracts, src);
                        if contracts.is_empty()
                            && let Some(sc) = spec_contracts.get(&qn)
                        {
                            contracts = sc.clone();
                        }
                        items.push(DocItem {
                            kind: "method",
                            name: decl.sig.name.clone(),
                            qualified_name: format!("{display_owner}::{}", decl.sig.name),
                            signature: format_sig(&decl.sig, m.visibility, false, std_mod),
                            docs: clean_doc_comments(&m.comments),
                            pools: extract_pools(&decl.sig),
                            effects: extract_effects(&decl.sig),
                            contracts,
                            fields_or_variants: Vec::new(),
                            proof_status: pf.status,
                            obligation_count: pf.obligation_count,
                            runtime_checked: pf.runtime_checked,
                            has_obligations: pf.has_obligations,
                            proof_detail: pf.detail,
                            spec_closure_hash: pf.spec_closure_hash,
                        });
                    }
                }
            }
            TopItemKind::ExternBlock(eb) => {
                for sig in &eb.fns {
                    let visibility = eb
                        .visibility
                        .get(&sig.span.start)
                        .copied()
                        .unwrap_or(top.visibility);
                    if !show_all && !visibility.is_public() {
                        continue;
                    }
                    items.push(DocItem {
                        kind: "extern_fn",
                        name: sig.name.clone(),
                        qualified_name: sig.name.clone(),
                        signature: format!(
                            "trusted extern \"{}\" {}",
                            eb.abi,
                            format_sig(sig, visibility, false, std_mod)
                        ),
                        docs: docs.clone(),
                        pools: extract_pools(sig),
                        effects: extract_effects(sig),
                        contracts: extract_contracts(&sig.contracts, src),
                        fields_or_variants: Vec::new(),
                        proof_status: "trusted_ffi".into(),
                        obligation_count: None,
                        runtime_checked: 0,
                        has_obligations: None,
                        proof_detail: Some(format!("Quarantined C ABI ({})", eb.abi)),
                        spec_closure_hash: None,
                    });
                }
            }
            _ => {}
        }
    }

    items
}

fn module_to_json(m: &DocModule) -> JsonVal {
    let mut o = BTreeMap::new();
    o.insert("module".into(), JsonVal::Str(m.module_name.clone()));
    o.insert("slug".into(), JsonVal::Str(m.slug.clone()));
    o.insert("file".into(), JsonVal::Str(m.file_path.clone()));
    o.insert(
        "items".into(),
        JsonVal::Array(
            m.items
                .iter()
                .map(|it| {
                    let mut io = BTreeMap::new();
                    io.insert("kind".into(), JsonVal::Str(it.kind.into()));
                    io.insert("name".into(), JsonVal::Str(it.name.clone()));
                    io.insert(
                        "qualified_name".into(),
                        JsonVal::Str(it.qualified_name.clone()),
                    );
                    io.insert("signature".into(), JsonVal::Str(it.signature.clone()));
                    io.insert(
                        "docs".into(),
                        JsonVal::Array(it.docs.iter().cloned().map(JsonVal::Str).collect()),
                    );
                    io.insert(
                        "pools".into(),
                        JsonVal::Array(it.pools.iter().cloned().map(JsonVal::Str).collect()),
                    );
                    io.insert(
                        "effects".into(),
                        JsonVal::Array(it.effects.iter().cloned().map(JsonVal::Str).collect()),
                    );
                    io.insert(
                        "contracts".into(),
                        JsonVal::Array(it.contracts.iter().cloned().map(JsonVal::Str).collect()),
                    );
                    io.insert("proof_status".into(), JsonVal::Str(it.proof_status.clone()));
                    if let Some(cnt) = it.obligation_count {
                        io.insert("obligation_count".into(), JsonVal::Int(cnt as i128));
                    }
                    if it.runtime_checked > 0 {
                        io.insert(
                            "runtime_checked_count".into(),
                            JsonVal::Int(it.runtime_checked as i128),
                        );
                    }
                    if let Some(has_obs) = it.has_obligations {
                        io.insert("has_obligations".into(), JsonVal::Bool(has_obs));
                    }
                    if let Some(h) = &it.spec_closure_hash {
                        io.insert("spec_closure_hash".into(), JsonVal::Str(h.clone()));
                    }
                    JsonVal::Object(io)
                })
                .collect(),
        ),
    );
    JsonVal::Object(o)
}

/// `, K runtime-checked` when K > 0, so a badge never counts a runtime-checked bound as proved.
fn runtime_checked_suffix(k: usize) -> String {
    if k == 0 {
        String::new()
    } else {
        format!(", {k} runtime-checked")
    }
}

fn md_badge(status: &str, obligation_count: Option<usize>, runtime_checked: usize) -> String {
    match (status, obligation_count) {
        ("proven", Some(0)) => "`○ 0 obligations`".into(),
        ("proven", Some(n)) => format!(
            "`✓ proven ({n}{})`",
            runtime_checked_suffix(runtime_checked)
        ),
        ("proven", None) => "`✓ proven`".into(),
        ("refuted", _) => "`✗ refuted`".into(),
        ("unknown", _) => "`? unknown`".into(),
        ("unverified", _) => "`@unverified`".into(),
        ("trusted_ffi", _) => "`trusted extern`".into(),
        ("ghost", _) => "`ghost`".into(),
        ("spec", _) => "`spec`".into(),
        _ => String::new(),
    }
}

fn render_markdown_index(modules: &[DocModule]) -> String {
    let mut out = String::from("# Trout API Documentation\n\n");
    out.push_str("| Module | Public Items | Proven Functions |\n| :--- | ---: | ---: |\n");
    for m in modules {
        let proven_cnt = m
            .items
            .iter()
            .filter(|i| i.proof_status == "proven" && i.has_obligations == Some(true))
            .count();
        let _ = writeln!(
            out,
            "| [`{}`]({}.md) | {} | {} |",
            m.module_name,
            m.slug,
            m.items.len(),
            proven_cnt
        );
    }
    out
}

fn render_markdown_module(m: &DocModule) -> String {
    let mut out = String::new();
    let _ = writeln!(out, "# Module `{}`\n", m.module_name);
    let _ = writeln!(out, "_Source: `{}`_\n", m.file_path);

    if m.items.is_empty() {
        out.push_str("_No public items._\n");
        return out;
    }

    for it in &m.items {
        let badge = md_badge(&it.proof_status, it.obligation_count, it.runtime_checked);
        if badge.is_empty() {
            let _ = writeln!(out, "## `{}` ({})\n", it.qualified_name, it.kind);
        } else {
            let _ = writeln!(out, "## `{}` — {badge}\n", it.qualified_name);
        }
        let _ = writeln!(out, "```trout\n{}\n```\n", it.signature);
        for line in &it.docs {
            let _ = writeln!(out, "{line}");
        }
        if !it.docs.is_empty() {
            out.push('\n');
        }
        if !it.pools.is_empty() {
            let _ = writeln!(out, "- **Pools / Regions:** `{}`", it.pools.join("`, `"));
        }
        if !it.effects.is_empty() {
            let _ = writeln!(out, "- **Effects:** `! {}`", it.effects.join(", "));
        }
        if !it.contracts.is_empty() {
            out.push_str("- **Contracts:**\n");
            for c in &it.contracts {
                let _ = writeln!(out, "  - `{c}`");
            }
        }
        if !it.fields_or_variants.is_empty() {
            let heading = if it.kind == "enum" {
                "Variants"
            } else {
                "Fields"
            };
            let _ = writeln!(out, "- **{heading}:**");
            for fv in &it.fields_or_variants {
                let _ = writeln!(out, "  - `{fv}`");
            }
        }
        if let Some(detail) = &it.proof_detail {
            let _ = writeln!(out, "- **Verification:** `{detail}`");
        }
        if let Some(hash) = &it.spec_closure_hash {
            let _ = writeln!(out, "- **Spec Closure:** `{hash}`");
        }
        out.push('\n');
    }

    out
}

fn render_markdown_combined(modules: &[DocModule]) -> String {
    let mut out = render_markdown_index(modules);
    out.push('\n');
    for m in modules {
        out.push_str("---\n\n");
        out.push_str(&render_markdown_module(m));
    }
    out
}

fn html_escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

const DOC_HTML_CSS: &str = r#"
:root { color-scheme: light dark; --bg: #ffffff; --fg: #18181b; --muted: #52525b; --card: #f4f4f5; --border: #e4e4e7; --accent: #2563eb; --ok: #15803d; --err: #b91c1c; --warn: #b45309; }
@media (prefers-color-scheme: dark) { :root { --bg: #09090b; --fg: #f4f4f5; --muted: #a1a1aa; --card: #18181b; --border: #27272a; --accent: #60a5fa; --ok: #4ade80; --err: #f87171; --warn: #fbbf24; } }
body { font-family: system-ui, -apple-system, sans-serif; background: var(--bg); color: var(--fg); margin: 0; display: grid; grid-template-columns: 240px 1fr; min-height: 100vh; }
nav { border-right: 1px solid var(--border); padding: 1.5rem 1rem; background: var(--card); }
nav h2 { font-size: 0.9rem; text-transform: uppercase; letter-spacing: 0.06em; color: var(--muted); margin-top: 0; }
nav ul { list-style: none; padding: 0; margin: 0; }
nav li { margin: 0.35rem 0; }
nav a { color: var(--accent); text-decoration: none; font-family: ui-monospace, monospace; font-size: 0.9rem; }
main { padding: 2rem 2.5rem; max-width: 960px; }
.item { border: 1px solid var(--border); border-radius: 8px; padding: 1rem 1.25rem; margin-bottom: 1.25rem; background: var(--card); }
.item-head { display: flex; align-items: center; gap: 0.75rem; flex-wrap: wrap; margin-bottom: 0.5rem; }
.item-head h3 { margin: 0; font-family: ui-monospace, monospace; font-size: 1.05rem; }
.badge { font-size: 0.75rem; font-weight: 600; padding: 0.15rem 0.5rem; border-radius: 999px; border: 1px solid currentColor; font-family: ui-monospace, monospace; }
.badge-proven { color: var(--ok); }
.badge-refuted { color: var(--err); }
.badge-unknown, .badge-unverified { color: var(--warn); }
.badge-other { color: var(--muted); }
pre { background: var(--bg); border: 1px solid var(--border); border-radius: 6px; padding: 0.75rem 1rem; overflow-x: auto; font-size: 0.88rem; }
code { font-family: ui-monospace, SFMono-Regular, Menlo, monospace; }
.meta { font-size: 0.88rem; color: var(--muted); margin: 0.35rem 0; }
.meta strong { color: var(--fg); }
"#;

fn html_badge(status: &str, obligation_count: Option<usize>, runtime_checked: usize) -> String {
    let (cls, label): (&str, String) = match (status, obligation_count) {
        ("proven", Some(0)) => ("badge-other", "○ 0 obligations".into()),
        ("proven", Some(n)) => (
            "badge-proven",
            format!("✓ proven ({n}{})", runtime_checked_suffix(runtime_checked)),
        ),
        ("proven", None) => ("badge-proven", "✓ proven".into()),
        ("refuted", _) => ("badge-refuted", "✗ refuted".into()),
        ("unknown", _) => ("badge-unknown", "? unknown".into()),
        ("unverified", _) => ("badge-unverified", "@unverified".into()),
        ("trusted_ffi", _) => ("badge-unverified", "trusted extern".into()),
        ("ghost", _) => ("badge-other", "ghost".into()),
        ("spec", _) => ("badge-other", "spec".into()),
        (other, _) => ("badge-other", other.to_string()),
    };
    format!(r#"<span class="badge {cls}">{label}</span>"#)
}

fn render_html_nav(modules: &[DocModule], single_page: bool) -> String {
    let mut nav = String::from("<nav><h2>Trout Docs</h2><ul>");
    if !single_page {
        nav.push_str(r#"<li><a href="index.html">Overview</a></li>"#);
    }
    for m in modules {
        let href = if single_page {
            format!("#mod-{}", m.slug)
        } else {
            format!("{}.html", m.slug)
        };
        let _ = write!(
            nav,
            r#"<li><a href="{href}">{}</a></li>"#,
            html_escape(&m.module_name)
        );
    }
    nav.push_str("</ul></nav>");
    nav
}

fn render_html_items(m: &DocModule) -> String {
    let mut out = String::new();
    let _ = write!(
        out,
        r#"<section id="mod-{}"><h1>Module <code>{}</code></h1><p class="meta">Source: <code>{}</code></p>"#,
        m.slug,
        html_escape(&m.module_name),
        html_escape(&m.file_path)
    );
    for it in &m.items {
        out.push_str(r#"<article class="item"><div class="item-head">"#);
        let _ = write!(out, "<h3>{}</h3>", html_escape(&it.qualified_name));
        out.push_str(&html_badge(
            &it.proof_status,
            it.obligation_count,
            it.runtime_checked,
        ));
        out.push_str("</div>");
        let _ = write!(
            out,
            "<pre><code>{}</code></pre>",
            html_escape(&it.signature)
        );
        if !it.docs.is_empty() {
            let _ = write!(out, "<p>{}</p>", html_escape(&it.docs.join(" ")));
        }
        if !it.pools.is_empty() {
            let _ = write!(
                out,
                r#"<p class="meta"><strong>Pools / Regions:</strong> <code>{}</code></p>"#,
                html_escape(&it.pools.join(", "))
            );
        }
        if !it.effects.is_empty() {
            let _ = write!(
                out,
                r#"<p class="meta"><strong>Effects:</strong> <code>! {}</code></p>"#,
                html_escape(&it.effects.join(", "))
            );
        }
        if !it.contracts.is_empty() {
            out.push_str(r#"<div class="meta"><strong>Contracts:</strong><ul>"#);
            for c in &it.contracts {
                let _ = write!(out, "<li><code>{}</code></li>", html_escape(c));
            }
            out.push_str("</ul></div>");
        }
        if !it.fields_or_variants.is_empty() {
            let heading = if it.kind == "enum" {
                "Variants"
            } else {
                "Fields"
            };
            let _ = write!(out, r#"<div class="meta"><strong>{heading}:</strong><ul>"#);
            for fv in &it.fields_or_variants {
                let _ = write!(out, "<li><code>{}</code></li>", html_escape(fv));
            }
            out.push_str("</ul></div>");
        }
        if let Some(detail) = &it.proof_detail {
            let _ = write!(
                out,
                r#"<p class="meta"><strong>Verification:</strong> <code>{}</code></p>"#,
                html_escape(detail)
            );
        }
        out.push_str("</article>");
    }
    out.push_str("</section>");
    out
}

fn wrap_html(title: &str, nav: &str, body: &str) -> String {
    format!(
        "<!DOCTYPE html>\n<html lang=\"en\">\n<head>\n<meta charset=\"utf-8\">\n<title>{}</title>\n<style>{DOC_HTML_CSS}</style>\n</head>\n<body>\n{nav}\n<main>\n{body}\n</main>\n</body>\n</html>\n",
        html_escape(title)
    )
}

fn render_html_index(modules: &[DocModule]) -> String {
    let mut body = String::from("<h1>Trout API Documentation</h1><ul>");
    for m in modules {
        let proven_cnt = m
            .items
            .iter()
            .filter(|i| i.proof_status == "proven" && i.has_obligations == Some(true))
            .count();
        let _ = write!(
            body,
            r#"<li><a href="{}.html"><code>{}</code></a> — {} public item(s), {} proven</li>"#,
            m.slug,
            html_escape(&m.module_name),
            m.items.len(),
            proven_cnt
        );
    }
    body.push_str("</ul>");
    wrap_html(
        "Trout API Documentation",
        &render_html_nav(modules, false),
        &body,
    )
}

fn render_html_module(m: &DocModule, all: &[DocModule]) -> String {
    wrap_html(
        &format!("{} — Trout Docs", m.module_name),
        &render_html_nav(all, false),
        &render_html_items(m),
    )
}

fn render_html_combined(modules: &[DocModule]) -> String {
    let mut body = String::from("<h1>Trout API Documentation</h1>");
    for m in modules {
        body.push_str(&render_html_items(m));
    }
    wrap_html(
        "Trout API Documentation",
        &render_html_nav(modules, true),
        &body,
    )
}

#[cfg(test)]
mod badge_tests {
    use super::*;

    #[test]
    fn badges_count_runtime_checked_bounds() {
        assert_eq!(
            md_badge("proven", Some(3), 1),
            "`✓ proven (3, 1 runtime-checked)`"
        );
        assert_eq!(md_badge("proven", Some(3), 0), "`✓ proven (3)`");
        assert!(html_badge("proven", Some(3), 2).contains("✓ proven (3, 2 runtime-checked)"));
        assert!(html_badge("proven", Some(3), 0).contains("✓ proven (3)"));
    }
}
