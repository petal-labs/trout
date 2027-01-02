//! Trout CLI (`trout`): formatter, static checker, formal verifier, spec lock, and semantic introspection.

mod c_header;
mod describe_builtins;
mod describe_cmd;
mod describe_diagnostics;
mod describe_features;
mod describe_syntax;
mod describe_types;
mod doc_cmd;
mod grants;
mod guide_cmd;
mod i18n_cmd;
mod native;
mod pkg_cmd;
mod publish_cmd;
mod registry_accept;
mod registry_backend;
mod registry_cmd;
mod setup_cmd;
mod spec_lock;
mod wasm_run;

use std::collections::{BTreeMap, BTreeSet};
use std::env;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode};
use std::time::Instant;
use trout_check::pkg::global_cache_dir;
use trout_check::{
    CheckOptions, ResolveOptions, TargetProfile, compute_spec_lock, resolve_project_with_options,
    verify_against_baseline,
};
use trout_core::{JsonVal, sha256_prefixed};
use trout_cranelift::{compile_mir_to_object, compile_mir_to_object_for_target};
use trout_db::TroutDb;
use trout_kernel::ProofStatus;
use trout_llvm::{
    LtoMode, NativeEntry, compile_mir_to_o3_object,
    compile_mir_to_object_for_target as compile_llvm_for_target, emit_llvm_ir_for_target,
};
use trout_mir::{MirType, lower_to_mir, lower_to_mir_with_selected_tests};
use trout_runtime::run_canonical_planner_sim;
use trout_syntax::{ast::TopItemKind, format_file, format_source, parse_source};
use trout_verify::{
    PackageProofCounts, VerificationReport, VerificationSummary, package_proof_counts,
    trust_exempt_symbols, verify_workspace_with_bindings,
};

fn main() -> ExitCode {
    let args: Vec<String> = env::args().skip(1).collect();
    if args.is_empty() || args[0] == "-h" || args[0] == "--help" {
        print_usage();
        return ExitCode::SUCCESS;
    }
    if args[0] == "-V" || args[0] == "--version" {
        println!("{}", publish_cmd::toolchain_string());
        return ExitCode::SUCCESS;
    }

    match args[0].as_str() {
        "new" => cmd_new(&args[1..]),
        "init" => cmd_init(&args[1..]),
        "add" => pkg_cmd::cmd_add(&args[1..]),
        "remove" => pkg_cmd::cmd_remove(&args[1..]),
        "update" => pkg_cmd::cmd_update(&args[1..]),
        "fetch" => pkg_cmd::cmd_fetch(&args[1..]),
        "vendor" => pkg_cmd::cmd_vendor(&args[1..]),
        "publish" => publish_cmd::cmd_publish(&args[1..]),
        "registry" => registry_cmd::cmd_registry(&args[1..]),
        "fmt" => cmd_fmt(&args[1..]),
        "check" => cmd_check(&args[1..]),
        "verify" => cmd_verify(&args[1..]),
        "build" => cmd_build(&args[1..]),
        "run" => cmd_run(&args[1..]),
        "test" => cmd_test(&args[1..]),
        "sim" => cmd_sim(&args[1..]),
        "bench" => cmd_bench(&args[1..]),
        "doc" => cmd_doc_dispatch(&args[1..]),
        "i18n" => i18n_cmd::cmd_i18n(&args[1..]),
        "doctor" => setup_cmd::cmd_doctor(&args[1..]),
        "setup" => setup_cmd::cmd_setup(&args[1..]),
        "guide" => guide_cmd::cmd_guide(&args[1..]),
        "describe" => describe_cmd::cmd_describe(&args[1..]),
        "spec" => cmd_spec(&args[1..]),
        "query" => cmd_query(&args[1..]),
        "lsp" => cmd_lsp(),
        "mcp" => cmd_mcp(),
        other => {
            eprintln!("error: unknown subcommand `{other}`");
            print_usage();
            ExitCode::FAILURE
        }
    }
}

fn print_usage() {
    println!(
        "trout {} — Trout Agentic-First Systems Language Toolchain\n\n\
         USAGE:\n\
         \x20 trout --version\n\
         \x20 trout new <name> [--template default|cli|lib|async-net] [--json]\n\
         \x20 trout init [dir] [--template default|cli|lib|async-net] [--json]\n\
         \x20 trout add <name> [--path DIR | --git URL (--rev SHA | --tag TAG | --version VER)] [--allow-effect EFF] [--allow PKG:EFFECT] [--trust-ffi PKG] [--trust-unverified PKG] [--dev] [--offline] [--manifest trout.toml] [--json]\n\
         \x20 trout remove <name> [--dev] [--offline] [--manifest trout.toml] [--json]\n\
         \x20 trout update [pkg...] [--allow PKG:EFFECT] [--trust-ffi PKG] [--trust-unverified PKG] [--manifest trout.toml] [--offline] [--json]\n\
         \x20 trout fetch [--manifest trout.toml] [--locked] [--offline] [--cache-dir DIR] [--json]\n\
         \x20 trout vendor [--manifest trout.toml] [-o DIR] [--locked] [--offline] [--json]\n\
         \x20 trout publish --dry-run [--json] [--out DIR] [--manifest trout.toml] [-p PKG]\n\
         \x20 trout publish --stage-only [--json] --out DIR [--manifest trout.toml] [-p PKG]\n\
         \x20 trout publish --init-workflow [--manifest trout.toml]\n\
         \x20 trout publish --yank VERSION --reason TEXT | --unyank VERSION [--manifest trout.toml] [-p PKG]\n\
         \x20 trout registry keygen --out FILE\n\
         \x20 trout registry root new --policy FILE [--sigstore-trusted-root FILE --rekor-origin TEXT] --out N.root.json\n\
         \x20 trout registry root sign --root N.root.json --key FILE\n\
         \x20 trout registry root check --root N.root.json [--prev M.root.json]\n\
         \x20 trout registry verify-release --record R --bundle B --root ROOT\n\
         \x20 trout registry register-check --feed DIR --registrations DIR --name N --repository OWNER/REPO [--workflow W]\n\
         \x20 trout registry admit --feed DIR --registrations DIR --record R --bundle B --archive A --tag T --gates static|test [--out DIR]\n\
         \x20 trout registry init --feed DIR --key FILE   (writes a new feed's first registry.json)\n\
         \x20 trout registry apply --feed DIR --registrations DIR --changes FILE --expected-generation N\n\
         \x20 trout registry refresh --feed DIR --expected-generation N [--expected-feed-digest D]\n\
         \x20 trout registry generation --feed DIR   (prints the generation, then `feed-digest D`)\n\
         \x20 trout registry expired-claims --feed DIR --registrations DIR   (prints a JSON list of names)\n\
         \x20 trout registry yanks --file PATH   (validates a .trout/yanks.toml, prints canonical JSON)\n\
         \x20 trout fmt [--check] [--manifest trout.toml | <files...>]\n\
         \x20 trout check [--target TRIPLE] [--json] [--strict] [--locked] [--offline] [--package PKG] [--manifest trout.toml | <files...>]\n\
         \x20 trout verify [--target TRIPLE] [--json] [--strict] [--locked] [--offline] [--package PKG] [--rlimit N] [--cache-dir DIR] [--lock-baseline FILE] [--manifest trout.toml | <files...>]\n\
         \x20 trout build [--target TRIPLE] [--sysroot DIR] [--runtime-archive PATH] [--linker PATH] [--backend cranelift|llvm] [--release] [--symbols] [--lto thin|off] [--bin] [--emit-ir] [--cache-dir DIR] [--locked] [--offline] [--package PKG] [--allow-unverified] [--json] [-o OUT] [--manifest trout.toml | <files...>]\n\
         \x20 trout run [--target TRIPLE] [--sysroot DIR] [--runtime-archive PATH] [--linker PATH] [--backend cranelift|llvm] [--release] [--lto=thin] [--locked] [--offline] [--package PKG] [--allow-unverified] [--json] [--manifest trout.toml | <files...>] [-- ARGS...]\n\
         \x20 trout test [--trace] [--target TRIPLE] [--sysroot DIR] [--runtime-archive PATH] [--linker PATH] [--backend cranelift|llvm] [--release] [--lto=thin] [--seed U64] [--locked] [--offline] [--package PKG] [--allow-unverified] [--json] [--manifest trout.toml | <files...>]\n\
         \x20 trout sim [--seed U64] [--json]\n\
         \x20 trout bench [--iters N] [--json] [--manifest trout.toml | <files...>]\n\
         \x20 trout doc [--format html|markdown] [-o DIR] [--no-verify] [--json] [--manifest trout.toml | <files...>]\n\
         \x20 trout i18n check <manifest.json> [--locales L1,L2,...] [--json]\n\
         \x20 trout i18n compile <manifest.json> --out <output.tr> [--locales L1,L2,...] [--no-bindings] [--check] [--json]\n\
         \x20 trout doctor [--json]\n\
         \x20 trout setup sysroot <TRIPLE> [--bundle DIR | [--sysroot DIR] --runtime-archive PATH] [--link-libs FLAGS] [--dir DIR] [--force] [--json]\n\
         \x20 trout guide [topic] [--json]\n\
         \x20 trout describe [topic [item]] [--json]\n\
         \x20 trout spec lock [--target TRIPLE] [--locked] [--offline] [--package PKG] [--manifest trout.toml | <files...>] [-o trout.lock.spec]\n\
         \x20 trout query <surface|modules|declaration|references|implementations|proof|effects|layout|trust-audit> [--module PATH] [--symbol PATH] [--target TRIPLE] [--json] [--locked] [--offline] [--package PKG] [--manifest trout.toml | <files...>]\n\
         \x20 trout lsp\n\
         \x20 trout mcp",
        env!("CARGO_PKG_VERSION")
    );
}

fn discover_manifest_from(start: &Path) -> Option<PathBuf> {
    let mut current = Some(start);
    while let Some(dir) = current {
        let candidate = dir.join("trout.toml");
        if candidate.is_file() {
            return Some(candidate);
        }
        current = dir.parent();
    }
    None
}

fn discover_manifest() -> Option<PathBuf> {
    env::current_dir()
        .ok()
        .and_then(|cwd| discover_manifest_from(&cwd))
}

fn missing_manifest_error() -> String {
    "could not find `trout.toml` in the current directory or any parent directory; \
     pass `--manifest <path>` or `.tr` files, or run `trout new <name>`"
        .to_string()
}

fn cmd_doc_dispatch(args: &[String]) -> ExitCode {
    let mut has_input = false;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--format" | "-o" | "--out" | "--output" | "--package" | "-p" => {
                if i + 1 >= args.len() {
                    return doc_cmd::cmd_doc(args);
                }
                i += 1;
            }
            "--manifest" => {
                has_input = true;
                if i + 1 >= args.len() {
                    return doc_cmd::cmd_doc(args);
                }
                i += 1;
            }
            "--json" | "--no-verify" | "--include-private" | "--offline" | "--locked" => {}
            _ => {
                has_input = true;
            }
        }
        i += 1;
    }
    if !has_input {
        if let Some(manifest) = discover_manifest() {
            let mut forwarded = args.to_vec();
            forwarded.push("--manifest".to_string());
            forwarded.push(manifest.to_string_lossy().into_owned());
            return doc_cmd::cmd_doc(&forwarded);
        }
        eprintln!("error: {}", missing_manifest_error());
        return ExitCode::FAILURE;
    }
    doc_cmd::cmd_doc(args)
}

fn input_manifest(paths: &[String]) -> Option<PathBuf> {
    if paths.is_empty() {
        return discover_manifest();
    }
    let [input] = paths else { return None };
    let path = Path::new(input);
    if path.is_dir() {
        Some(path.join("trout.toml"))
    } else {
        (path.file_name()? == "trout.toml").then(|| path.to_owned())
    }
}

fn load_db(paths: &[String]) -> Result<TroutDb, String> {
    load_db_with_options(paths, &ResolveOptions::default())
}

pub(crate) fn load_db_with_options(
    paths: &[String],
    opts: &ResolveOptions,
) -> Result<TroutDb, String> {
    if let Some(manifest) = input_manifest(paths) {
        let mut opts = opts.clone();
        registry_backend::with_registry(&mut opts, &manifest);
        let opts = &opts;
        let proj = resolve_project_with_options(&manifest, opts).map_err(|e| e.to_string())?;
        registry_backend::compare_registry_packages(
            &proj.packages,
            opts.registry.as_ref(),
            opts.cache_dir.as_deref(),
        )
        .map_err(|e| e.to_string())?;
        let has_deps = proj
            .package_policy
            .packages
            .values()
            .any(|p| p.is_dependency);
        let ws_root = proj.workspace_root.clone();
        let mut db = TroutDb::new();
        db.set_resolved_project(proj);
        if let Some(cd) = &opts.cache_dir {
            db.set_disk_cache(Some(cd.clone()));
        } else if has_deps {
            db.set_disk_cache(Some(global_cache_dir(Some(&ws_root))));
        }
        return Ok(db);
    }
    let (entry, additional) = paths.split_first().ok_or_else(missing_manifest_error)?;
    TroutDb::from_loose_files(Path::new(entry), additional)
}

fn collect_project_tr_files(root: &Path) -> Result<Vec<PathBuf>, String> {
    const SKIP_DIRS: &[&str] = &["target", ".trout-cache", "vendor", ".git"];
    let mut files = Vec::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let entries = fs::read_dir(&dir)
            .map_err(|e| format!("failed reading directory `{}`: {e}", dir.display()))?;
        let mut subdirs = Vec::new();
        for entry in entries {
            let entry =
                entry.map_err(|e| format!("failed reading entry in `{}`: {e}", dir.display()))?;
            let path = entry.path();
            let ft = entry
                .file_type()
                .map_err(|e| format!("failed inspecting `{}`: {e}", path.display()))?;
            #[cfg(windows)]
            if trout_check::paths::is_link(
                &entry
                    .metadata()
                    .map_err(|e| format!("failed inspecting `{}`: {e}", path.display()))?,
            ) {
                continue;
            }
            if ft.is_dir() {
                if let Some(name) = entry.file_name().to_str()
                    && SKIP_DIRS.contains(&name)
                {
                    continue;
                }
                subdirs.push(path);
            } else if ft.is_file() && path.extension().and_then(|s| s.to_str()) == Some("tr") {
                files.push(path);
            }
        }
        stack.extend(subdirs);
    }
    files.sort();
    Ok(files)
}

fn cmd_fmt(args: &[String]) -> ExitCode {
    let mut check_only = false;
    let mut explicit_manifest: Option<PathBuf> = None;
    let mut paths: Vec<PathBuf> = Vec::new();
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--check" => check_only = true,
            "--manifest" => {
                i += 1;
                let Some(m) = args.get(i) else {
                    eprintln!("error: `--manifest` requires a path to `trout.toml`");
                    return ExitCode::FAILURE;
                };
                explicit_manifest = Some(PathBuf::from(m));
            }
            other => paths.push(PathBuf::from(other)),
        }
        i += 1;
    }

    if paths.is_empty() {
        let manifest = match explicit_manifest {
            Some(p) if p.is_dir() => p.join("trout.toml"),
            Some(p) => p,
            None => match discover_manifest() {
                Some(m) => m,
                None => {
                    eprintln!(
                        "error: could not find `trout.toml` in the current directory or any parent directory; \
                         pass `.tr` file path(s) to `trout fmt`"
                    );
                    return ExitCode::FAILURE;
                }
            },
        };
        if !manifest.is_file() {
            eprintln!("error: manifest `{}` does not exist", manifest.display());
            return ExitCode::FAILURE;
        }
        let project_root = manifest
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        match collect_project_tr_files(project_root) {
            Ok(found) => paths = found,
            Err(e) => {
                eprintln!("error: {e}");
                return ExitCode::FAILURE;
            }
        }
    }

    let mut needs_fmt = false;
    for p in &paths {
        let src = match fs::read_to_string(p) {
            Ok(s) => s,
            Err(e) => {
                eprintln!("error reading `{}`: {e}", p.display());
                return ExitCode::FAILURE;
            }
        };
        let ast = match parse_source(&src) {
            Ok(a) => a,
            Err(e) => {
                eprintln!(
                    "parse error in {} ({}): {}",
                    trout_syntax::location(p.display(), &src, e.span),
                    e.code,
                    e.message
                );
                return ExitCode::FAILURE;
            }
        };
        let formatted = format_source(&ast, &src);
        if formatted != src {
            if check_only {
                eprintln!("unformatted: {}", p.display());
                needs_fmt = true;
            } else if let Err(e) =
                trout_check::pkg::atomic::write_formatted(p, formatted.as_bytes())
            {
                eprintln!("error writing `{}`: {e}", p.display());
                return ExitCode::FAILURE;
            }
        }
    }

    if needs_fmt {
        ExitCode::FAILURE
    } else {
        ExitCode::SUCCESS
    }
}

fn load_analysis_db(
    paths: &[String],
    opts: &ResolveOptions,
    requested: Option<&str>,
) -> Result<TroutDb, String> {
    let target = match requested {
        Some("") => return Err("`--target` requires a target triple".into()),
        Some(triple) => Some(TargetProfile::for_triple(triple)?),
        None => None,
    };
    let mut db = load_db_with_options(paths, opts)?;
    if let Some(target) = target {
        db.set_target(target);
    }
    Ok(db)
}

fn print_diagnostics(db: &TroutDb, diagnostics: &[trout_check::CheckDiagnostic]) {
    for d in diagnostics {
        eprintln!("{} [{}] {}: {}", d.severity, d.code, d.symbol, d.message);
        if let Some(location) = trout_lsp::diagnostic_location(db, d) {
            eprintln!("  --> {location}");
        }
    }
}

/// Where an obligation of `report` is, as `path:line:col`. An obligation that points into
/// another function, such as a spec's contract, is shown at the report's own function.
fn obligation_location(
    db: &TroutDb,
    files: &[trout_syntax::SourceFile],
    report: &VerificationReport,
    span: trout_syntax::Span,
) -> Option<String> {
    use trout_syntax::ast::{ImplMemberKind, TopItemKind};
    let (file, item, signature) = files.iter().enumerate().find_map(|(i, f)| {
        let package = f.package_id.as_deref().unwrap_or("");
        f.items
            .iter()
            .filter(|_| package == report.package)
            .find_map(|item| match &item.kind {
                TopItemKind::Fn(f) if f.sig.name == report.symbol => {
                    Some((i, item.span, f.sig.span))
                }
                TopItemKind::Impl(imp) => imp.members.iter().find_map(|m| match &m.kind {
                    ImplMemberKind::Fn(f)
                        if trout_check::callable_keys::member_symbol(imp, &f.sig.name)
                            == report.symbol =>
                    {
                        Some((i, m.span, f.sig.span))
                    }
                    _ => None,
                }),
                _ => None,
            })
    })?;
    let inside = item.start <= span.start && span.end <= item.end;
    db.location(file, if inside { span } else { signature })
}

fn print_unproven(db: &TroutDb, files: &[trout_syntax::SourceFile], r: &VerificationReport) {
    for ob in r.obligations.iter().filter(|o| !o.status.is_proven()) {
        eprintln!("  [{}] {}: {}", ob.code, ob.kind, ob.message);
        if let Some(location) = obligation_location(db, files, r, ob.span) {
            eprintln!("  --> {location}");
        }
    }
}

/// Reports the first function without a proof. `refusal` says what does not happen then.
fn refuse_unproven(
    db: &TroutDb,
    files: &[trout_syntax::SourceFile],
    reports: &[VerificationReport],
    refusal: &str,
) -> bool {
    let Some(r) = reports.iter().find(|r| !r.overall.is_proven()) else {
        return false;
    };
    eprintln!(
        "error: refusing to {refusal} — `{}` is `{}`",
        r.symbol,
        r.overall.tag()
    );
    print_unproven(db, files, r);
    true
}

fn cmd_check(args: &[String]) -> ExitCode {
    let mut json = false;
    let mut strict = true;
    let mut target = None;
    let mut resolve_opts = ResolveOptions::default();
    let mut paths = Vec::new();
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--target" => {
                i += 1;
                target = Some(args.get(i).map_or("", String::as_str));
            }
            "--json" => json = true,
            "--no-strict" => strict = false,
            "--strict" => strict = true,
            "--offline" => resolve_opts.offline = true,
            "--locked" => resolve_opts.locked = true,
            "--package" | "-p" => {
                i += 1;
                if let Some(p) = args.get(i) {
                    resolve_opts.target_package = Some(p.clone());
                } else {
                    eprintln!("error: `--package` requires a workspace member name");
                    return ExitCode::FAILURE;
                }
            }
            "--manifest" => {
                i += 1;
                if let Some(m) = args.get(i) {
                    paths.push(m.clone());
                } else {
                    eprintln!("error: `--manifest` requires a path to `trout.toml`");
                    return ExitCode::FAILURE;
                }
            }
            other => paths.push(other.to_string()),
        }
        i += 1;
    }
    let db = match load_analysis_db(&paths, &resolve_opts, target) {
        Ok(db) => db,
        Err(e) => {
            eprintln!("error: {e}");
            return ExitCode::FAILURE;
        }
    };
    let diagnostics = trout_lsp::check_program(
        &db,
        CheckOptions {
            strict_verify: strict,
        },
    );

    if json {
        let arr: Vec<JsonVal> = diagnostics
            .iter()
            .map(|d| {
                let mut obj = BTreeMap::new();
                obj.insert("code".into(), JsonVal::Str(d.code.into()));
                obj.insert("severity".into(), JsonVal::Str(d.severity.into()));
                obj.insert("symbol".into(), JsonVal::Str(d.symbol.clone()));
                obj.insert("message".into(), JsonVal::Str(d.message.clone()));
                if let Some(location) = trout_lsp::diagnostic_location(&db, d) {
                    obj.insert("location".into(), JsonVal::Str(location));
                }
                JsonVal::Object(obj)
            })
            .collect();
        println!("{}", JsonVal::Array(arr).to_pretty_string());
    } else if diagnostics.is_empty() {
        println!("check passed: 0 diagnostics");
    } else {
        print_diagnostics(&db, &diagnostics);
    }

    if diagnostics.is_empty() {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    }
}

/// Replay each authenticated local result only after the verifier has selected
/// its declaration and contract. Check missing functions and all spec gaps.
pub(crate) fn verify_with_cache(
    files: &[trout_syntax::SourceFile],
    db: &mut TroutDb,
) -> Vec<VerificationReport> {
    let owners = db.proof_bindings();
    if db.disk_cache_dir().is_none() {
        return verify_workspace_with_bindings(files, &db.trust_modules, &db.policy, &owners);
    }
    let fp = db.workspace_fingerprint();
    let trace_rechecks = std::env::var_os("TROUT_TRACE_PROOF_RECHECKS").is_some();
    let mut reports = trout_verify::verify_reports(
        files,
        &db.trust_modules.clone(),
        &db.policy.clone(),
        &owners,
        |input| {
            let Some(owner) = owners.get(input.symbol) else {
                if trace_rechecks {
                    eprintln!("proof-recheck\t{}", input.symbol);
                }
                return Some(input.verify());
            };
            let key = input.declaration_hash();
            if let Some((overall, obligations)) =
                db.replay_cached_verified_symbol(owner, input.closure, &key, |text| {
                    input.replay(text, &fp)
                })
            {
                return Some(VerificationReport {
                    symbol: input.symbol.into(),
                    spec_closure_hash: input.closure.into(),
                    package: input.package.into(),
                    spec_gap: None,
                    obligations,
                    overall,
                });
            }
            if trace_rechecks {
                eprintln!("proof-recheck\t{}", input.symbol);
            }
            let (report, payload) = input.verify_for_cache(&fp);
            if let Some(payload) = payload {
                db.store_cached_verified_symbol(
                    owner,
                    input.closure,
                    &key,
                    &report.overall,
                    &payload,
                );
            }
            Some(report)
        },
    );
    trout_verify::sort_reports(&mut reports);
    reports
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ScaffoldTemplate {
    Default,
    Cli,
    Lib,
    AsyncNet,
}

impl ScaffoldTemplate {
    fn parse(raw: &str) -> Result<Self, String> {
        match raw {
            "default" => Ok(Self::Default),
            "cli" => Ok(Self::Cli),
            "lib" => Ok(Self::Lib),
            "async-net" => Ok(Self::AsyncNet),
            other => Err(format!(
                "unknown template `{other}` (expected one of: default, cli, lib, async-net)"
            )),
        }
    }

    fn as_str(self) -> &'static str {
        match self {
            Self::Default => "default",
            Self::Cli => "cli",
            Self::Lib => "lib",
            Self::AsyncNet => "async-net",
        }
    }

    fn entry_rel_path(self) -> &'static str {
        match self {
            Self::Lib => "src/lib.tr",
            Self::Default | Self::Cli | Self::AsyncNet => "src/main.tr",
        }
    }

    fn is_runnable(self) -> bool {
        !matches!(self, Self::Lib)
    }

    fn render_source(self, pkg_name: &str) -> String {
        let ver = env!("CARGO_PKG_VERSION");
        match self {
            Self::Default => format!(
                "// {pkg_name} — scaffolded with `trout` v{ver}\n\
                 use std::clock\n\n\
                 pub fn clamp_score(x: i64, lo: i64, hi: i64) -> i64\n\
                   req lo <= hi\n\
                   ens ret >= lo && ret <= hi\n\
                 {{\n\
                     if x < lo {{\n\
                         lo\n\
                     }} else if x > hi {{\n\
                         hi\n\
                     }} else {{\n\
                         x\n\
                     }}\n\
                 }}\n\n\
                 @test\n\
                 fn test_clamp_score() {{\n\
                     assert_eq(clamp_score(120, 0, 100), 100)\n\
                     assert_eq(clamp_score(-5, 0, 100), 0)\n\
                     assert_eq(clamp_score(42, 0, 100), 42)\n\
                 }}\n\n\
                 @sim_test\n\
                 fn sim_virtual_clock() ! Async, Clock {{\n\
                     let start = clock::now()\n\
                     let dur = match clock::duration_ms(25) {{\n\
                         Some(d) => d,\n\
                         None => {{\n\
                             assert(false)\n\
                             return\n\
                         }},\n\
                     }}\n\
                     assert(clock::sleep(dur).await)\n\
                     assert_eq(clock::elapsed(start, clock::now()).millis, 25)\n\
                 }}\n\n\
                 pub fn main() -> i64 ! IO {{\n\
                     pool p = StackPool::fixed(4096)\n\
                     let score = clamp_score(120, 0, 100)\n\
                     let msg = match fmt::concat_u64(mut p, \"{pkg_name}:\", score) {{\n\
                         Ok(s) => s,\n\
                         Err(_) => \"err\",\n\
                     }}\n\
                     println(msg)\n\
                     0\n\
                 }}\n"
            ),
            Self::Cli => format!(
                "// {pkg_name} — scaffolded with `trout` v{ver}\n\
                 use std::env\n\
                 use std::fmt\n\
                 use std::io\n\n\
                 pub fn clamp_exit(code: i64) -> i64\n\
                   ens ret >= 0 && ret <= 125\n\
                 {{\n\
                     if code < 0 || code > 125 {{\n\
                         1\n\
                     }} else {{\n\
                         code\n\
                     }}\n\
                 }}\n\n\
                 pub fn format_arg_summary(mut p: @stack, argc: i64) -> Result[Str @p, PoolFull] ! Alloc(p) {{\n\
                     let count = if argc < 0 {{\n\
                         0\n\
                     }} else {{\n\
                         argc\n\
                     }}\n\
                     let head = fmt::concat_u64(mut p, \"{pkg_name}: args=\", count)?\n\
                     fmt::concat(mut p, head, \"\\n\")\n\
                 }}\n\n\
                 @test\n\
                 fn test_cli_helpers() {{\n\
                     assert_eq(clamp_exit(0), 0)\n\
                     assert_eq(clamp_exit(2), 2)\n\
                     assert_eq(clamp_exit(-1), 1)\n\
                     assert_eq(clamp_exit(300), 1)\n\
                     assert_eq(env::exit_code(300), 1)\n\
                     assert_eq(env::exit_code(0), 0)\n\
                     pool p = StackPool::fixed(4096)\n\
                     let line = match format_arg_summary(mut p, 3) {{\n\
                         Ok(s) => s,\n\
                         Err(_) => \"err\",\n\
                     }}\n\
                     assert_eq(line, \"{pkg_name}: args=3\\n\")\n\
                 }}\n\n\
                 pub fn main() -> i64 ! IO, Env {{\n\
                     pool p = StackPool::fixed(8192)\n\
                     let argv = match env::args(mut p, 256) {{\n\
                         Ok(xs) => xs,\n\
                         Err(_) => {{\n\
                             let _ = io::stderr_text(\"error: failed to read command-line arguments\\n\")\n\
                             return env::exit_code(clamp_exit(2))\n\
                         }},\n\
                     }}\n\
                     let line = match format_arg_summary(mut p, argv.len) {{\n\
                         Ok(s) => s,\n\
                         Err(_) => {{\n\
                             let _ = io::stderr_text(\"error: output pool exhausted\\n\")\n\
                             return env::exit_code(clamp_exit(3))\n\
                         }},\n\
                     }}\n\
                     let wrote = io::stdout_text(line)\n\
                     if wrote == line.len {{\n\
                         env::exit_code(clamp_exit(0))\n\
                     }} else {{\n\
                         env::exit_code(clamp_exit(1))\n\
                     }}\n\
                 }}\n"
            ),
            Self::Lib => format!(
                "// {pkg_name} — scaffolded with `trout` v{ver}\n\
                 pub struct Budget {{\n\
                     pub limit: i64,\n\
                     pub used: i64,\n\
                 }}\n\n\
                 impl Budget {{\n\
                     pub fn remaining(self) -> i64\n\
                       req self.limit >= 0 && self.used >= 0 && self.used <= self.limit\n\
                       ens ret >= 0 && ret == self.limit - self.used\n\
                     {{\n\
                         self.limit - self.used\n\
                     }}\n\n\
                     pub fn allocate(mut self, amount: i64) -> i64\n\
                       req self.limit >= 0 && self.limit <= 1_000_000\n\
                       req self.used >= 0 && self.used <= self.limit\n\
                       req amount >= 0 && amount <= self.limit - self.used\n\
                       ens self.used == old(self.used) + amount\n\
                       ens self.used <= self.limit\n\
                       ens ret == self.limit - self.used && ret >= 0\n\
                     {{\n\
                         self.used += amount\n\
                         self.limit - self.used\n\
                     }}\n\
                 }}\n\n\
                 pub fn clamp_nonneg(x: i64, hi: i64) -> i64\n\
                   req hi >= 0\n\
                   ens ret >= 0 && ret <= hi\n\
                 {{\n\
                     if x < 0 {{\n\
                         0\n\
                     }} else if x > hi {{\n\
                         hi\n\
                     }} else {{\n\
                         x\n\
                     }}\n\
                 }}\n\n\
                 @test\n\
                 fn test_budget_api() {{\n\
                     let mut b = Budget {{ limit: 100, used: 0 }}\n\
                     assert_eq(b.remaining(), 100)\n\
                     assert_eq(b.allocate(40), 60)\n\
                     assert_eq(b.remaining(), 60)\n\
                     assert_eq(b.allocate(60), 0)\n\
                     assert_eq(b.used, 100)\n\
                 }}\n\n\
                 @test\n\
                 fn test_clamp_nonneg() {{\n\
                     assert_eq(clamp_nonneg(-5, 50), 0)\n\
                     assert_eq(clamp_nonneg(25, 50), 25)\n\
                     assert_eq(clamp_nonneg(90, 50), 50)\n\
                 }}\n"
            ),
            Self::AsyncNet => format!(
                "// {pkg_name} — scaffolded with `trout` v{ver}\n\
                 use std::clock\n\
                 use std::net\n\n\
                 pub fn clamp_timeout(ms: i64) -> i64\n\
                   ens ret >= 1 && ret <= 60_000\n\
                 {{\n\
                     if ms < 1 {{\n\
                         1\n\
                     }} else if ms > 60_000 {{\n\
                         60_000\n\
                     }} else {{\n\
                         ms\n\
                     }}\n\
                 }}\n\n\
                 fn delay_ms(ms: i64) -> Result[i64, net::NetError] ! Async, Clock {{\n\
                     let dur = match clock::duration_ms(ms) {{\n\
                         Some(d) => d,\n\
                         None => return Err(net::Failed),\n\
                     }}\n\
                     if !clock::sleep(dur).await {{\n\
                         return Err(net::Failed)\n\
                     }}\n\
                     Ok(ms)\n\
                 }}\n\n\
                 fn recv_packet(mut p: @stack, mut sock: net::UdpSocket, timeout_ms: i64) -> Result[i64, net::NetError] ! Async, Net, Alloc(p) {{\n\
                     let mut buf = match Bytes::try_alloc(mut p, 4, 0) {{\n\
                         Ok(b) => b,\n\
                         Err(_) => return Err(net::Failed),\n\
                     }}\n\
                     let n = net::recv_from(mut sock, mut buf, timeout_ms).await?\n\
                     if n != 4 {{\n\
                         return Err(net::Failed)\n\
                     }}\n\
                     Ok(core::octet(buf, 0))\n\
                 }}\n\n\
                 fn send_packet(mut p: @stack, addr: Str, payload_byte: i64, timeout_ms: i64) -> Result[i64, net::NetError] ! Async, Clock, Net, Alloc(p) {{\n\
                     let mut sock = net::udp_bind(mut p, \"127.0.0.1:0\")?\n\
                     let data = match Bytes::try_alloc(mut p, 4, payload_byte) {{\n\
                         Ok(b) => b,\n\
                         Err(_) => return Err(net::Failed),\n\
                     }}\n\
                     let _ = delay_ms(5).await?\n\
                     net::send_to(mut sock, addr, data, timeout_ms).await\n\
                 }}\n\n\
                 pub fn exchange_loopback(timeout_ms: i64) -> Result[i64, net::NetError] ! Async, Clock, Net {{\n\
                     pool p = StackPool::fixed(512)\n\
                     let mut receiver = net::udp_bind(mut p, \"127.0.0.1:0\")?\n\
                     let mut addr_buf = match Bytes::try_alloc(mut p, 64, 0) {{\n\
                         Ok(b) => b,\n\
                         Err(_) => return Err(net::Failed),\n\
                     }}\n\
                     let n = net::udp_addr(receiver, mut addr_buf)?\n\
                     let addr_bytes = match core::view(addr_buf, 0, n) {{\n\
                         Some(v) => v,\n\
                         None => return Err(net::Failed),\n\
                     }}\n\
                     let addr = match Str::from_bytes(mut p, addr_bytes) {{\n\
                         Ok(s) => s,\n\
                         Err(_) => return Err(net::Failed),\n\
                     }}\n\
                     let (mut p_recv, mut p_send) = match p.try_split(128, 128) {{\n\
                         Ok(pair) => pair,\n\
                         Err(_) => return Err(net::Failed),\n\
                     }}\n\
                     let mut tasks = TaskPool::fixed(2)\n\
                     let (first_byte, sent_len) = async scope(mut tasks) |s| {{\n\
                         let a = s.spawn(recv_packet(mut p_recv, mut receiver, timeout_ms))\n\
                         let b = s.spawn(send_packet(mut p_send, addr, 65, timeout_ms))\n\
                         s.try_join(a, b).await\n\
                     }}?\n\
                     Ok(first_byte + sent_len)\n\
                 }}\n\n\
                 @test\n\
                 fn test_clamp_timeout() {{\n\
                     assert_eq(clamp_timeout(0), 1)\n\
                     assert_eq(clamp_timeout(500), 500)\n\
                     assert_eq(clamp_timeout(90_000), 60_000)\n\
                 }}\n\n\
                 @sim_test\n\
                 fn sim_udp_exchange() ! Async, Clock, Net {{\n\
                     let start = clock::now_ms()\n\
                     let total = match exchange_loopback(clamp_timeout(500)).await {{\n\
                         Ok(n) => n,\n\
                         Err(_) => -1,\n\
                     }}\n\
                     assert_eq(total, 69)\n\
                     assert_eq(clock::now_ms() - start, 5)\n\
                 }}\n\n\
                 pub fn main() -> i64 ! Async, Clock, Net {{\n\
                     let timeout = clamp_timeout(1000)\n\
                     match exchange_loopback(timeout).await {{\n\
                         Ok(n) => if n == 69 {{\n\
                             0\n\
                         }} else {{\n\
                             1\n\
                         }},\n\
                         Err(_) => 1,\n\
                     }}\n\
                 }}\n"
            ),
        }
    }
}

fn scaffold_project(
    dir: &Path,
    pkg_name: &str,
    template: ScaffoldTemplate,
    require_new_dir: bool,
    show_cd_hint: bool,
    json: bool,
) -> ExitCode {
    let manifest_path = dir.join("trout.toml");
    let src_dir = dir.join("src");
    let entry_rel = template.entry_rel_path();
    let entry_path = dir.join(entry_rel);
    let gitignore_path = dir.join(".gitignore");

    if require_new_dir {
        if dir.exists() && fs::read_dir(dir).is_ok_and(|mut it| it.next().is_some()) {
            eprintln!(
                "error: target directory `{}` already exists and is not empty",
                dir.display()
            );
            return ExitCode::FAILURE;
        }
    } else if manifest_path.exists() || entry_path.exists() {
        eprintln!(
            "error: `{}` already contains a Trout project (`trout.toml` or `{entry_rel}`)",
            dir.display()
        );
        return ExitCode::FAILURE;
    }

    let manifest_text = format!(
        "[package]\n\
         name = \"{pkg_name}\"\n\
         version = \"0.1.0\"\n\
         entry = \"{entry_rel}\"\n\n\
         [verify]\n\
         rlimit = 100000\n\
         strict = true\n\n\
         [trust]\n\
         modules = []\n"
    );

    let raw_source = template.render_source(pkg_name);
    let formatted_source = match parse_source(&raw_source) {
        Ok(ast) => format_file(&ast),
        Err(e) => {
            eprintln!("internal scaffold format error: {}", e.message);
            return ExitCode::FAILURE;
        }
    };
    let gitignore_text = ".trout-cache/\ntarget/\n*.o\n";

    if let Err(e) = fs::create_dir_all(&src_dir)
        .and_then(|_| fs::write(&manifest_path, manifest_text))
        .and_then(|_| fs::write(&entry_path, formatted_source))
        .and_then(|_| fs::write(&gitignore_path, gitignore_text))
    {
        eprintln!(
            "error scaffolding Trout project in `{}`: {e}",
            dir.display()
        );
        return ExitCode::FAILURE;
    }

    if json {
        let mut obj = BTreeMap::new();
        obj.insert("name".into(), JsonVal::Str(pkg_name.to_string()));
        obj.insert("template".into(), JsonVal::Str(template.as_str().into()));
        obj.insert("root".into(), JsonVal::Str(dir.display().to_string()));
        obj.insert(
            "files".into(),
            JsonVal::Array(vec![
                JsonVal::Str(manifest_path.display().to_string()),
                JsonVal::Str(entry_path.display().to_string()),
                JsonVal::Str(gitignore_path.display().to_string()),
            ]),
        );
        println!("{}", JsonVal::Object(obj).to_pretty_string());
    } else {
        println!(
            "created Trout project `{pkg_name}` in {} (template: {})",
            dir.display(),
            template.as_str()
        );
        if show_cd_hint {
            println!("  next: cd {}", dir.display());
        }
        println!("  next: trout verify");
        println!("  next: trout test");
        if template.is_runnable() {
            println!("  next: trout run");
        }
    }
    ExitCode::SUCCESS
}

fn parse_scaffold_args(
    args: &[String],
    cmd_name: &str,
) -> Result<(Option<String>, ScaffoldTemplate, bool), String> {
    let mut json = false;
    let mut template = ScaffoldTemplate::Default;
    let mut target: Option<String> = None;
    let mut i = 0;
    while i < args.len() {
        let a = args[i].as_str();
        if a == "--json" {
            json = true;
        } else if a == "--template" {
            i += 1;
            let Some(raw) = args.get(i) else {
                return Err(
                    "`--template` requires one of: default, cli, lib, async-net".to_string()
                );
            };
            template = ScaffoldTemplate::parse(raw)?;
        } else if let Some(raw) = a.strip_prefix("--template=") {
            template = ScaffoldTemplate::parse(raw)?;
        } else if a.starts_with('-') {
            return Err(format!("unknown flag `{a}` for `trout {cmd_name}`"));
        } else if target.is_none() {
            target = Some(a.to_string());
        } else {
            return Err(format!("unexpected argument `{a}` for `trout {cmd_name}`"));
        }
        i += 1;
    }
    Ok((target, template, json))
}

fn cmd_new(args: &[String]) -> ExitCode {
    let (target, template, json) = match parse_scaffold_args(args, "new") {
        Ok(parsed) => parsed,
        Err(e) => {
            eprintln!("error: {e}");
            return ExitCode::FAILURE;
        }
    };
    let Some(t) = target else {
        eprintln!("usage: trout new <name> [--template default|cli|lib|async-net] [--json]");
        return ExitCode::FAILURE;
    };
    let dir = PathBuf::from(&t);
    let Some(pkg_name) = scaffold_package_name(&dir, "new") else {
        return ExitCode::FAILURE;
    };
    scaffold_project(&dir, &pkg_name, template, true, true, json)
}

fn cmd_init(args: &[String]) -> ExitCode {
    let (target, template, json) = match parse_scaffold_args(args, "init") {
        Ok(parsed) => parsed,
        Err(e) => {
            eprintln!("error: {e}");
            return ExitCode::FAILURE;
        }
    };
    let show_cd_hint = target.is_some();
    let dir = target
        .map(PathBuf::from)
        .unwrap_or_else(|| env::current_dir().unwrap_or_else(|_| PathBuf::from(".")));
    let Some(pkg_name) = scaffold_package_name(&dir, "init") else {
        return ExitCode::FAILURE;
    };
    scaffold_project(&dir, &pkg_name, template, false, show_cd_hint, json)
}

/// The package name `trout new` / `trout init` derive from `dir`'s name (`trout_app` when it
/// has none). A name the manifest parser would refuse is reported, with a valid spelling
/// to use instead, and `None` is returned: nothing is renamed silently.
fn scaffold_package_name(dir: &Path, command: &str) -> Option<String> {
    let Some(name) = dir
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .filter(|s| !s.is_empty())
    else {
        return Some("trout_app".to_string());
    };
    let Err(why) = trout_check::manifest::valid_package_name(&name) else {
        return Some(name);
    };
    let suggestion = suggest_package_name(&name);
    let retry = match command {
        "new" => format!(
            "run `trout new {}`",
            dir.with_file_name(&suggestion).display()
        ),
        _ => format!("rename the directory to `{suggestion}`, or run `trout init` in one named so"),
    };
    eprintln!(
        "error: [E0149] cannot use `{name}` (the directory name) as a package name: it {why}; {retry}"
    );
    None
}

/// A valid package name close to `name`: lowercased, every other character replaced by
/// `-`, runs of `-` collapsed, and leading or trailing `-`/`_` trimmed.
fn suggest_package_name(name: &str) -> String {
    let mut out = String::new();
    for c in name.chars().flat_map(char::to_lowercase) {
        let c = if c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_' {
            c
        } else {
            '-'
        };
        if !(c == '-' && out.ends_with('-')) {
            out.push(c);
        }
    }
    let trimmed: String = out
        .trim_matches(|c| c == '-' || c == '_')
        .chars()
        .take(64)
        .collect();
    let trimmed = trimmed.trim_end_matches(['-', '_']).to_string();
    if trimmed.is_empty() {
        "trout_app".to_string()
    } else {
        trimmed
    }
}

fn cmd_verify(args: &[String]) -> ExitCode {
    let mut json = false;
    let mut strict = true;
    let mut rlimit_override: Option<u64> = None;
    let mut lock_baseline: Option<String> = None;
    let mut cache_dir: Option<PathBuf> = None;
    let mut target = None;
    let mut resolve_opts = ResolveOptions::default();
    let mut paths = Vec::new();

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            flag @ ("--allow" | "--trust-ffi" | "--trust-unverified") => {
                return grants::refuse_grant_flag("verify", flag);
            }
            "--target" => {
                i += 1;
                target = Some(args.get(i).map_or("", String::as_str));
            }
            "--json" => json = true,
            "--strict" => strict = true,
            "--no-strict" => strict = false,
            "--offline" => resolve_opts.offline = true,
            "--locked" => resolve_opts.locked = true,
            "--package" | "-p" => {
                i += 1;
                if let Some(p) = args.get(i) {
                    resolve_opts.target_package = Some(p.clone());
                } else {
                    eprintln!("error: `--package` requires a workspace member name");
                    return ExitCode::FAILURE;
                }
            }
            "--rlimit" => {
                i += 1;
                if let Some(v) = args.get(i).and_then(|s| s.parse::<u64>().ok()) {
                    rlimit_override = Some(v);
                } else {
                    eprintln!("error: `--rlimit` requires an integer");
                    return ExitCode::FAILURE;
                }
            }
            "--cache-dir" => {
                i += 1;
                if let Some(d) = args.get(i) {
                    cache_dir = Some(PathBuf::from(d));
                } else {
                    eprintln!("error: `--cache-dir` requires a directory path");
                    return ExitCode::FAILURE;
                }
            }
            "--manifest" => {
                i += 1;
                if let Some(m) = args.get(i) {
                    paths.push(m.clone());
                } else {
                    eprintln!("error: `--manifest` requires a path to `trout.toml`");
                    return ExitCode::FAILURE;
                }
            }
            "--lock-baseline" => {
                i += 1;
                let Some(path) = args.get(i) else {
                    eprintln!("error: `--lock-baseline` requires a lockfile path");
                    return ExitCode::FAILURE;
                };
                lock_baseline = Some(path.clone());
            }
            other if other.starts_with("--") => {
                eprintln!("error: unknown flag `{other}` for `trout verify`");
                return ExitCode::FAILURE;
            }
            other => paths.push(other.to_string()),
        }
        i += 1;
    }

    resolve_opts.cache_dir = cache_dir.clone();
    let mut db = match load_analysis_db(&paths, &resolve_opts, target) {
        Ok(db) => db,
        Err(e) => {
            eprintln!("error: {e}");
            return ExitCode::FAILURE;
        }
    };
    if let Some(rl) = rlimit_override {
        db.policy.rlimit = rl;
    }
    if let Some(cd) = cache_dir {
        db.set_disk_cache(Some(cd));
    }
    let policy = db.policy.clone();
    let files = db.files();

    // 1. Transitive spec-lock check against CI baseline if supplied
    let mut lock_violations = Vec::new();
    if let Some(base_path) = lock_baseline {
        let (baseline, local) = match spec_lock::read_locks(Path::new(&base_path), &paths) {
            Ok(locks) => locks,
            Err(e) => {
                eprintln!("error: {e}");
                return ExitCode::FAILURE;
            }
        };
        let computed = compute_spec_lock(&files, &db.trust_modules, &policy);
        lock_violations = verify_against_baseline(&computed, &baseline, local.as_ref());
    }

    // Check the same loaded files used for the lock and local verification.
    let checked = trout_check::check_workspace_with_policy(
        &files,
        &db.trust_modules,
        &db.package_policy,
        CheckOptions {
            strict_verify: strict,
        },
    );

    // 3. Formal verification (Tier 0 Alethe kernel checking + disk proof cache fallback)
    // An unresolved call has no valid callee contract to send to the solver.
    let reports = if checked
        .diagnostics
        .iter()
        .any(|d| matches!(d.code, "E0150" | "E0216" | "E0319"))
    {
        Vec::new()
    } else {
        verify_with_cache(&files, &mut db)
    };

    let all_ok = lock_violations.is_empty()
        && checked.diagnostics.is_empty()
        && reports.iter().all(|r| r.overall.is_proven());

    let summary = VerificationSummary::from_reports(&reports);
    // `@unverified` functions and trusted FFI have no report: they count as exempt, under
    // the package of their own file, as each report's `package` is.
    // A `@verified` function that calls one is just as exempt: its verdict rests on trust.
    let mut exempt = trust_exempt_symbols(&files);
    exempt.extend(
        checked
            .trust_audit
            .iter()
            .filter(|e| e.kind == "transitively_tainted")
            .map(|e| (e.package.clone().unwrap_or_default(), e.symbol.clone())),
    );
    let package_counts = package_proof_counts(&reports, &exempt);

    if json {
        let mut root = BTreeMap::new();
        root.insert("verified".into(), JsonVal::Bool(all_ok));
        root.insert(
            "symbols_with_obligations".into(),
            JsonVal::Int(summary.symbols_with_obligations as i128),
        );
        root.insert(
            "symbols_without_obligations".into(),
            JsonVal::Int(summary.symbols_without_obligations as i128),
        );
        root.insert(
            "total_obligations".into(),
            JsonVal::Int(summary.total_obligations as i128),
        );
        root.insert(
            "disk_proof_hits".into(),
            JsonVal::Int(db.metrics.disk_proof_hits as i128),
        );
        root.insert(
            "disk_proof_writes".into(),
            JsonVal::Int(db.metrics.disk_proof_writes as i128),
        );
        root.insert(
            "lock_violations".into(),
            JsonVal::Array(
                lock_violations
                    .iter()
                    .map(|v| {
                        let mut o = BTreeMap::new();
                        o.insert("code".into(), JsonVal::Str(v.code.into()));
                        o.insert("message".into(), JsonVal::Str(v.message.clone()));
                        JsonVal::Object(o)
                    })
                    .collect(),
            ),
        );
        root.insert(
            "check_diagnostics".into(),
            JsonVal::Array(
                checked
                    .diagnostics
                    .iter()
                    .map(|d| {
                        let mut o = BTreeMap::new();
                        o.insert("code".into(), JsonVal::Str(d.code.into()));
                        o.insert("symbol".into(), JsonVal::Str(d.symbol.clone()));
                        o.insert("message".into(), JsonVal::Str(d.message.clone()));
                        JsonVal::Object(o)
                    })
                    .collect(),
            ),
        );
        root.insert(
            "reports".into(),
            JsonVal::Array(reports.iter().map(report_to_json).collect()),
        );
        root.insert(
            "package_counts".into(),
            JsonVal::Array(package_counts.iter().map(package_counts_to_json).collect()),
        );
        println!("{}", JsonVal::Object(root).to_pretty_string());
    } else {
        for v in &lock_violations {
            eprintln!("error [{}]: {}", v.code, v.message);
        }
        for d in &checked.diagnostics {
            eprintln!("{} [{}] {}: {}", d.severity, d.code, d.symbol, d.message);
        }
        for r in &reports {
            println!(
                "{} -> {} ({})",
                r.symbol,
                format_verify_status(r),
                r.spec_closure_hash
            );
            for ob in r.obligations.iter().filter(|o| o.is_runtime_checked()) {
                println!("  [{}] {}: {}", ob.code, ob.kind, ob.message);
            }
            print_unproven(&db, &files, r);
        }
        println!("{}", format_verify_summary(&summary));
        for line in format_package_counts(&package_counts) {
            println!("{line}");
        }
    }

    if all_ok {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    }
}

fn cmd_build(args: &[String]) -> ExitCode {
    let mut backend = "cranelift".to_string();
    let mut explicit_backend = None;
    let mut lto = LtoMode::None;
    let mut build_bin = false;
    let mut release = false;
    let mut keep_symbols = false;
    let mut requested_target = None;
    let mut emit_ir = false;
    let mut emit_header: Option<PathBuf> = None;
    let mut allow_unverified = false;
    let mut json = false;
    let mut cache_dir: Option<PathBuf> = None;
    let mut out_path: Option<PathBuf> = None;
    let mut cross_opts = native::CrossBuildOptions::default();
    let mut resolve_opts = ResolveOptions::default();
    let mut paths = Vec::new();

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            flag @ ("--allow" | "--trust-ffi" | "--trust-unverified") => {
                return grants::refuse_grant_flag("build", flag);
            }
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
            "--target" => {
                i += 1;
                let Some(triple) = args.get(i) else {
                    eprintln!("error: `--target` requires a target triple");
                    return ExitCode::FAILURE;
                };
                requested_target = Some(triple.as_str());
            }
            "--backend" => {
                i += 1;
                if let Some(b) = args.get(i) {
                    explicit_backend = Some(b.as_str());
                    backend = b.clone();
                } else {
                    eprintln!("error: `--backend` requires `cranelift` or `llvm`");
                    return ExitCode::FAILURE;
                }
            }
            "--release" => {
                backend = "llvm".to_string();
                release = true;
            }
            "--symbols" => keep_symbols = true,
            "--bin" => build_bin = true,
            "--lto=thin" => {
                lto = LtoMode::Thin;
                backend = "llvm".to_string();
            }
            "--lto=off" | "--lto=none" => lto = LtoMode::None,
            "--lto" => {
                i += 1;
                match args.get(i).map(String::as_str) {
                    Some("thin") => {
                        lto = LtoMode::Thin;
                        backend = "llvm".to_string();
                    }
                    Some("off" | "none") => lto = LtoMode::None,
                    _ => {
                        eprintln!("error: `--lto` requires `thin` or `off`");
                        return ExitCode::FAILURE;
                    }
                }
            }
            "--cache-dir" => {
                i += 1;
                if let Some(d) = args.get(i) {
                    cache_dir = Some(PathBuf::from(d));
                } else {
                    eprintln!("error: `--cache-dir` requires a directory path");
                    return ExitCode::FAILURE;
                }
            }
            "--sysroot" => {
                i += 1;
                if let Some(d) = args.get(i) {
                    cross_opts.sysroot = Some(PathBuf::from(d));
                } else {
                    eprintln!("error: `--sysroot` requires a directory path");
                    return ExitCode::FAILURE;
                }
            }
            "--runtime-archive" => {
                i += 1;
                if let Some(p) = args.get(i) {
                    cross_opts.runtime_archive = Some(PathBuf::from(p));
                } else {
                    eprintln!("error: `--runtime-archive` requires a runtime archive path");
                    return ExitCode::FAILURE;
                }
            }
            "--linker" => {
                i += 1;
                if let Some(p) = args.get(i) {
                    cross_opts.linker = Some(PathBuf::from(p));
                } else {
                    eprintln!("error: `--linker` requires a linker binary path");
                    return ExitCode::FAILURE;
                }
            }
            "--emit-ir" => emit_ir = true,
            "--emit-header" => {
                i += 1;
                let Some(p) = args.get(i) else {
                    eprintln!("error: `--emit-header` requires an output path");
                    return ExitCode::FAILURE;
                };
                emit_header = Some(PathBuf::from(p));
            }
            "--allow-unverified" => allow_unverified = true,
            "--json" => json = true,
            "--manifest" => {
                i += 1;
                if let Some(m) = args.get(i) {
                    paths.push(m.clone());
                } else {
                    eprintln!("error: `--manifest` requires a path to `trout.toml`");
                    return ExitCode::FAILURE;
                }
            }
            "-o" => {
                i += 1;
                out_path = args.get(i).map(PathBuf::from);
            }
            other => paths.push(other.to_string()),
        }
        i += 1;
    }

    let target = match requested_target.map_or_else(TargetProfile::host, TargetProfile::for_triple)
    {
        Ok(profile) => profile,
        Err(error) => {
            eprintln!("error: {error}");
            return ExitCode::FAILURE;
        }
    };
    if target == TargetProfile::WINDOWS_X64
        && lto == LtoMode::Thin
        && explicit_backend == Some("cranelift")
    {
        eprintln!("error: Windows ThinLTO requires --backend llvm");
        return ExitCode::FAILURE;
    }
    if build_bin && let Err(error) = target.require_linking() {
        eprintln!("error: {error}");
        return ExitCode::FAILURE;
    }
    match native::wasm_backend(target, explicit_backend) {
        Ok(Some(selected)) => backend = selected.to_owned(),
        Ok(None) => {}
        Err(error) => {
            eprintln!("error: {error}");
            return ExitCode::FAILURE;
        }
    }
    let is_foreign_target = TargetProfile::host().ok() != Some(target);
    let native_cross = if build_bin
        && !target.is_wasm()
        && (is_foreign_target
            || target == TargetProfile::WINDOWS_X64
            || cross_opts.sysroot.is_some()
            || cross_opts.runtime_archive.is_some()
            || cross_opts.linker.is_some())
    {
        match native::resolve_cross_target_link(target, &cross_opts, true) {
            Ok(cfg) => Some(cfg),
            Err(error) => {
                eprintln!("error: {error}");
                return ExitCode::FAILURE;
            }
        }
    } else {
        None
    };
    resolve_opts.cache_dir = cache_dir.clone();
    let mut db = match load_db_with_options(&paths, &resolve_opts) {
        Ok(db) => db,
        Err(e) => {
            eprintln!("error: {e}");
            return ExitCode::FAILURE;
        }
    };
    if let Some(cd) = cache_dir {
        db.set_disk_cache(Some(cd));
    }
    db.set_target(target);
    let files = db.files();
    let checked = db.check(CheckOptions {
        strict_verify: !allow_unverified,
    });
    if !checked.diagnostics.is_empty() {
        print_diagnostics(&db, &checked.diagnostics);
        return ExitCode::FAILURE;
    }

    let reports = verify_with_cache(&files, &mut db);
    if !allow_unverified && refuse_unproven(&db, &files, &reports, "emit verified build") {
        return ExitCode::FAILURE;
    }
    let proven = mir_proven_map(&reports);

    let phase_trace = std::env::var_os("TROUT_TRACE_CODEGEN_PHASES").is_some();
    let lower_start = Instant::now();
    let mir = match lower_project(&db, "trout_module", &files, &proven, None) {
        Ok(m) => m,
        Err(e) => {
            eprintln!("MIR lowering error: {}", e.message);
            return ExitCode::FAILURE;
        }
    };

    let lowering = lower_start.elapsed();
    if let Some(path) = &emit_header {
        let text = c_header::generate(&mir, &c_header::guard_for(path));
        if let Err(e) = fs::write(path, text) {
            eprintln!("error: cannot write header `{}`: {e}", path.display());
            return ExitCode::FAILURE;
        }
    }
    let mut main_ret = MirType::Unit;
    if build_bin && !target.is_freestanding_wasm() {
        let Some(main) = mir.functions.iter().find(|f| f.export_name == "trout_main") else {
            eprintln!("error: `trout build --bin` requires a `fn main()` entry point");
            return ExitCode::FAILURE;
        };
        if target.is_wasi() && !main.params.is_empty() {
            eprintln!("error: the WASI command entry point `fn main()` must take no arguments");
            return ExitCode::FAILURE;
        }
        main_ret = main.ret_ty;
    }
    let resolved_cross = if build_bin && target.is_wasm() {
        match native::resolve_cross_target_link(
            target,
            &cross_opts,
            native::requires_target_runtime(target, &mir),
        ) {
            Ok(cfg) => Some(cfg),
            Err(error) => {
                eprintln!("error: {error}");
                return ExitCode::FAILURE;
            }
        }
    } else {
        native_cross
    };

    if emit_ir && !build_bin && out_path.is_none() && backend == "llvm" {
        println!("{}", emit_llvm_ir_for_target(&mir, target));
        return ExitCode::SUCCESS;
    }

    let mut mir_fp = object_fingerprint(&mir);
    if target == TargetProfile::WINDOWS_X64 && db.disk_cache_dir().is_some() {
        // The database already keys by triple, backend and LTO mode. Invalidate
        // COFF/bitcode when the code generator changes, including a replaced Clang.
        mir_fp.push_str(env!("TROUT_BUILD_COMMIT"));
        if backend == "llvm" {
            let cc = trout_llvm::clang_binary();
            let version = match Command::new(&cc).arg("--version").output() {
                Ok(out) if out.status.success() => out.stdout,
                _ => {
                    eprintln!(
                        "error: cannot identify Clang at {cc:?}. Install LLVM or set TROUT_CC"
                    );
                    return ExitCode::FAILURE;
                }
            };
            mir_fp.push_str(&format!("{cc:?}{}", sha256_prefixed(&version)));
        }
    }
    let compile_start = Instant::now();
    let tmp = match trout_llvm::NativeScratch::create() {
        Ok(dir) => dir,
        Err(e) => {
            eprintln!("error creating native scratch directory: {e}");
            return ExitCode::FAILURE;
        }
    };

    let mut emitted_ir = String::new();
    let (obj_bytes, object_cache_hit) = match backend.as_str() {
        "cranelift" => {
            let res = db.query_object_for_target(target, "cranelift", "off", &mir_fp, || {
                compile_mir_to_object_for_target(&mir, target).map(|art| {
                    emitted_ir = art.clif_ir;
                    art.object_bytes
                })
            });
            match res {
                Ok(pair) => pair,
                Err(e) => {
                    eprintln!("{e}");
                    return ExitCode::FAILURE;
                }
            }
        }
        "llvm" => {
            let res = db.query_object_for_target(target, "llvm", lto.as_str(), &mir_fp, || {
                compile_llvm_for_target(&mir, &tmp, lto, target).map(|art| {
                    emitted_ir = art.llvm_ir;
                    art.object_bytes
                })
            });
            match res {
                Ok(pair) => pair,
                Err(e) => {
                    eprintln!("{e}");
                    return ExitCode::FAILURE;
                }
            }
        }
        other => {
            eprintln!("error: unknown backend `{other}` (expected `cranelift` or `llvm`)");
            return ExitCode::FAILURE;
        }
    };

    let codegen = compile_start.elapsed();
    if emit_ir {
        if emitted_ir.is_empty() && backend == "llvm" {
            emitted_ir = emit_llvm_ir_for_target(&mir, target);
        }
        if emitted_ir.is_empty() && backend == "cranelift" {
            match compile_mir_to_object_for_target(&mir, target) {
                Ok(art) => emitted_ir = art.clif_ir,
                Err(e) => {
                    eprintln!("{e}");
                    return ExitCode::FAILURE;
                }
            }
        }
        println!("{emitted_ir}");
    }

    if target == TargetProfile::WINDOWS_X64 && !build_bin && !emit_ir && out_path.is_none() {
        out_path = Some(PathBuf::from("a").with_extension(target.object_extension));
    }
    let link_start = Instant::now();
    let (artifact_kind, final_path_str, final_size) = if build_bin {
        let bin_out = out_path.unwrap_or_else(|| {
            if target.executable_extension.is_empty() {
                PathBuf::from("a.out")
            } else {
                PathBuf::from("a").with_extension(target.executable_extension)
            }
        });
        let opt_flag = if backend == "llvm" { "-O3" } else { "-O0" };
        if let Err(e) = native::link_program_for_target(
            main_ret,
            target,
            &obj_bytes,
            lto,
            opt_flag,
            release && !keep_symbols,
            &bin_out,
            &tmp,
            resolved_cross.as_ref(),
        ) {
            eprintln!("{e}");
            return ExitCode::FAILURE;
        }
        let sz = fs::metadata(&bin_out)
            .map(|m| m.len() as usize)
            .unwrap_or(0);
        ("binary", bin_out.display().to_string(), sz)
    } else if let Some(p) = out_path {
        if let Err(e) = fs::write(&p, &obj_bytes) {
            eprintln!("error writing `{}`: {e}", p.display());
            return ExitCode::FAILURE;
        }
        ("object", p.display().to_string(), obj_bytes.len())
    } else {
        ("object", String::new(), obj_bytes.len())
    };
    let compile_us = compile_start.elapsed().as_micros() as i128;
    if phase_trace {
        eprintln!(
            "codegen-phases lowering_us={} object_us={} link_or_write_us={}",
            lowering.as_micros(),
            codegen.as_micros(),
            link_start.elapsed().as_micros()
        );
    }

    if json {
        let mut obj = BTreeMap::new();
        obj.insert("backend".into(), JsonVal::Str(backend));
        obj.insert("lto".into(), JsonVal::Str(lto.as_str().into()));
        obj.insert("artifact_kind".into(), JsonVal::Str(artifact_kind.into()));
        obj.insert("output_path".into(), JsonVal::Str(final_path_str));
        obj.insert("size_bytes".into(), JsonVal::Int(final_size as i128));
        obj.insert(
            "functions".into(),
            JsonVal::Int(mir.functions.len() as i128),
        );
        obj.insert("compile_us".into(), JsonVal::Int(compile_us));
        obj.insert("object_cache_hit".into(), JsonVal::Bool(object_cache_hit));
        obj.insert(
            "disk_proof_hits".into(),
            JsonVal::Int(db.metrics.disk_proof_hits as i128),
        );
        println!("{}", JsonVal::Object(obj).to_pretty_string());
    } else if !final_path_str.is_empty() {
        eprintln!(
            "built {backend} (lto={}) {artifact_kind} `{final_path_str}` ({final_size} bytes, {compile_us}us, cache_hit={object_cache_hit})",
            lto.as_str()
        );
    } else if !emit_ir {
        println!(
            "compiled {} fn(s) via {backend} (lto={}, {final_size} bytes, {compile_us}us, cache_hit={object_cache_hit})",
            mir.functions.len(),
            lto.as_str()
        );
    }
    ExitCode::SUCCESS
}

struct ExecutionOptions {
    lto: LtoMode,
    backend: String,
    target: TargetProfile,
    cross: native::CrossBuildOptions,
    paths: Vec<String>,
    resolve: ResolveOptions,
    allow_unverified: bool,
    json: bool,
    seed: u64,
    trace: bool,
    /// What `trout run` passes to the program: everything after `--`.
    program_args: Vec<String>,
}

impl ExecutionOptions {
    fn parse(args: &[String], testing: bool) -> Result<Self, String> {
        let mut paths = Vec::new();
        let mut resolve = ResolveOptions {
            include_dev_deps: testing,
            ..ResolveOptions::default()
        };
        let mut cross = native::CrossBuildOptions::default();
        let mut triple = None;
        let mut explicit_backend = None;
        let mut backend = "cranelift";
        let mut lto = LtoMode::None;
        let mut allow_unverified = false;
        let mut json = false;
        let mut trace = false;
        let mut seed = 0xA1B2_C3D4;
        let mut program_args = Vec::new();
        let mut args = args.iter().map(String::as_str);
        while let Some(arg) = args.next() {
            if arg == "--" {
                let rest = args.map(str::to_owned);
                if testing {
                    paths.extend(rest);
                } else {
                    program_args.extend(rest);
                }
                break;
            }
            let mut value = |expected: &str| {
                args.next()
                    .ok_or_else(|| format!("`{arg}` requires {expected}"))
            };
            match arg {
                "--offline" => resolve.offline = true,
                "--locked" => resolve.locked = true,
                "--package" | "-p" => {
                    resolve.target_package = Some(value("a workspace member name")?.into())
                }
                "--manifest" => paths.push(value("a path to trout.toml")?.into()),
                "--target" => triple = Some(value("a target triple")?),
                "--sysroot" => cross.sysroot = Some(value("a directory")?.into()),
                "--runtime-archive" => {
                    cross.runtime_archive = Some(value("an archive path")?.into())
                }
                "--linker" => cross.linker = Some(value("a linker path")?.into()),
                "--backend" => {
                    backend = value("`cranelift` or `llvm`")?;
                    explicit_backend = Some(backend);
                }
                "--release" => backend = "llvm",
                "--lto=thin" => {
                    backend = "llvm";
                    lto = LtoMode::Thin;
                }
                "--allow-unverified" => allow_unverified = true,
                "--json" => json = true,
                "--trace" if testing => trace = true,
                "--seed" if testing => seed = parse_seed_u64(value("a u64 (decimal or 0x hex)")?)?,
                path => paths.push(path.to_string()),
            }
        }
        let target = triple.map_or_else(TargetProfile::host, TargetProfile::for_triple)?;
        target.require_linking()?;
        if lto == LtoMode::Thin && (target.is_wasm() || explicit_backend == Some("cranelift")) {
            return Err("ThinLTO requires the native LLVM backend".into());
        }
        if !target.is_wasm() && TargetProfile::host().ok() != Some(target) {
            return Err(format!(
                "cannot execute {} on this host; use trout build for a cross-compiled native binary",
                target.triple
            ));
        }
        backend = native::wasm_backend(target, explicit_backend)?.unwrap_or(backend);
        if !matches!(backend, "cranelift" | "llvm") {
            return Err(format!(
                "unknown backend `{backend}` (expected `cranelift` or `llvm`)"
            ));
        }
        Ok(Self {
            target,
            backend: backend.into(),
            lto,
            cross,
            paths,
            resolve,
            allow_unverified,
            json,
            seed,
            trace,
            program_args,
        })
    }

    fn compile(&self, mir: &trout_mir::MirModule, dir: &Path) -> Result<Vec<u8>, String> {
        if self.backend == "llvm" {
            compile_llvm_for_target(mir, dir, self.lto, self.target)
                .map(|a| a.object_bytes)
                .map_err(|e| e.to_string())
        } else {
            compile_mir_to_object(mir)
                .map(|a| a.object_bytes)
                .map_err(|e| e.to_string())
        }
    }

    fn link_config(
        &self,
        mir: &trout_mir::MirModule,
    ) -> Result<Option<native::ResolvedTargetLink>, String> {
        if self.target.is_wasm()
            || self.target == TargetProfile::WINDOWS_X64
            || self.cross.sysroot.is_some()
            || self.cross.runtime_archive.is_some()
            || self.cross.linker.is_some()
        {
            native::resolve_cross_target_link(
                self.target,
                &self.cross,
                native::requires_target_runtime(self.target, mir),
            )
            .map(Some)
        } else {
            Ok(None)
        }
    }
}

fn cmd_run(args: &[String]) -> ExitCode {
    let options = match ExecutionOptions::parse(args, false) {
        Ok(options) => options,
        Err(e) => {
            eprintln!("error: {e}");
            return ExitCode::FAILURE;
        }
    };
    let mut db = match load_db_with_options(&options.paths, &options.resolve) {
        Ok(db) => db,
        Err(e) => {
            eprintln!("error: {e}");
            return ExitCode::FAILURE;
        }
    };
    db.set_target(options.target);
    let files = db.files();
    let checked = db.check(CheckOptions {
        strict_verify: !options.allow_unverified,
    });
    if !checked.diagnostics.is_empty() {
        print_diagnostics(&db, &checked.diagnostics);
        return ExitCode::FAILURE;
    }

    let reports = verify_with_cache(&files, &mut db);
    if !options.allow_unverified && refuse_unproven(&db, &files, &reports, "run unverified program")
    {
        return ExitCode::FAILURE;
    }
    let proven = mir_proven_map(&reports);

    let mir = match lower_project(&db, "trout_run_mod", &files, &proven, None) {
        Ok(m) => m,
        Err(e) => {
            eprintln!("MIR lowering error: {}", e.message);
            return ExitCode::FAILURE;
        }
    };

    let Some(main_fn) = mir.functions.iter().find(|f| f.export_name == "trout_main") else {
        eprintln!("error: `trout run` requires a `fn main()` entry point");
        return ExitCode::FAILURE;
    };
    let main_ret_ty = main_fn.ret_ty;

    let tmp = match trout_llvm::NativeScratch::create() {
        Ok(dir) => dir,
        Err(e) => {
            eprintln!("error creating native scratch directory: {e}");
            return ExitCode::FAILURE;
        }
    };

    let compile_start = Instant::now();
    let target = options.target;
    let runner = if target.is_wasm() {
        if !main_fn.params.is_empty()
            || !matches!(main_ret_ty, MirType::Unit | MirType::I64 | MirType::Bool)
        {
            eprintln!("error: main must take no arguments and return unit or an integer exit code");
            return ExitCode::FAILURE;
        }
        match wasm_run::Runner::discover(target) {
            Ok(runner) => Some(runner),
            Err(e) => {
                eprintln!("error: {e}");
                return ExitCode::FAILURE;
            }
        }
    } else {
        None
    };
    if target.is_freestanding_wasm() && !options.program_args.is_empty() {
        eprintln!(
            "error: {} has no command line; run with --target wasm32-wasip1 to pass arguments",
            target.triple
        );
        return ExitCode::FAILURE;
    }
    let config = match options.link_config(&mir) {
        Ok(config) => config,
        Err(e) => {
            eprintln!("error: {e}");
            return ExitCode::FAILURE;
        }
    };
    let obj_bytes = match options.compile(&mir, &tmp) {
        Ok(bytes) => bytes,
        Err(e) => {
            eprintln!("{e}");
            return ExitCode::FAILURE;
        }
    };
    let bin_path = tmp
        .join("program")
        .with_extension(target.executable_extension);
    let opt_flag = if options.backend == "llvm" {
        "-O3"
    } else {
        "-O0"
    };
    if let Err(e) = native::link_program_for_target(
        main_ret_ty,
        target,
        &obj_bytes,
        options.lto,
        opt_flag,
        false,
        &bin_path,
        &tmp,
        config.as_ref(),
    ) {
        eprintln!("{e}");
        return ExitCode::FAILURE;
    }
    let compile_us = compile_start.elapsed().as_micros() as i128;

    let run_start = Instant::now();
    let program_args = &options.program_args;
    let exec = if options.json {
        match runner {
            Some(runner) => runner.execute(&bin_path, "main", program_args),
            None => Command::new(&bin_path).args(program_args).output(),
        }
    } else {
        // The program uses our own streams, so it can prompt, stream and drive a terminal.
        match runner {
            Some(runner) => runner.execute_inherited(&bin_path, "main", program_args),
            None => Command::new(&bin_path).args(program_args).status(),
        }
        .map(|status| std::process::Output {
            status,
            stdout: Vec::new(),
            stderr: Vec::new(),
        })
    };
    let run_us = run_start.elapsed().as_micros() as i128;

    let exec = match exec {
        Ok(o) => o,
        Err(e) => {
            eprintln!("error executing compiled Trout binary: {e}");
            return ExitCode::FAILURE;
        }
    };
    let exit_code = exec.status.code().unwrap_or(1);

    if options.json {
        let mut obj = BTreeMap::new();
        obj.insert("backend".into(), JsonVal::Str(options.backend));
        if target.is_wasm() {
            obj.insert("target".into(), JsonVal::Str(target.triple.into()));
        }
        obj.insert("exit_code".into(), JsonVal::Int(exit_code as i128));
        obj.insert("compile_us".into(), JsonVal::Int(compile_us));
        obj.insert("run_us".into(), JsonVal::Int(run_us));
        obj.insert(
            "stdout".into(),
            JsonVal::Str(String::from_utf8_lossy(&exec.stdout).into_owned()),
        );
        obj.insert(
            "stderr".into(),
            JsonVal::Str(String::from_utf8_lossy(&exec.stderr).into_owned()),
        );
        println!("{}", JsonVal::Object(obj).to_pretty_string());
    }

    ExitCode::from((exit_code & 0xFF) as u8)
}

fn parse_seed_u64(raw: &str) -> Result<u64, String> {
    let parsed = if let Some(hex) = raw.strip_prefix("0x").or_else(|| raw.strip_prefix("0X")) {
        u64::from_str_radix(&hex.replace('_', ""), 16)
    } else {
        raw.replace('_', "").parse::<u64>()
    };
    parsed.map_err(|e| format!("invalid `--seed` `{raw}`: {e}"))
}

fn cmd_test(args: &[String]) -> ExitCode {
    let options = match ExecutionOptions::parse(args, true) {
        Ok(options) => options,
        Err(e) => {
            eprintln!("error: {e}");
            return ExitCode::FAILURE;
        }
    };
    let target = options.target;
    let seed = options.seed;
    let trace = options.trace;
    let json = options.json;
    let mut db = match load_db_with_options(&options.paths, &options.resolve) {
        Ok(db) => db,
        Err(e) => {
            eprintln!("error: {e}");
            return ExitCode::FAILURE;
        }
    };
    db.set_target(options.target);
    let files = db.files();
    let checked = db.check(CheckOptions {
        strict_verify: !options.allow_unverified,
    });
    if !checked.diagnostics.is_empty() {
        print_diagnostics(&db, &checked.diagnostics);
        return ExitCode::FAILURE;
    }

    let reports = verify_with_cache(&files, &mut db);
    if !options.allow_unverified && refuse_unproven(&db, &files, &reports, "run tests") {
        return ExitCode::FAILURE;
    }
    let proven = mir_proven_map(&reports);

    // Discover `@test` and `@sim_test` functions across the workspace
    let mut unit_test_names: Vec<String> = Vec::new();
    let mut sim_test_names: Vec<String> = Vec::new();
    for f in db.root_files() {
        for item in &f.items {
            if let TopItemKind::Fn(decl) = &item.kind {
                if item.attrs.iter().any(|a| a.name == "test") {
                    unit_test_names.push(decl.sig.name.clone());
                }
                if item.attrs.iter().any(|a| a.name == "sim_test") {
                    sim_test_names.push(decl.sig.name.clone());
                }
            }
        }
    }

    if target.is_freestanding_wasm() && !sim_test_names.is_empty() {
        eprintln!(
            "error: @sim_test requires the WASI replay harness; use --target wasm32-wasip1 or run natively"
        );
        return ExitCode::FAILURE;
    }
    let backend = &options.backend;
    let total_tests = unit_test_names.len() + sim_test_names.len();
    if !json {
        println!("running {total_tests} test(s) [backend={backend}, seed=0x{seed:x}]");
    }

    let mut compile_us: i128 = 0;
    let mut passed = 0usize;
    let mut failed = 0usize;
    let mut results_json: Vec<JsonVal> = Vec::new();

    if total_tests > 0 {
        // Imported modules have tests of their own, which this run doesn't execute.
        let selected: BTreeSet<String> = unit_test_names
            .iter()
            .chain(&sim_test_names)
            .cloned()
            .collect();
        let mir = match lower_project(&db, "trout_test_mod", &files, &proven, Some(&selected)) {
            Ok(m) => m,
            Err(e) => {
                eprintln!("MIR lowering error: {}", e.message);
                return ExitCode::FAILURE;
            }
        };

        let mut test_entries: Vec<(String, String, MirType)> = Vec::new();
        for name in unit_test_names.iter().chain(&sim_test_names) {
            let export = format!("trout_{name}");
            let Some(mfn) = mir.functions.iter().find(|f| f.export_name == export) else {
                eprintln!("error: `@test fn {name}` could not be lowered to MIR");
                return ExitCode::FAILURE;
            };
            if !matches!(mfn.ret_ty, MirType::Unit | MirType::I64 | MirType::Bool)
                || !mfn.params.is_empty()
            {
                eprintln!(
                    "error: test function `{name}` must take no arguments and return unit or integer"
                );
                return ExitCode::FAILURE;
            }
            test_entries.push((name.clone(), export, mfn.ret_ty));
        }

        let tmp = match trout_llvm::NativeScratch::create() {
            Ok(dir) => dir,
            Err(e) => {
                eprintln!("error creating native scratch directory: {e}");
                return ExitCode::FAILURE;
            }
        };

        let compile_start = Instant::now();
        let runner = if target.is_wasm() {
            match wasm_run::Runner::discover(target) {
                Ok(runner) => Some(runner),
                Err(e) => {
                    eprintln!("error: {e}");
                    return ExitCode::FAILURE;
                }
            }
        } else {
            None
        };
        let config = match options.link_config(&mir) {
            Ok(cfg) => cfg,
            Err(e) => {
                eprintln!("error: {e}");
                return ExitCode::FAILURE;
            }
        };
        let obj_bytes = match options.compile(&mir, &tmp) {
            Ok(bytes) => bytes,
            Err(e) => {
                eprintln!("{e}");
                return ExitCode::FAILURE;
            }
        };

        let bin_path = tmp
            .join("test_runner")
            .with_extension(target.executable_extension);
        let opt_flag = if backend == "llvm" { "-O3" } else { "-O0" };
        let runner_c;
        let entry = if target.is_freestanding_wasm() {
            NativeEntry::None
        } else {
            runner_c = test_dispatcher(&test_entries, &sim_test_names, seed, trace);
            NativeEntry::C(&runner_c)
        };
        let link = match config {
            Some(cfg) => native::link_entry_for_target(
                entry,
                target,
                &obj_bytes,
                options.lto,
                opt_flag,
                false,
                &bin_path,
                &tmp,
                &cfg,
            ),
            None => native::link(
                entry,
                &obj_bytes,
                options.lto,
                opt_flag,
                false,
                &bin_path,
                &tmp,
            ),
        };
        if let Err(e) = link {
            eprintln!("{e}");
            return ExitCode::FAILURE;
        }
        compile_us = compile_start.elapsed().as_micros() as i128;

        for (idx, (name, _, _)) in test_entries.iter().enumerate() {
            let t0 = Instant::now();
            let exec = match &runner {
                Some(runner) => runner.execute(&bin_path, name, &[idx.to_string()]),
                None => Command::new(&bin_path).arg(idx.to_string()).output(),
            };
            let dur_us = t0.elapsed().as_micros() as i128;
            match exec {
                Ok(out) => {
                    let code = out.status.code().unwrap_or(1);
                    let ok = out.status.success();
                    let stdout_s = String::from_utf8_lossy(&out.stdout).to_string();
                    let stderr_s = String::from_utf8_lossy(&out.stderr).to_string();
                    if ok {
                        passed += 1;
                        if !json {
                            println!("  test {name} ... ok ({dur_us}us)");
                        }
                    } else {
                        failed += 1;
                        if !json {
                            println!("  test {name} ... FAILED (exit={code}, {dur_us}us)");
                            if !stderr_s.trim().is_empty() {
                                eprintln!("    {}", stderr_s.trim());
                            }
                        }
                    }
                    let mut entry = BTreeMap::new();
                    entry.insert("name".into(), JsonVal::Str(name.clone()));
                    let sim = sim_test_names.contains(name);
                    entry.insert(
                        "kind".into(),
                        JsonVal::Str(if sim { "sim" } else { "unit" }.into()),
                    );
                    entry.insert(
                        "status".into(),
                        JsonVal::Str(if ok { "pass" } else { "fail" }.into()),
                    );
                    if sim {
                        if trace {
                            let mut lines = stdout_s.lines().collect::<Vec<_>>();
                            lines.pop();
                            if !json {
                                for line in &lines {
                                    println!("    {line}");
                                }
                            }
                            entry.insert(
                                "trace".into(),
                                JsonVal::Array(
                                    lines.into_iter().map(|l| JsonVal::Str(l.into())).collect(),
                                ),
                            );
                        }
                        entry.insert("seed".into(), JsonVal::Str(format!("0x{seed:x}")));
                        let stats = stdout_s
                            .lines()
                            .last()
                            .and_then(|line| line.split_once(' '));
                        let elapsed = stats
                            .and_then(|(ms, _)| ms.parse::<u64>().ok())
                            .unwrap_or_default();
                        entry.insert(
                            "deterministic".into(),
                            JsonVal::Bool(stats.is_some_and(|(_, d)| d == "1")),
                        );
                        entry.insert("elapsed_virtual_ms".into(), JsonVal::Int(elapsed.into()));
                    } else {
                        entry.insert("exit_code".into(), JsonVal::Int(code as i128));
                        entry.insert("stdout".into(), JsonVal::Str(stdout_s));
                        entry.insert("stderr".into(), JsonVal::Str(stderr_s));
                    }
                    entry.insert("duration_us".into(), JsonVal::Int(dur_us));
                    results_json.push(JsonVal::Object(entry));
                }
                Err(e) => {
                    failed += 1;
                    if !json {
                        println!("  test {name} ... FAILED ({e})");
                    }
                    let mut entry = BTreeMap::new();
                    entry.insert("name".into(), JsonVal::Str(name.clone()));
                    let sim = sim_test_names.contains(name);
                    entry.insert(
                        "kind".into(),
                        JsonVal::Str(if sim { "sim" } else { "unit" }.into()),
                    );
                    entry.insert("status".into(), JsonVal::Str("fail".into()));
                    entry.insert("stderr".into(), JsonVal::Str(e.to_string()));
                    results_json.push(JsonVal::Object(entry));
                }
            }
        }
    }

    if json {
        let mut root = BTreeMap::new();
        root.insert("backend".into(), JsonVal::Str(options.backend));
        if target.is_wasm() {
            root.insert("target".into(), JsonVal::Str(target.triple.into()));
        }
        root.insert("seed".into(), JsonVal::Str(format!("0x{seed:x}")));
        root.insert("ok".into(), JsonVal::Bool(failed == 0));
        root.insert("passed".into(), JsonVal::Int(passed as i128));
        root.insert("failed".into(), JsonVal::Int(failed as i128));
        root.insert("compile_us".into(), JsonVal::Int(compile_us));
        root.insert("tests".into(), JsonVal::Array(results_json));
        println!("{}", JsonVal::Object(root).to_pretty_string());
    } else {
        println!(
            "test result: {}. {passed} passed; {failed} failed",
            if failed == 0 { "ok" } else { "FAILED" }
        );
    }

    if failed == 0 {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    }
}

fn test_dispatcher(
    test_entries: &[(String, String, MirType)],
    sim_test_names: &[String],
    seed: u64,
    trace: bool,
) -> String {
    // Generate a single C test dispatcher invoking `test_entries[idx]` via argv[1].
    let mut runner_c = String::from(include_str!("../../trout-rt-abi/include/trout_rt.h"));
    runner_c.push_str("\nextern int printf(const char *, ...);\nextern int atoi(const char *);\n");
    for (_, export, rty) in test_entries {
        let result_type = if *rty == MirType::Unit {
            "void"
        } else {
            "int64_t"
        };
        runner_c.push_str(&format!("extern {result_type} {export}(void);\n"));
    }
    for (idx, (name, export, rty)) in test_entries.iter().enumerate() {
        if sim_test_names.contains(name) {
            let body = if *rty == MirType::Unit {
                format!("{export}(); return 0;")
            } else {
                format!("return {export}();")
            };
            runner_c.push_str(&format!("static int64_t sim_{idx}(void) {{ {body} }}\n"));
        }
    }
    // Freestanding Clang skips the hosted rename of main(argc, argv). The
    // WASI CRT uses this symbol to fetch the command's arguments before calling it.
    runner_c.push_str("#if defined(__wasi__)\n#define main __main_argc_argv\n#endif\n");
    runner_c.push_str(
        "int main(int argc, char **argv) {\n\
               if (argc < 2) return 2;\n\
               int id = atoi(argv[1]);\n\
               switch (id) {\n",
    );
    for (idx, (name, export, rty)) in test_entries.iter().enumerate() {
        if sim_test_names.contains(name) {
            let print_trace = if trace {
                "trout_rt_print_sim_trace();"
            } else {
                ""
            };
            runner_c.push_str(&format!(
                    "    case {idx}: {{ TroutReplayResult r = trout_rt_sim_run(UINT64_C({seed}), sim_{idx}); {print_trace}\n\
                        printf(\"%llu %lld\\n\", (unsigned long long)r.elapsed_ms, (long long)r.deterministic);\n\
                        return r.passed ? 0 : 1; }}\n"
                ));
            continue;
        }
        match rty {
            MirType::Unit => {
                runner_c.push_str(&format!("    case {idx}: {export}(); return 0;\n"));
            }
            _ => {
                runner_c.push_str(&format!(
                    "    case {idx}: return (int)({export}() & 0xFF);\n"
                ));
            }
        }
    }
    runner_c.push_str("    default: return 3;\n  }\n}\n");

    runner_c
}

fn cmd_sim(args: &[String]) -> ExitCode {
    let mut seed: u64 = 0xA1B2_C3D4;
    let mut json = false;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--json" => json = true,
            "--seed" => {
                i += 1;
                let Some(raw) = args.get(i) else {
                    eprintln!("error: `--seed` requires a u64 (decimal or 0x hex)");
                    return ExitCode::FAILURE;
                };
                let parsed =
                    if let Some(hex) = raw.strip_prefix("0x").or_else(|| raw.strip_prefix("0X")) {
                        u64::from_str_radix(&hex.replace('_', ""), 16)
                    } else {
                        raw.replace('_', "").parse::<u64>()
                    };
                match parsed {
                    Ok(s) => seed = s,
                    Err(e) => {
                        eprintln!("error: invalid `--seed` `{raw}`: {e}");
                        return ExitCode::FAILURE;
                    }
                }
            }
            other => {
                eprintln!("error: unknown `trout sim` flag `{other}`");
                return ExitCode::FAILURE;
            }
        }
        i += 1;
    }

    let (_, trace_a) = run_canonical_planner_sim(seed);
    let (_, trace_b) = run_canonical_planner_sim(seed);
    let deterministic = trace_a == trace_b;

    if json {
        let mut root = BTreeMap::new();
        root.insert("deterministic".into(), JsonVal::Bool(deterministic));
        root.insert("trace".into(), trace_a.to_json());
        println!("{}", JsonVal::Object(root).to_pretty_string());
    } else {
        println!(
            "sim seed=0x{seed:x} deterministic={deterministic} elapsed={}ms retries={} cancel_acked={} reclaim_after_ack={} leaked_handles={} outcome={}",
            trace_a.elapsed_virtual_ms,
            trace_a.retried_count,
            trace_a.cancelled_acked,
            trace_a.reclaim_after_ack,
            trace_a.leaked_handles,
            trace_a.outcome
        );
    }

    if deterministic && trace_a.reclaim_after_ack && trace_a.leaked_handles == 0 {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    }
}

fn cmd_bench(args: &[String]) -> ExitCode {
    let mut iters: usize = 3;
    let mut json = false;
    let mut paths = Vec::new();
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--json" => json = true,
            "--iters" => {
                i += 1;
                if let Some(n) = args.get(i).and_then(|s| s.parse::<usize>().ok())
                    && n > 0
                {
                    iters = n;
                } else {
                    eprintln!("error: `--iters` requires a positive integer");
                    return ExitCode::FAILURE;
                }
            }
            "--manifest" => {
                i += 1;
                if let Some(m) = args.get(i) {
                    paths.push(m.clone());
                } else {
                    eprintln!("error: `--manifest` requires a path to `trout.toml`");
                    return ExitCode::FAILURE;
                }
            }
            other => paths.push(other.to_string()),
        }
        i += 1;
    }

    let db = match load_db(&paths) {
        Ok(db) => db,
        Err(e) => {
            eprintln!("error: {e}");
            return ExitCode::FAILURE;
        }
    };
    let files = db.files();
    let reports =
        verify_workspace_with_bindings(&files, &db.trust_modules, &db.policy, &db.proof_bindings());
    let proven = mir_proven_map(&reports);
    let mir = match lower_project(&db, "trout_bench", &files, &proven, None) {
        Ok(m) => m,
        Err(e) => {
            eprintln!("MIR error: {}", e.message);
            return ExitCode::FAILURE;
        }
    };

    let mut cl_us = Vec::with_capacity(iters);
    let mut ll_us = Vec::with_capacity(iters);
    let mut last_cl_obj = Vec::new();
    let mut last_ll_obj = Vec::new();
    let tmp = match trout_llvm::NativeScratch::create() {
        Ok(dir) => dir,
        Err(e) => {
            eprintln!("error creating native scratch directory: {e}");
            return ExitCode::FAILURE;
        }
    };

    for _ in 0..iters {
        match compile_mir_to_object(&mir) {
            Ok(a) => {
                cl_us.push(a.compile_time.as_micros() as i128);
                last_cl_obj = a.object_bytes;
            }
            Err(e) => {
                eprintln!("{e}");
                return ExitCode::FAILURE;
            }
        }
        match compile_mir_to_o3_object(&mir, &tmp) {
            Ok(a) => {
                ll_us.push(a.compile_time.as_micros() as i128);
                last_ll_obj = a.object_bytes;
            }
            Err(e) => {
                eprintln!("{e}");
                return ExitCode::FAILURE;
            }
        }
    }

    // If `trout_main` exists, also benchmark native execution throughput & verify backend parity!
    let mut runtime_bench: Option<(i128, i128, bool)> = None;
    if let Some(main_fn) = mir.functions.iter().find(|f| f.export_name == "trout_main") {
        let cl_bin = tmp
            .join("bench_cl")
            .with_extension(std::env::consts::EXE_EXTENSION);
        let ll_bin = tmp
            .join("bench_ll")
            .with_extension(std::env::consts::EXE_EXTENSION);
        for (obj, opt, bin) in [
            (&last_cl_obj, "-O0", &cl_bin),
            (&last_ll_obj, "-O3", &ll_bin),
        ] {
            if let Err(e) =
                native::link_program(main_fn.ret_ty, obj, LtoMode::None, opt, false, bin, &tmp)
            {
                eprintln!("{e}");
                return ExitCode::FAILURE;
            }
        }
        let mut cl_run_us = Vec::with_capacity(iters);
        let mut ll_run_us = Vec::with_capacity(iters);
        let mut parity_ok = true;
        let mut ref_out: Option<(Option<i32>, Vec<u8>)> = None;
        for _ in 0..iters {
            let t0 = Instant::now();
            let co = Command::new(&cl_bin).output();
            cl_run_us.push(t0.elapsed().as_micros() as i128);
            let t1 = Instant::now();
            let lo = Command::new(&ll_bin).output();
            ll_run_us.push(t1.elapsed().as_micros() as i128);
            match (co, lo) {
                (Ok(c), Ok(l)) => {
                    let c_pair = (c.status.code(), c.stdout);
                    let l_pair = (l.status.code(), l.stdout);
                    if c_pair != l_pair {
                        parity_ok = false;
                    }
                    if let Some(ref prev) = ref_out {
                        if prev != &c_pair {
                            parity_ok = false;
                        }
                    } else {
                        ref_out = Some(c_pair);
                    }
                }
                _ => parity_ok = false,
            }
        }
        cl_run_us.sort();
        ll_run_us.sort();
        runtime_bench = Some((
            cl_run_us[cl_run_us.len() / 2],
            ll_run_us[ll_run_us.len() / 2],
            parity_ok,
        ));
    }

    let cl_cold = cl_us[0];
    let ll_cold = ll_us[0];
    cl_us.sort();
    ll_us.sort();
    let cl_p50 = cl_us[cl_us.len() / 2];
    let ll_p50 = ll_us[ll_us.len() / 2];

    if json {
        let mut root = BTreeMap::new();
        root.insert(
            "functions".into(),
            JsonVal::Int(mir.functions.len() as i128),
        );
        root.insert("iterations".into(), JsonVal::Int(iters as i128));
        root.insert("cranelift_cold_us".into(), JsonVal::Int(cl_cold));
        root.insert("cranelift_p50_us".into(), JsonVal::Int(cl_p50));
        root.insert("llvm_o3_cold_us".into(), JsonVal::Int(ll_cold));
        root.insert("llvm_o3_p50_us".into(), JsonVal::Int(ll_p50));
        if let Some((cl_run, ll_run, parity_ok)) = runtime_bench {
            root.insert("cranelift_run_p50_us".into(), JsonVal::Int(cl_run));
            root.insert("llvm_o3_run_p50_us".into(), JsonVal::Int(ll_run));
            root.insert("parity_ok".into(), JsonVal::Bool(parity_ok));
        }
        println!("{}", JsonVal::Object(root).to_pretty_string());
    } else if let Some((cl_run, ll_run, parity_ok)) = runtime_bench {
        println!(
            "bench ({} fn, {} iters): compile cranelift cold={}us p50={}us | llvm-o3 cold={}us p50={}us || run p50 cranelift={}us | llvm-o3={}us (parity={parity_ok})",
            mir.functions.len(),
            iters,
            cl_cold,
            cl_p50,
            ll_cold,
            ll_p50,
            cl_run,
            ll_run
        );
    } else {
        println!(
            "bench ({} fn, {} iters): cranelift cold={}us p50={}us | llvm-o3 cold={}us p50={}us",
            mir.functions.len(),
            iters,
            cl_cold,
            cl_p50,
            ll_cold,
            ll_p50
        );
    }
    if let Some((_, _, false)) = runtime_bench {
        ExitCode::FAILURE
    } else {
        ExitCode::SUCCESS
    }
}

fn cmd_lsp() -> ExitCode {
    let stdin = io::stdin();
    let stdout = io::stdout();
    let mut reader = io::BufReader::new(stdin.lock());
    let mut writer = stdout.lock();
    if let Err(e) = trout_lsp::run_lsp(&mut reader, &mut writer) {
        eprintln!("trout-lsp error: {e}");
        return ExitCode::FAILURE;
    }
    ExitCode::SUCCESS
}

fn cmd_mcp() -> ExitCode {
    let stdin = io::stdin();
    let stdout = io::stdout();
    let mut reader = io::BufReader::new(stdin.lock());
    let mut writer = stdout.lock();
    if let Err(e) = trout_lsp::run_mcp(&mut reader, &mut writer) {
        eprintln!("trout-mcp error: {e}");
        return ExitCode::FAILURE;
    }
    ExitCode::SUCCESS
}

fn cmd_spec(args: &[String]) -> ExitCode {
    if args.first().map(String::as_str) != Some("lock") {
        eprintln!("usage: trout spec lock <files...> [-o trout.lock.spec]");
        return ExitCode::FAILURE;
    }
    let mut out_path: Option<String> = None;
    let mut target = None;
    let mut resolve_opts = ResolveOptions::default();
    let mut paths = Vec::new();
    let mut i = 1;
    while i < args.len() {
        if args[i] == "-o" {
            i += 1;
            out_path = args.get(i).cloned();
        } else if args[i] == "--target" {
            i += 1;
            target = Some(args.get(i).map_or("", String::as_str));
        } else if args[i] == "--offline" {
            resolve_opts.offline = true;
        } else if args[i] == "--locked" {
            resolve_opts.locked = true;
        } else if args[i] == "--package" || args[i] == "-p" {
            i += 1;
            resolve_opts.target_package = args.get(i).cloned();
        } else if args[i] == "--manifest" {
            i += 1;
            if let Some(m) = args.get(i) {
                paths.push(m.clone());
            }
        } else {
            paths.push(args[i].clone());
        }
        i += 1;
    }

    let db = match load_analysis_db(&paths, &resolve_opts, target) {
        Ok(db) => db,
        Err(e) => {
            eprintln!("error: {e}");
            return ExitCode::FAILURE;
        }
    };
    let files = db.files();
    let manifest = compute_spec_lock(&files, &db.trust_modules, &db.policy);
    let text = manifest.to_lockfile_text();
    if let Some(p) = out_path {
        if let Err(e) = trout_check::pkg::write_atomic(Path::new(&p), text.as_bytes()) {
            eprintln!("error writing `{p}`: {e}");
            return ExitCode::FAILURE;
        }
        println!(
            "wrote transitive spec lock to {p} ({})",
            manifest.manifest_hash
        );
    } else {
        print!("{text}");
    }
    ExitCode::SUCCESS
}

fn cmd_query(args: &[String]) -> ExitCode {
    let Some(sub) = args.first().map(String::as_str) else {
        eprintln!(
            "usage: trout query <surface|modules|declaration|references|implementations|proof|effects|layout|trust-audit> [--module PATH] [--symbol PATH] [--json] <files...>"
        );
        return ExitCode::FAILURE;
    };
    let mut module = None;
    let mut symbol = None;
    let mut json = false;
    let mut target = None;
    let mut resolve_opts = ResolveOptions::default();
    let mut paths = Vec::new();
    let mut qi = 1;
    while qi < args.len() {
        if matches!(args[qi].as_str(), "--module" | "--symbol") {
            let flag = &args[qi];
            qi += 1;
            let Some(value) = args.get(qi).filter(|v| !v.starts_with('-')) else {
                eprintln!("Q0401: {flag} requires a selector");
                return ExitCode::FAILURE;
            };
            let dest = if flag == "--module" {
                &mut module
            } else {
                &mut symbol
            };
            if dest.replace(value.as_str()).is_some() {
                eprintln!("Q0401: duplicate {flag}");
                return ExitCode::FAILURE;
            }
        } else if args[qi] == "--json" {
            json = true;
        } else if args[qi] == "--target" {
            qi += 1;
            target = Some(args.get(qi).map_or("", String::as_str));
        } else if args[qi] == "--offline" {
            resolve_opts.offline = true;
        } else if args[qi] == "--locked" {
            resolve_opts.locked = true;
        } else if args[qi] == "--package" || args[qi] == "-p" {
            qi += 1;
            resolve_opts.target_package = args.get(qi).cloned();
        } else if args[qi] == "--manifest" {
            qi += 1;
            if let Some(m) = args.get(qi) {
                paths.push(m.clone());
            }
        } else {
            paths.push(args[qi].clone());
        }
        qi += 1;
    }
    let db = match load_analysis_db(&paths, &resolve_opts, target) {
        Ok(db) => db,
        Err(e) => {
            eprintln!("error: {e}");
            return ExitCode::FAILURE;
        }
    };
    if module.is_some()
        || symbol.is_some()
        || matches!(
            sub,
            "modules" | "declaration" | "references" | "implementations"
        )
    {
        match db.query_namespace(sub, module, symbol) {
            Ok(value) => {
                if json {
                    println!("{}", value.to_pretty_string());
                } else if let JsonVal::Object(obj) = &value
                    && let JsonVal::Array(rows) = &obj["results"]
                {
                    for row in rows {
                        println!("{}", row.to_pretty_string());
                    }
                }
                return ExitCode::SUCCESS;
            }
            Err(err) => {
                eprintln!("{err}");
                return ExitCode::FAILURE;
            }
        }
    }
    let files = db.files();
    let checked = db.check(CheckOptions {
        strict_verify: false,
    });

    match sub {
        "surface" => {
            if let Some(error) = checked.diagnostics.iter().find(|d| d.code == "E0150") {
                eprintln!("error: {}", error.message);
                return ExitCode::FAILURE;
            }
            if json {
                let arr: Vec<JsonVal> = checked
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
                        o.insert(
                            "contracts".into(),
                            JsonVal::Array(s.contracts.iter().cloned().map(JsonVal::Str).collect()),
                        );
                        JsonVal::Object(o)
                    })
                    .collect();
                println!("{}", JsonVal::Array(arr).to_pretty_string());
            } else {
                for s in &checked.surface {
                    println!("{} :: {}", s.qualified_name, s.signature_summary);
                    for c in &s.contracts {
                        println!("  {c}");
                    }
                }
            }
            ExitCode::SUCCESS
        }
        "proof" => {
            let reports = verify_workspace_with_bindings(
                &files,
                &db.trust_modules,
                &db.policy,
                &db.proof_bindings(),
            );
            if json {
                let arr: Vec<JsonVal> = reports.iter().map(report_to_json).collect();
                println!("{}", JsonVal::Array(arr).to_pretty_string());
            } else {
                for r in &reports {
                    println!("{} -> {}", r.symbol, format_verify_status(r));
                }
                let summary = VerificationSummary::from_reports(&reports);
                println!("{}", format_verify_summary(&summary));
            }
            ExitCode::SUCCESS
        }
        "effects" => {
            if json {
                let mut obj = BTreeMap::new();
                for (sym, effs) in &checked.effect_map {
                    obj.insert(
                        sym.clone(),
                        JsonVal::Array(effs.iter().cloned().map(JsonVal::Str).collect()),
                    );
                }
                println!("{}", JsonVal::Object(obj).to_pretty_string());
            } else {
                for (sym, effs) in &checked.effect_map {
                    println!("{sym}: [{}]", effs.join(", "));
                }
            }
            ExitCode::SUCCESS
        }
        "layout" => {
            let mut obj = BTreeMap::new();
            let mut structs = BTreeMap::new();
            let requested: std::collections::BTreeSet<_> = db
                .root_files()
                .flat_map(|f| &f.items)
                .filter_map(|item| match &item.kind {
                    TopItemKind::Struct(s) => Some(&s.name),
                    _ => None,
                })
                .collect();
            let layouts: Vec<_> = checked
                .struct_layouts
                .iter()
                .filter(|(name, _)| !name.starts_with("std__") || requested.contains(*name))
                .map(|(name, layout)| (trout_check::pkg::display_pkg_symbol(name, None), layout))
                .collect();
            let mut counts = BTreeMap::new();
            for (path, _) in &layouts {
                *counts
                    .entry(path.rsplit("::").next().unwrap())
                    .or_insert(0usize) += 1;
            }
            for (path, l) in &layouts {
                let leaf = path.rsplit("::").next().unwrap();
                let name = if counts[leaf] == 1 { leaf } else { path };
                let mut s = BTreeMap::new();
                s.insert("size".into(), JsonVal::Int(l.size as i128));
                s.insert("align".into(), JsonVal::Int(l.align as i128));
                structs.insert(name.to_owned(), JsonVal::Object(s));
            }
            let mut frames = BTreeMap::new();
            for (name, f) in &checked.async_frames {
                let mut fr = BTreeMap::new();
                fr.insert("total_size".into(), JsonVal::Int(f.total_size as i128));
                fr.insert("align".into(), JsonVal::Int(f.align as i128));
                frames.insert(name.clone(), JsonVal::Object(fr));
            }
            obj.insert("structs".into(), JsonVal::Object(structs));
            obj.insert("async_frames".into(), JsonVal::Object(frames));
            println!("{}", JsonVal::Object(obj).to_pretty_string());
            ExitCode::SUCCESS
        }
        "trust-audit" => {
            let arr: Vec<JsonVal> = checked
                .trust_audit
                .iter()
                .map(|t| {
                    let mut o = BTreeMap::new();
                    o.insert("symbol".into(), JsonVal::Str(t.symbol.clone()));
                    o.insert("kind".into(), JsonVal::Str(t.kind.clone()));
                    o.insert("detail".into(), JsonVal::Str(t.detail.clone()));
                    JsonVal::Object(o)
                })
                .collect();
            println!("{}", JsonVal::Array(arr).to_pretty_string());
            ExitCode::SUCCESS
        }
        other => {
            eprintln!("error: unknown query kind `{other}`");
            ExitCode::FAILURE
        }
    }
}

/// The proven map handed to MIR lowering: a function is `true` only when nothing in it is
/// left to a runtime check, so code generation never assumes a runtime-checked index is safe.
/// Persist the selected declaration and instance independently of the source spelling.
fn object_fingerprint(mir: &trout_mir::MirModule) -> String {
    let mut hash = trout_core::Sha256::new();
    fn frame(hash: &mut trout_core::Sha256, bytes: &[u8]) {
        hash.update(&(bytes.len() as u64).to_le_bytes());
        hash.update(bytes);
    }
    hash.update(b"trout-mir-object-v1\0");
    frame(&mut hash, mir.name.as_bytes());
    hash.update(&mir.pool_slice_overhead.to_le_bytes());
    hash.update(&(mir.functions.len() as u64).to_le_bytes());
    for function in &mir.functions {
        frame(&mut hash, format!("{function:?}").as_bytes());
        if let Some(origin) = mir.origins.get(function.export_name.as_str()) {
            frame(&mut hash, &origin.id.encode());
            hash.update(&(origin.reads.len() as u64).to_le_bytes());
            for read in &origin.reads {
                frame(&mut hash, &read.encode());
            }
        } else {
            frame(&mut hash, &[]);
        }
    }
    frame(&mut hash, format!("{:?}", mir.extern_fns).as_bytes());
    format!("sha256:{}", hash.finalize_hex())
}

fn lower_project(
    db: &TroutDb,
    name: &str,
    files: &[trout_syntax::SourceFile],
    proven: &BTreeMap<String, bool>,
    tests: Option<&BTreeSet<String>>,
) -> Result<trout_mir::MirModule, trout_mir::LowerError> {
    let mut mir = match tests {
        Some(selected) => lower_to_mir_with_selected_tests(name, files, proven, selected),
        None => lower_to_mir(name, files, proven),
    }
    .map_err(|mut e| {
        if let Some(location) = e.at.and_then(|(file, span)| db.location(file, span)) {
            e.message = format!("{location}: {}", e.message);
        }
        e
    })?;
    mir.bind_origins(db.codegen_bindings().map_err(trout_mir::LowerError::new)?);
    Ok(mir)
}

fn mir_proven_map(reports: &[VerificationReport]) -> BTreeMap<String, bool> {
    reports
        .iter()
        .map(|r| (r.symbol.clone(), r.fully_proven()))
        .collect()
}

fn format_verify_status(r: &VerificationReport) -> String {
    let total = r.total_obligations();
    let noun = if total == 1 {
        "obligation"
    } else {
        "obligations"
    };
    match &r.overall {
        ProofStatus::Proven { .. } if !r.has_obligations() => "checked (0 obligations)".to_string(),
        ProofStatus::Proven { .. } => match r.runtime_checked_obligations() {
            0 => format!("proven ({total} {noun})"),
            k => format!("proven ({total} {noun}, {k} runtime-checked)"),
        },
        ProofStatus::Refuted { .. } => {
            let failed = r.refuted_obligations();
            if failed == total {
                format!("refuted ({total} {noun})")
            } else {
                format!("refuted ({failed}/{total} {noun})")
            }
        }
        ProofStatus::Unknown { .. } => {
            let unk = r.unknown_obligations();
            if unk == total {
                format!("unknown ({total} {noun})")
            } else {
                format!("unknown ({unk}/{total} {noun})")
            }
        }
    }
}

fn package_counts_to_json(c: &PackageProofCounts) -> JsonVal {
    let mut o = BTreeMap::new();
    o.insert("package".into(), JsonVal::Str(c.package.clone()));
    for (key, n) in [
        ("obligations", c.obligations),
        ("proven", c.proven),
        ("refuted", c.refuted),
        ("unknown", c.unknown),
        ("trust_exempt", c.trust_exempt),
    ] {
        o.insert(key.into(), JsonVal::Int(n as i128));
    }
    JsonVal::Object(o)
}

/// One line per package, or none when there is a single package with nothing trust-exempt,
/// which keeps the output of a plain project unchanged.
fn format_package_counts(counts: &[PackageProofCounts]) -> Vec<String> {
    if counts.len() <= 1 && counts.iter().all(|c| c.trust_exempt == 0) {
        return Vec::new();
    }
    counts
        .iter()
        .map(|c| {
            let name = if c.package.is_empty() {
                "(root)"
            } else {
                &c.package
            };
            format!(
                "{name}: {}/{} proven, {} trust-exempt",
                c.proven, c.obligations, c.trust_exempt
            )
        })
        .collect()
}

fn format_verify_summary(summary: &VerificationSummary) -> String {
    let with_noun = if summary.symbols_with_obligations == 1 {
        "symbol"
    } else {
        "symbols"
    };
    let without_noun = if summary.symbols_without_obligations == 1 {
        "symbol"
    } else {
        "symbols"
    };
    format!(
        "summary: {} {with_noun} with obligations ({} proven, {} refuted, {} unknown), {} {without_noun} with 0 obligations",
        summary.symbols_with_obligations,
        summary.proven_symbols,
        summary.refuted_symbols,
        summary.unknown_symbols,
        summary.symbols_without_obligations,
    )
}

fn report_to_json(r: &VerificationReport) -> JsonVal {
    let mut obj = BTreeMap::new();
    obj.insert("symbol".into(), JsonVal::Str(r.symbol.clone()));
    obj.insert("status".into(), JsonVal::Str(r.overall.tag().into()));
    obj.insert(
        "obligation_count".into(),
        JsonVal::Int(r.total_obligations() as i128),
    );
    if r.runtime_checked_obligations() > 0 {
        obj.insert(
            "runtime_checked_count".into(),
            JsonVal::Int(r.runtime_checked_obligations() as i128),
        );
    }
    obj.insert("has_obligations".into(), JsonVal::Bool(r.has_obligations()));
    obj.insert(
        "spec_closure_hash".into(),
        JsonVal::Str(r.spec_closure_hash.clone()),
    );
    match &r.overall {
        ProofStatus::Proven { cert: Some(cert) } => {
            obj.insert("cert_hash".into(), JsonVal::Str(cert.hash.clone()));
            obj.insert("tier".into(), JsonVal::Str(cert.tier.as_str().into()));
            obj.insert("cache_key".into(), JsonVal::Str(cert.cache_key.clone()));
        }
        ProofStatus::Proven { cert: None } => {
            obj.insert("tier".into(), JsonVal::Str("none".into()));
        }
        ProofStatus::Refuted { counterexample } => {
            let mut ce = BTreeMap::new();
            ce.insert("validated".into(), JsonVal::Bool(counterexample.validated));
            ce.insert(
                "inputs".into(),
                JsonVal::Object(
                    counterexample
                        .inputs
                        .iter()
                        .map(|(k, v)| (k.clone(), JsonVal::Str(v.clone())))
                        .collect(),
                ),
            );
            ce.insert(
                "observed".into(),
                JsonVal::Object(
                    counterexample
                        .observed
                        .iter()
                        .map(|(k, v)| (k.clone(), JsonVal::Str(v.clone())))
                        .collect(),
                ),
            );
            ce.insert(
                "expected".into(),
                JsonVal::Object(
                    counterexample
                        .expected
                        .iter()
                        .map(|(k, v)| (k.clone(), JsonVal::Str(v.clone())))
                        .collect(),
                ),
            );
            obj.insert("counterexample".into(), JsonVal::Object(ce));
        }
        ProofStatus::Unknown { reason, detail } => {
            obj.insert("reason".into(), JsonVal::Str(reason.as_str().into()));
            obj.insert("detail".into(), JsonVal::Str(detail.clone()));
        }
    }
    obj.insert(
        "obligations".into(),
        JsonVal::Array(
            r.obligations
                .iter()
                .map(|o| {
                    let mut ob = BTreeMap::new();
                    ob.insert("code".into(), JsonVal::Str(o.code.into()));
                    ob.insert("kind".into(), JsonVal::Str(o.kind.into()));
                    ob.insert("status".into(), JsonVal::Str(o.status.tag().into()));
                    ob.insert("message".into(), JsonVal::Str(o.message.clone()));
                    if o.is_runtime_checked() {
                        ob.insert("runtime_checked".into(), JsonVal::Bool(true));
                    }
                    JsonVal::Object(ob)
                })
                .collect(),
        ),
    );
    JsonVal::Object(obj)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn execution_options_stop_parsing_at_operand_delimiter() {
        let args = [
            "--backend",
            "llvm",
            "--",
            "--linker",
            "attacker-linker",
            "--allow-unverified",
            "main.tr",
        ]
        .map(str::to_owned);

        // `run` hands them to the program; `test` reads them as source files.
        for testing in [false, true] {
            let options = ExecutionOptions::parse(&args, testing).unwrap();

            assert_eq!(options.backend, "llvm");
            assert!(options.cross.linker.is_none());
            assert!(!options.allow_unverified);
            let (operands, unused) = if testing {
                (options.paths, options.program_args)
            } else {
                (options.program_args, options.paths)
            };
            assert_eq!(operands, args[3..]);
            assert!(unused.is_empty());
        }
    }

    #[test]
    fn package_counts_print_only_for_several_packages_or_exemptions() {
        let counts = |package: &str, trust_exempt: usize| PackageProofCounts {
            package: package.into(),
            obligations: 3,
            proven: 2,
            unknown: 1,
            trust_exempt,
            ..PackageProofCounts::default()
        };
        assert!(format_package_counts(&[counts("", 0)]).is_empty());
        assert_eq!(
            format_package_counts(&[counts("", 1)]),
            ["(root): 2/3 proven, 1 trust-exempt"]
        );
        assert_eq!(
            format_package_counts(&[counts("app", 0), counts("dep", 0)]),
            [
                "app: 2/3 proven, 0 trust-exempt",
                "dep: 2/3 proven, 0 trust-exempt"
            ]
        );
    }

    #[test]
    fn mir_proven_map_excludes_runtime_checked() {
        let ob = |kind: &'static str| trout_verify::ObligationResult {
            code: "V0104",
            kind,
            message: String::new(),
            span: Default::default(),
            contract_span: None,
            status: ProofStatus::Proven { cert: None },
        };
        let report = |symbol: &str, obligations| VerificationReport {
            symbol: symbol.into(),
            spec_closure_hash: String::new(),
            obligations,
            overall: ProofStatus::Proven { cert: None },
            spec_gap: None,
            package: String::new(),
        };
        let reports = [
            report("checked", vec![ob(trout_verify::RUNTIME_CHECKED_KIND)]),
            report("full", vec![ob("index_bounds")]),
        ];
        let map = mir_proven_map(&reports);
        assert_eq!(map.get("checked"), Some(&false));
        assert_eq!(map.get("full"), Some(&true));
    }
}
