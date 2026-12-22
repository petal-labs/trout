//! Trout CLI (`trout`): formatter, static checker, formal verifier, spec lock, and semantic introspection.

mod spec_lock;

use std::collections::BTreeMap;
use std::env;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode};
use std::time::Instant;
use trout_check::{CheckOptions, compute_spec_lock, resolve_project, verify_against_baseline};
use trout_cranelift::compile_mir_to_object;
use trout_db::TroutDb;
use trout_kernel::{JsonVal, ProofStatus, sha256_prefixed};
use trout_llvm::{
    LtoMode, compile_mir_to_o3_object, compile_mir_to_o3_object_with_lto, emit_llvm_ir,
    link_native_executable,
};
use trout_mir::{MirType, lower_to_mir, lower_to_mir_with_tests};
use trout_runtime::run_canonical_planner_sim;
use trout_syntax::{
    ast::{ImplMemberKind, TopItemKind},
    format_file, parse_source,
};
use trout_verify::{VerificationReport, verify_workspace};

fn main() -> ExitCode {
    let args: Vec<String> = env::args().skip(1).collect();
    if args.is_empty() || args[0] == "-h" || args[0] == "--help" {
        print_usage();
        return ExitCode::SUCCESS;
    }

    match args[0].as_str() {
        "new" => cmd_new(&args[1..]),
        "init" => cmd_init(&args[1..]),
        "fmt" => cmd_fmt(&args[1..]),
        "check" => cmd_check(&args[1..]),
        "verify" => cmd_verify(&args[1..]),
        "build" => cmd_build(&args[1..]),
        "run" => cmd_run(&args[1..]),
        "test" => cmd_test(&args[1..]),
        "sim" => cmd_sim(&args[1..]),
        "bench" => cmd_bench(&args[1..]),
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
        "trout 0.1.0 — Trout Agentic-First Systems Language Toolchain\n\n\
         USAGE:\n\
         \x20 trout new <name> [--json]\n\
         \x20 trout init [dir] [--json]\n\
         \x20 trout fmt [--check] <files...>\n\
         \x20 trout check [--json] [--strict] [--manifest trout.toml | <files...>]\n\
         \x20 trout verify [--json] [--strict] [--rlimit N] [--cache-dir DIR] [--lock-baseline FILE] [--manifest trout.toml | <files...>]\n\
         \x20 trout build [--backend cranelift|llvm] [--release] [--lto thin|off] [--bin] [--emit-ir] [--cache-dir DIR] [--allow-unverified] [--json] [-o OUT] [--manifest trout.toml | <files...>]\n\
         \x20 trout run [--backend cranelift|llvm] [--release] [--allow-unverified] [--json] [--manifest trout.toml | <files...>]\n\
         \x20 trout test [--backend cranelift|llvm] [--release] [--seed U64] [--allow-unverified] [--json] [--manifest trout.toml | <files...>]\n\
         \x20 trout sim [--seed U64] [--json]\n\
         \x20 trout bench [--iters N] [--json] [--manifest trout.toml | <files...>]\n\
         \x20 trout spec lock [--manifest trout.toml | <files...>] [-o trout.lock.spec]\n\
         \x20 trout query <surface|proof|effects|layout|trust-audit> [--json] [--manifest trout.toml | <files...>]\n\
         \x20 trout lsp\n\
         \x20 trout mcp"
    );
}

fn input_manifest(paths: &[String]) -> Option<PathBuf> {
    let [input] = paths else { return None };
    let path = Path::new(input);
    if path.is_dir() {
        Some(path.join("trout.toml"))
    } else {
        (path.file_name()? == "trout.toml").then(|| path.to_owned())
    }
}

fn load_db(paths: &[String]) -> Result<TroutDb, String> {
    if paths.is_empty() {
        return Err("no input `.tr` files or `trout.toml` manifest provided".to_string());
    }
    if let Some(manifest) = input_manifest(paths) {
        let proj = resolve_project(&manifest).map_err(|e| e.to_string())?;
        let mut db = TroutDb::new();
        db.policy = proj.manifest.verifier_policy();
        db.trust_modules = proj.manifest.trust_modules;
        for (fp, src, _) in proj.files {
            db.set_file(fp.display().to_string(), src)?;
        }
        return Ok(db);
    }
    let mut db = TroutDb::new();
    for p in paths {
        let src = fs::read_to_string(p).map_err(|e| format!("failed to read `{p}`: {e}"))?;
        db.set_file(p.clone(), src)?;
    }
    Ok(db)
}

fn cmd_fmt(args: &[String]) -> ExitCode {
    let mut check_only = false;
    let mut paths = Vec::new();
    for a in args {
        if a == "--check" {
            check_only = true;
        } else {
            paths.push(a.clone());
        }
    }
    if paths.is_empty() {
        eprintln!("error: `trout fmt` requires at least one file");
        return ExitCode::FAILURE;
    }

    let mut needs_fmt = false;
    for p in &paths {
        let src = match fs::read_to_string(p) {
            Ok(s) => s,
            Err(e) => {
                eprintln!("error reading `{p}`: {e}");
                return ExitCode::FAILURE;
            }
        };
        let ast = match parse_source(&src) {
            Ok(a) => a,
            Err(e) => {
                eprintln!("parse error in `{p}` ({}): {}", e.code, e.message);
                return ExitCode::FAILURE;
            }
        };
        let formatted = format_file(&ast);
        if formatted != src {
            if check_only {
                eprintln!("unformatted: {p}");
                needs_fmt = true;
            } else if let Err(e) = fs::write(p, formatted) {
                eprintln!("error writing `{p}`: {e}");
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

fn cmd_check(args: &[String]) -> ExitCode {
    let mut json = false;
    let mut strict = true;
    let mut paths = Vec::new();
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--json" => json = true,
            "--no-strict" => strict = false,
            "--strict" => strict = true,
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
    let out = db.check(CheckOptions {
        strict_verify: strict,
    });

    if json {
        let arr: Vec<JsonVal> = out
            .diagnostics
            .iter()
            .map(|d| {
                let mut obj = BTreeMap::new();
                obj.insert("code".into(), JsonVal::Str(d.code.into()));
                obj.insert("severity".into(), JsonVal::Str(d.severity.into()));
                obj.insert("symbol".into(), JsonVal::Str(d.symbol.clone()));
                obj.insert("message".into(), JsonVal::Str(d.message.clone()));
                JsonVal::Object(obj)
            })
            .collect();
        println!("{}", JsonVal::Array(arr).to_pretty_string());
    } else if out.diagnostics.is_empty() {
        println!("check passed: 0 diagnostics");
    } else {
        for d in &out.diagnostics {
            eprintln!("{} [{}] {}: {}", d.severity, d.code, d.symbol, d.message);
        }
    }

    if out.diagnostics.is_empty() {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    }
}

fn verify_with_cache(db: &mut TroutDb) -> Vec<VerificationReport> {
    let files = db.files();
    if db.disk_cache_dir().is_some() {
        let ws_fp = db.workspace_fingerprint();
        let lock = compute_spec_lock(&files, &db.trust_modules, &db.policy);
        let mut expected_syms: Vec<(String, String)> = Vec::new();
        for f in &files {
            for item in &f.items {
                if item
                    .attrs
                    .iter()
                    .any(|a| a.name == "unverified" || a.name == "sim_test" || a.name == "test")
                {
                    continue;
                }
                match &item.kind {
                    TopItemKind::Fn(decl) => {
                        expected_syms.push((decl.sig.name.clone(), lock.manifest_hash.clone()));
                    }
                    TopItemKind::Impl(imp) => {
                        let sp = imp.path.display_str();
                        let sh = lock
                            .spec_closures
                            .get(&sp)
                            .cloned()
                            .unwrap_or_else(|| lock.manifest_hash.clone());
                        for m in &imp.members {
                            if m.attrs.iter().any(|a| a.name == "unverified") {
                                continue;
                            }
                            if let ImplMemberKind::Fn(decl) = &m.kind {
                                expected_syms
                                    .push((format!("{sp}::{}", decl.sig.name), sh.clone()));
                            }
                        }
                    }
                    _ => {}
                }
            }
        }
        if !expected_syms.is_empty() {
            let mut cached_reports = Vec::with_capacity(expected_syms.len());
            let mut all_hit = true;
            for (sym, shash) in &expected_syms {
                if let Some(status) = db.load_cached_verified_symbol(sym, shash, &ws_fp) {
                    cached_reports.push(VerificationReport {
                        symbol: sym.clone(),
                        spec_closure_hash: shash.clone(),
                        obligations: Vec::new(),
                        overall: status,
                    });
                } else {
                    all_hit = false;
                    break;
                }
            }
            if all_hit {
                return cached_reports;
            }
        }
        let reports = verify_workspace(&files, &db.trust_modules, &db.policy);
        for r in &reports {
            db.store_cached_verified_symbol(&r.symbol, &r.spec_closure_hash, &ws_fp, &r.overall);
        }
        return reports;
    }
    verify_workspace(&files, &db.trust_modules, &db.policy)
}

fn scaffold_project(dir: &Path, pkg_name: &str, require_new_dir: bool, json: bool) -> ExitCode {
    let manifest_path = dir.join("trout.toml");
    let src_dir = dir.join("src");
    let main_path = src_dir.join("main.tr");
    let gitignore_path = dir.join(".gitignore");

    if require_new_dir {
        if dir.exists() && fs::read_dir(dir).is_ok_and(|mut it| it.next().is_some()) {
            eprintln!(
                "error: target directory `{}` already exists and is not empty",
                dir.display()
            );
            return ExitCode::FAILURE;
        }
    } else if manifest_path.exists() || main_path.exists() {
        eprintln!(
            "error: `{}` already contains a Trout project (`trout.toml` or `src/main.tr`)",
            dir.display()
        );
        return ExitCode::FAILURE;
    }

    let manifest_text = format!(
        "[package]\n\
         name = \"{pkg_name}\"\n\
         version = \"0.1.0\"\n\
         entry = \"src/main.tr\"\n\n\
         [verify]\n\
         rlimit = 100000\n\
         strict = true\n\n\
         [trust]\n\
         modules = []\n"
    );

    let raw_main = format!(
        "// {pkg_name} — scaffolded with `trout` v0.1.0\n\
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
         fn sim_smoke() {{\n\
             assert(true)\n\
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
    );
    let formatted_main = match parse_source(&raw_main) {
        Ok(ast) => format_file(&ast),
        Err(e) => {
            eprintln!("internal scaffold format error: {}", e.message);
            return ExitCode::FAILURE;
        }
    };
    let gitignore_text = ".trout-cache/\ntarget/\n*.o\n";

    if let Err(e) = fs::create_dir_all(&src_dir)
        .and_then(|_| fs::write(&manifest_path, manifest_text))
        .and_then(|_| fs::write(&main_path, formatted_main))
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
        obj.insert("root".into(), JsonVal::Str(dir.display().to_string()));
        obj.insert(
            "files".into(),
            JsonVal::Array(vec![
                JsonVal::Str(manifest_path.display().to_string()),
                JsonVal::Str(main_path.display().to_string()),
                JsonVal::Str(gitignore_path.display().to_string()),
            ]),
        );
        println!("{}", JsonVal::Object(obj).to_pretty_string());
    } else {
        println!("created Trout project `{pkg_name}` in {}", dir.display());
        println!(
            "  next: trout verify --manifest {}",
            manifest_path.display()
        );
        println!("  next: trout test --manifest {}", manifest_path.display());
        println!("  next: trout run --manifest {}", manifest_path.display());
    }
    ExitCode::SUCCESS
}

fn cmd_new(args: &[String]) -> ExitCode {
    let mut json = false;
    let mut target: Option<String> = None;
    for a in args {
        if a == "--json" {
            json = true;
        } else if target.is_none() {
            target = Some(a.clone());
        } else {
            eprintln!("error: unexpected argument `{a}` for `trout new`");
            return ExitCode::FAILURE;
        }
    }
    let Some(t) = target else {
        eprintln!("usage: trout new <name> [--json]");
        return ExitCode::FAILURE;
    };
    let dir = PathBuf::from(&t);
    let pkg_name = dir
        .file_name()
        .and_then(|n| n.to_str())
        .filter(|s| !s.is_empty())
        .unwrap_or("trout_app");
    scaffold_project(&dir, pkg_name, true, json)
}

fn cmd_init(args: &[String]) -> ExitCode {
    let mut json = false;
    let mut target: Option<String> = None;
    for a in args {
        if a == "--json" {
            json = true;
        } else if target.is_none() {
            target = Some(a.clone());
        } else {
            eprintln!("error: unexpected argument `{a}` for `trout init`");
            return ExitCode::FAILURE;
        }
    }
    let dir = target
        .map(PathBuf::from)
        .unwrap_or_else(|| env::current_dir().unwrap_or_else(|_| PathBuf::from(".")));
    let pkg_name = dir
        .file_name()
        .and_then(|n| n.to_str())
        .filter(|s| !s.is_empty())
        .unwrap_or("trout_app");
    scaffold_project(&dir, pkg_name, false, json)
}

fn cmd_verify(args: &[String]) -> ExitCode {
    let mut json = false;
    let mut strict = true;
    let mut rlimit_override: Option<u64> = None;
    let mut lock_baseline: Option<String> = None;
    let mut cache_dir: Option<PathBuf> = None;
    let mut paths = Vec::new();

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--json" => json = true,
            "--strict" => strict = true,
            "--no-strict" => strict = false,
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
            other => paths.push(other.to_string()),
        }
        i += 1;
    }

    let mut db = match load_db(&paths) {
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

    // 2. Static semantic checks via TroutDb
    let checked = db.check(CheckOptions {
        strict_verify: strict,
    });

    // 3. Formal verification (with persistent disk proof cache when `--cache-dir` is enabled)
    let reports = verify_with_cache(&mut db);

    let all_ok = lock_violations.is_empty()
        && checked.diagnostics.is_empty()
        && reports.iter().all(|r| r.overall.is_proven());

    if json {
        let mut root = BTreeMap::new();
        root.insert("verified".into(), JsonVal::Bool(all_ok));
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
                r.overall.tag(),
                r.spec_closure_hash
            );
            for ob in &r.obligations {
                if !ob.status.is_proven() {
                    eprintln!("  [{}] {}: {}", ob.code, ob.kind, ob.message);
                }
            }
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
    let mut lto = LtoMode::None;
    let mut build_bin = false;
    let mut emit_ir = false;
    let mut allow_unverified = false;
    let mut json = false;
    let mut cache_dir: Option<PathBuf> = None;
    let mut out_path: Option<PathBuf> = None;
    let mut paths = Vec::new();

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--backend" => {
                i += 1;
                if let Some(b) = args.get(i) {
                    backend = b.clone();
                } else {
                    eprintln!("error: `--backend` requires `cranelift` or `llvm`");
                    return ExitCode::FAILURE;
                }
            }
            "--release" => backend = "llvm".to_string(),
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
            "--emit-ir" => emit_ir = true,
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

    let mut db = match load_db(&paths) {
        Ok(db) => db,
        Err(e) => {
            eprintln!("error: {e}");
            return ExitCode::FAILURE;
        }
    };
    if let Some(cd) = cache_dir {
        db.set_disk_cache(Some(cd));
    }
    let files = db.files();
    let checked = db.check(CheckOptions {
        strict_verify: !allow_unverified,
    });
    if !checked.diagnostics.is_empty() {
        for d in &checked.diagnostics {
            eprintln!("error [{}] {}: {}", d.code, d.symbol, d.message);
        }
        return ExitCode::FAILURE;
    }

    let reports = verify_with_cache(&mut db);
    let mut proven = BTreeMap::new();
    for r in &reports {
        if !r.overall.is_proven() && !allow_unverified {
            eprintln!(
                "error: refusing to emit verified build — `{}` is `{}`",
                r.symbol,
                r.overall.tag()
            );
            return ExitCode::FAILURE;
        }
        proven.insert(r.symbol.clone(), r.overall.is_proven());
    }

    let mir = match lower_to_mir("trout_module", &files, &proven) {
        Ok(m) => m,
        Err(e) => {
            eprintln!("MIR lowering error: {}", e.message);
            return ExitCode::FAILURE;
        }
    };

    if emit_ir && !build_bin && out_path.is_none() && backend == "llvm" {
        println!("{}", emit_llvm_ir(&mir));
        return ExitCode::SUCCESS;
    }

    let mir_fp = sha256_prefixed(format!("{mir:?}").as_bytes());
    let compile_start = Instant::now();
    let unique = format!(
        "trout_build_{}_{}",
        std::process::id(),
        Instant::now().elapsed().as_nanos()
    );
    let tmp = env::temp_dir().join(unique);
    let _ = fs::create_dir_all(&tmp);

    let mut emitted_ir = String::new();
    let (obj_bytes, object_cache_hit) = match backend.as_str() {
        "cranelift" => {
            let res = db.query_object("cranelift", "off", &mir_fp, || {
                compile_mir_to_object(&mir).map(|art| {
                    emitted_ir = art.clif_ir;
                    art.object_bytes
                })
            });
            match res {
                Ok(pair) => pair,
                Err(e) => {
                    eprintln!("{e}");
                    let _ = fs::remove_dir_all(&tmp);
                    return ExitCode::FAILURE;
                }
            }
        }
        "llvm" => {
            let res = db.query_object("llvm", lto.as_str(), &mir_fp, || {
                compile_mir_to_o3_object_with_lto(&mir, &tmp, lto).map(|art| {
                    emitted_ir = art.llvm_ir;
                    art.object_bytes
                })
            });
            match res {
                Ok(pair) => pair,
                Err(e) => {
                    eprintln!("{e}");
                    let _ = fs::remove_dir_all(&tmp);
                    return ExitCode::FAILURE;
                }
            }
        }
        other => {
            eprintln!("error: unknown backend `{other}` (expected `cranelift` or `llvm`)");
            let _ = fs::remove_dir_all(&tmp);
            return ExitCode::FAILURE;
        }
    };

    if emit_ir {
        if emitted_ir.is_empty() && backend == "llvm" {
            emitted_ir = emit_llvm_ir(&mir);
        }
        println!("{emitted_ir}");
    }

    let (artifact_kind, final_path_str, final_size) = if build_bin {
        let Some(main_fn) = mir.functions.iter().find(|f| f.export_name == "trout_main") else {
            eprintln!("error: `trout build --bin` requires a `fn main()` entry point");
            let _ = fs::remove_dir_all(&tmp);
            return ExitCode::FAILURE;
        };
        let rt_helpers = runtime_shim_helpers();
        let shim_c = match main_fn.ret_ty {
            MirType::Unit => format!(
                "{rt_helpers}\nextern void trout_main(void);\nint main(void) {{ trout_main(); return 0; }}\n"
            ),
            MirType::I64 | MirType::Bool => format!(
                "{rt_helpers}\nextern int64_t trout_main(void);\nint main(void) {{ int64_t r = trout_main(); return (int)(r & 0xFF); }}\n"
            ),
            _ => {
                eprintln!("error: `main` must return unit or integer exit code");
                let _ = fs::remove_dir_all(&tmp);
                return ExitCode::FAILURE;
            }
        };
        let bin_out = out_path.unwrap_or_else(|| PathBuf::from("a.out"));
        let opt_flag = if backend == "llvm" { "-O3" } else { "-O0" };
        if let Err(e) = link_native_executable(&shim_c, &obj_bytes, lto, opt_flag, &bin_out, &tmp) {
            eprintln!("{e}");
            let _ = fs::remove_dir_all(&tmp);
            return ExitCode::FAILURE;
        }
        let sz = fs::metadata(&bin_out)
            .map(|m| m.len() as usize)
            .unwrap_or(0);
        ("binary", bin_out.display().to_string(), sz)
    } else if let Some(p) = out_path {
        if let Err(e) = fs::write(&p, &obj_bytes) {
            eprintln!("error writing `{}`: {e}", p.display());
            let _ = fs::remove_dir_all(&tmp);
            return ExitCode::FAILURE;
        }
        ("object", p.display().to_string(), obj_bytes.len())
    } else {
        ("object", String::new(), obj_bytes.len())
    };
    let _ = fs::remove_dir_all(&tmp);
    let compile_us = compile_start.elapsed().as_micros() as i128;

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

fn cmd_run(args: &[String]) -> ExitCode {
    let mut backend = "cranelift".to_string();
    let mut allow_unverified = false;
    let mut json = false;
    let mut paths = Vec::new();

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--backend" => {
                i += 1;
                if let Some(b) = args.get(i) {
                    backend = b.clone();
                } else {
                    eprintln!("error: `--backend` requires `cranelift` or `llvm`");
                    return ExitCode::FAILURE;
                }
            }
            "--release" => backend = "llvm".to_string(),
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
    let checked = db.check(CheckOptions {
        strict_verify: !allow_unverified,
    });
    if !checked.diagnostics.is_empty() {
        for d in &checked.diagnostics {
            eprintln!("error [{}] {}: {}", d.code, d.symbol, d.message);
        }
        return ExitCode::FAILURE;
    }

    let reports = verify_workspace(&files, &db.trust_modules, &db.policy);
    let mut proven = BTreeMap::new();
    for r in &reports {
        if !r.overall.is_proven() && !allow_unverified {
            eprintln!(
                "error: refusing to run unverified program — `{}` is `{}`",
                r.symbol,
                r.overall.tag()
            );
            return ExitCode::FAILURE;
        }
        proven.insert(r.symbol.clone(), r.overall.is_proven());
    }

    let mir = match lower_to_mir("trout_run_mod", &files, &proven) {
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

    let unique = format!(
        "trout_run_{}_{}",
        std::process::id(),
        Instant::now().elapsed().as_nanos()
    );
    let tmp = env::temp_dir().join(unique);
    let _ = fs::remove_dir_all(&tmp);
    if let Err(e) = fs::create_dir_all(&tmp) {
        eprintln!("error creating temp dir: {e}");
        return ExitCode::FAILURE;
    }

    let compile_start = Instant::now();
    let obj_bytes = match backend.as_str() {
        "cranelift" => match compile_mir_to_object(&mir) {
            Ok(a) => a.object_bytes,
            Err(e) => {
                eprintln!("{e}");
                let _ = fs::remove_dir_all(&tmp);
                return ExitCode::FAILURE;
            }
        },
        "llvm" => match compile_mir_to_o3_object(&mir, &tmp) {
            Ok(a) => a.object_bytes,
            Err(e) => {
                eprintln!("{e}");
                let _ = fs::remove_dir_all(&tmp);
                return ExitCode::FAILURE;
            }
        },
        other => {
            eprintln!("error: unknown backend `{other}` (expected `cranelift` or `llvm`)");
            let _ = fs::remove_dir_all(&tmp);
            return ExitCode::FAILURE;
        }
    };

    let rt_helpers = runtime_shim_helpers();
    let shim_c = match main_ret_ty {
        MirType::Unit => format!(
            "{rt_helpers}\nextern void trout_main(void);\nint main(void) {{ trout_main(); return 0; }}\n"
        ),
        MirType::I64 | MirType::Bool => format!(
            "{rt_helpers}\nextern int64_t trout_main(void);\nint main(void) {{ int64_t r = trout_main(); return (int)(r & 0xFF); }}\n"
        ),
        _ => {
            eprintln!("error: `main` must return unit or integer exit code");
            let _ = fs::remove_dir_all(&tmp);
            return ExitCode::FAILURE;
        }
    };

    let obj_path = tmp.join("program.o");
    let shim_path = tmp.join("shim.c");
    let bin_path = tmp.join("program");
    if let Err(e) = fs::write(&obj_path, &obj_bytes).and_then(|_| fs::write(&shim_path, shim_c)) {
        eprintln!("error staging native build artifacts: {e}");
        let _ = fs::remove_dir_all(&tmp);
        return ExitCode::FAILURE;
    }

    let opt_flag = if backend == "llvm" { "-O3" } else { "-O0" };
    let link = Command::new("clang")
        .args([
            opt_flag,
            shim_path.to_str().unwrap(),
            obj_path.to_str().unwrap(),
            "-o",
            bin_path.to_str().unwrap(),
        ])
        .output();
    let link = match link {
        Ok(o) => o,
        Err(e) => {
            eprintln!("error invoking native linker `clang`: {e}");
            let _ = fs::remove_dir_all(&tmp);
            return ExitCode::FAILURE;
        }
    };
    if !link.status.success() {
        eprintln!(
            "native link failed: {}",
            String::from_utf8_lossy(&link.stderr)
        );
        let _ = fs::remove_dir_all(&tmp);
        return ExitCode::FAILURE;
    }
    let compile_us = compile_start.elapsed().as_micros() as i128;

    let run_start = Instant::now();
    let exec = Command::new(&bin_path).output();
    let run_us = run_start.elapsed().as_micros() as i128;
    let _ = fs::remove_dir_all(&tmp);

    let exec = match exec {
        Ok(o) => o,
        Err(e) => {
            eprintln!("error executing compiled Trout binary: {e}");
            return ExitCode::FAILURE;
        }
    };
    let exit_code = exec.status.code().unwrap_or(1);
    let stdout_str = String::from_utf8_lossy(&exec.stdout).to_string();
    let stderr_str = String::from_utf8_lossy(&exec.stderr).to_string();

    if json {
        let mut obj = BTreeMap::new();
        obj.insert("backend".into(), JsonVal::Str(backend));
        obj.insert("exit_code".into(), JsonVal::Int(exit_code as i128));
        obj.insert("compile_us".into(), JsonVal::Int(compile_us));
        obj.insert("run_us".into(), JsonVal::Int(run_us));
        obj.insert("stdout".into(), JsonVal::Str(stdout_str));
        obj.insert("stderr".into(), JsonVal::Str(stderr_str));
        println!("{}", JsonVal::Object(obj).to_pretty_string());
    } else {
        print!("{stdout_str}");
        if !stderr_str.is_empty() {
            eprint!("{stderr_str}");
        }
    }

    ExitCode::from((exit_code & 0xFF) as u8)
}

fn runtime_shim_helpers() -> &'static str {
    "#include <stdint.h>\n\
     #include <stdio.h>\n\
     #include <stdlib.h>\n\
     void trout_rt_print_i64(int64_t v) { printf(\"%lld\\n\", (long long)v); }\n\
     void trout_rt_print_f64(double v) { printf(\"%.6g\\n\", v); }\n\
     void trout_rt_print_str(const char *s) { printf(\"%s\\n\", s); }\n\
     void trout_rt_print_bytes(const int64_t *p, int64_t n) {\n\
       for (int64_t i = 0; i < n; ++i) { putchar((int)(p[i] & 0xFF)); }\n\
       putchar('\\n');\n\
     }\n\
     void trout_rt_trap(int64_t code) {\n\
       const char *reason = \"runtime trap\";\n\
       if (code == 100) reason = \"assertion failed\";\n\
       else if (code == 101) reason = \"FFI precondition (req) violated\";\n\
       else if (code == 102) reason = \"FFI postcondition (ens) violated\";\n\
       else if (code == 103) reason = \"invalid dyn Spec tag\";\n\
       else if (code == 104) reason = \"stack pool exhausted (Box allocation)\";\n\
       fprintf(stderr, \"trout trap (%lld): %s\\n\", (long long)code, reason);\n\
       fflush(stderr);\n\
       exit((int)(code & 0xFF));\n\
     }\n"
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
    let mut backend = "cranelift".to_string();
    let mut seed: u64 = 0xA1B2_C3D4;
    let mut allow_unverified = false;
    let mut json = false;
    let mut paths = Vec::new();

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--backend" => {
                i += 1;
                if let Some(b) = args.get(i) {
                    backend = b.clone();
                } else {
                    eprintln!("error: `--backend` requires `cranelift` or `llvm`");
                    return ExitCode::FAILURE;
                }
            }
            "--release" => backend = "llvm".to_string(),
            "--allow-unverified" => allow_unverified = true,
            "--json" => json = true,
            "--seed" => {
                i += 1;
                let Some(raw) = args.get(i) else {
                    eprintln!("error: `--seed` requires a u64 (decimal or 0x hex)");
                    return ExitCode::FAILURE;
                };
                match parse_seed_u64(raw) {
                    Ok(s) => seed = s,
                    Err(e) => {
                        eprintln!("error: {e}");
                        return ExitCode::FAILURE;
                    }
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
    let checked = db.check(CheckOptions {
        strict_verify: !allow_unverified,
    });
    if !checked.diagnostics.is_empty() {
        for d in &checked.diagnostics {
            eprintln!("error [{}] {}: {}", d.code, d.symbol, d.message);
        }
        return ExitCode::FAILURE;
    }

    let reports = verify_workspace(&files, &db.trust_modules, &db.policy);
    let mut proven = BTreeMap::new();
    for r in &reports {
        if !r.overall.is_proven() && !allow_unverified {
            eprintln!(
                "error: refusing to run tests — `{}` is `{}`",
                r.symbol,
                r.overall.tag()
            );
            return ExitCode::FAILURE;
        }
        proven.insert(r.symbol.clone(), r.overall.is_proven());
    }

    // Discover `@test` and `@sim_test` functions across the workspace
    let mut unit_test_names: Vec<String> = Vec::new();
    let mut sim_test_names: Vec<String> = Vec::new();
    for f in &files {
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

    let total_tests = unit_test_names.len() + sim_test_names.len();
    if !json {
        println!("running {total_tests} test(s) [backend={backend}, seed=0x{seed:x}]");
    }

    let mut compile_us: i128 = 0;
    let mut passed = 0usize;
    let mut failed = 0usize;
    let mut results_json: Vec<JsonVal> = Vec::new();

    if !unit_test_names.is_empty() {
        let mir = match lower_to_mir_with_tests("trout_test_mod", &files, &proven) {
            Ok(m) => m,
            Err(e) => {
                eprintln!("MIR lowering error: {}", e.message);
                return ExitCode::FAILURE;
            }
        };

        let mut test_entries: Vec<(String, String, MirType)> = Vec::new();
        for name in &unit_test_names {
            let export = format!("trout_{name}");
            let Some(mfn) = mir.functions.iter().find(|f| f.export_name == export) else {
                eprintln!("error: `@test fn {name}` could not be lowered to MIR");
                return ExitCode::FAILURE;
            };
            test_entries.push((name.clone(), export, mfn.ret_ty));
        }

        let unique = format!(
            "trout_test_{}_{}",
            std::process::id(),
            Instant::now().elapsed().as_nanos()
        );
        let tmp = env::temp_dir().join(unique);
        let _ = fs::remove_dir_all(&tmp);
        if let Err(e) = fs::create_dir_all(&tmp) {
            eprintln!("error creating temp dir: {e}");
            return ExitCode::FAILURE;
        }

        let compile_start = Instant::now();
        let obj_bytes = match backend.as_str() {
            "cranelift" => match compile_mir_to_object(&mir) {
                Ok(a) => a.object_bytes,
                Err(e) => {
                    eprintln!("{e}");
                    let _ = fs::remove_dir_all(&tmp);
                    return ExitCode::FAILURE;
                }
            },
            "llvm" => match compile_mir_to_o3_object(&mir, &tmp) {
                Ok(a) => a.object_bytes,
                Err(e) => {
                    eprintln!("{e}");
                    let _ = fs::remove_dir_all(&tmp);
                    return ExitCode::FAILURE;
                }
            },
            other => {
                eprintln!("error: unknown backend `{other}` (expected `cranelift` or `llvm`)");
                let _ = fs::remove_dir_all(&tmp);
                return ExitCode::FAILURE;
            }
        };

        // Generate a single C test dispatcher invoking `test_entries[idx]` via argv[1].
        let mut runner_c = String::from(runtime_shim_helpers());
        for (_, export, rty) in &test_entries {
            match rty {
                MirType::Unit => runner_c.push_str(&format!("extern void {export}(void);\n")),
                MirType::I64 | MirType::Bool => {
                    runner_c.push_str(&format!("extern int64_t {export}(void);\n"))
                }
                _ => {
                    eprintln!("error: `@test` function `{export}` must return unit or integer");
                    let _ = fs::remove_dir_all(&tmp);
                    return ExitCode::FAILURE;
                }
            }
        }
        runner_c.push_str(
            "int main(int argc, char **argv) {\n\
               if (argc < 2) return 2;\n\
               int id = atoi(argv[1]);\n\
               switch (id) {\n",
        );
        for (idx, (_, export, rty)) in test_entries.iter().enumerate() {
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

        let obj_path = tmp.join("tests.o");
        let c_path = tmp.join("test_runner.c");
        let bin_path = tmp.join("test_runner");
        if let Err(e) = fs::write(&obj_path, &obj_bytes).and_then(|_| fs::write(&c_path, &runner_c))
        {
            eprintln!("error staging native test artifacts: {e}");
            let _ = fs::remove_dir_all(&tmp);
            return ExitCode::FAILURE;
        }

        let opt_flag = if backend == "llvm" { "-O3" } else { "-O0" };
        let link = Command::new("clang")
            .args([
                opt_flag,
                c_path.to_str().unwrap(),
                obj_path.to_str().unwrap(),
                "-o",
                bin_path.to_str().unwrap(),
            ])
            .output();
        match link {
            Ok(o) if o.status.success() => {}
            Ok(o) => {
                eprintln!(
                    "native test link failed: {}",
                    String::from_utf8_lossy(&o.stderr)
                );
                let _ = fs::remove_dir_all(&tmp);
                return ExitCode::FAILURE;
            }
            Err(e) => {
                eprintln!("error invoking native linker `clang`: {e}");
                let _ = fs::remove_dir_all(&tmp);
                return ExitCode::FAILURE;
            }
        }
        compile_us = compile_start.elapsed().as_micros() as i128;

        for (idx, (name, _, _)) in test_entries.iter().enumerate() {
            let t0 = Instant::now();
            let exec = Command::new(&bin_path).arg(idx.to_string()).output();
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
                    entry.insert("kind".into(), JsonVal::Str("unit".into()));
                    entry.insert(
                        "status".into(),
                        JsonVal::Str(if ok { "pass" } else { "fail" }.into()),
                    );
                    entry.insert("exit_code".into(), JsonVal::Int(code as i128));
                    entry.insert("duration_us".into(), JsonVal::Int(dur_us));
                    entry.insert("stdout".into(), JsonVal::Str(stdout_s));
                    entry.insert("stderr".into(), JsonVal::Str(stderr_s));
                    results_json.push(JsonVal::Object(entry));
                }
                Err(e) => {
                    failed += 1;
                    if !json {
                        println!("  test {name} ... FAILED ({e})");
                    }
                    let mut entry = BTreeMap::new();
                    entry.insert("name".into(), JsonVal::Str(name.clone()));
                    entry.insert("kind".into(), JsonVal::Str("unit".into()));
                    entry.insert("status".into(), JsonVal::Str("fail".into()));
                    entry.insert("stderr".into(), JsonVal::Str(e.to_string()));
                    results_json.push(JsonVal::Object(entry));
                }
            }
        }
        let _ = fs::remove_dir_all(&tmp);
    }

    // Run deterministic `@sim_test` cases via `SimRuntime::seeded(seed)` (twice to prove determinism)
    for name in &sim_test_names {
        let t0 = Instant::now();
        let (_, trace_a) = run_canonical_planner_sim(seed);
        let (_, trace_b) = run_canonical_planner_sim(seed);
        let dur_us = t0.elapsed().as_micros() as i128;
        let deterministic = trace_a == trace_b;
        let ok = deterministic && trace_a.reclaim_after_ack && trace_a.leaked_handles == 0;
        if ok {
            passed += 1;
            if !json {
                println!(
                    "  sim_test {name} ... ok (seed=0x{seed:x}, deterministic={deterministic}, elapsed={}ms, {dur_us}us)",
                    trace_a.elapsed_virtual_ms
                );
            }
        } else {
            failed += 1;
            if !json {
                println!(
                    "  sim_test {name} ... FAILED (seed=0x{seed:x}, deterministic={deterministic}, leaked={})",
                    trace_a.leaked_handles
                );
            }
        }
        let mut entry = BTreeMap::new();
        entry.insert("name".into(), JsonVal::Str(name.clone()));
        entry.insert("kind".into(), JsonVal::Str("sim".into()));
        entry.insert(
            "status".into(),
            JsonVal::Str(if ok { "pass" } else { "fail" }.into()),
        );
        entry.insert("seed".into(), JsonVal::Str(format!("0x{seed:x}")));
        entry.insert("deterministic".into(), JsonVal::Bool(deterministic));
        entry.insert(
            "elapsed_virtual_ms".into(),
            JsonVal::Int(trace_a.elapsed_virtual_ms as i128),
        );
        entry.insert("duration_us".into(), JsonVal::Int(dur_us));
        results_json.push(JsonVal::Object(entry));
    }

    if json {
        let mut root = BTreeMap::new();
        root.insert("backend".into(), JsonVal::Str(backend));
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
    let reports = verify_workspace(&files, &db.trust_modules, &db.policy);
    let mut proven = BTreeMap::new();
    for r in &reports {
        proven.insert(r.symbol.clone(), r.overall.is_proven());
    }
    let mir = match lower_to_mir("trout_bench", &files, &proven) {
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
    let tmp = env::temp_dir().join(format!(
        "trout_bench_{}_{}",
        std::process::id(),
        Instant::now().elapsed().as_nanos()
    ));
    let _ = fs::create_dir_all(&tmp);

    for _ in 0..iters {
        match compile_mir_to_object(&mir) {
            Ok(a) => {
                cl_us.push(a.compile_time.as_micros() as i128);
                last_cl_obj = a.object_bytes;
            }
            Err(e) => {
                eprintln!("{e}");
                let _ = fs::remove_dir_all(&tmp);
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
                let _ = fs::remove_dir_all(&tmp);
                return ExitCode::FAILURE;
            }
        }
    }

    // If `trout_main` exists, also benchmark native execution throughput & verify backend parity!
    let mut runtime_bench: Option<(i128, i128, bool)> = None;
    if let Some(main_fn) = mir.functions.iter().find(|f| f.export_name == "trout_main") {
        let rt_helpers = runtime_shim_helpers();
        let shim_c = match main_fn.ret_ty {
            MirType::Unit => Some(format!(
                "{rt_helpers}\nextern void trout_main(void);\nint main(void) {{ trout_main(); return 0; }}\n"
            )),
            MirType::I64 | MirType::Bool => Some(format!(
                "{rt_helpers}\nextern int64_t trout_main(void);\nint main(void) {{ int64_t r = trout_main(); return (int)(r & 0xFF); }}\n"
            )),
            _ => None,
        };
        if let Some(shim) = shim_c {
            let cl_bin = tmp.join("bench_cl");
            let ll_bin = tmp.join("bench_ll");
            if link_native_executable(
                &shim,
                &last_cl_obj,
                LtoMode::None,
                "-O0",
                &cl_bin,
                &tmp.join("cl"),
            )
            .is_ok()
                && link_native_executable(
                    &shim,
                    &last_ll_obj,
                    LtoMode::None,
                    "-O3",
                    &ll_bin,
                    &tmp.join("ll"),
                )
                .is_ok()
            {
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
        }
    }
    let _ = fs::remove_dir_all(&tmp);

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
    let mut paths = Vec::new();
    let mut i = 1;
    while i < args.len() {
        if args[i] == "-o" {
            i += 1;
            out_path = args.get(i).cloned();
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

    let db = match load_db(&paths) {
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
        if let Err(e) = fs::write(&p, text) {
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
            "usage: trout query <surface|proof|effects|layout|trust-audit> [--json] <files...>"
        );
        return ExitCode::FAILURE;
    };
    let mut json = false;
    let mut paths = Vec::new();
    let mut qi = 1;
    while qi < args.len() {
        if args[qi] == "--json" {
            json = true;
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
    let db = match load_db(&paths) {
        Ok(db) => db,
        Err(e) => {
            eprintln!("error: {e}");
            return ExitCode::FAILURE;
        }
    };
    let files = db.files();
    let checked = db.check(CheckOptions {
        strict_verify: false,
    });

    match sub {
        "surface" => {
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
            let reports = verify_workspace(&files, &db.trust_modules, &db.policy);
            if json {
                let arr: Vec<JsonVal> = reports.iter().map(report_to_json).collect();
                println!("{}", JsonVal::Array(arr).to_pretty_string());
            } else {
                for r in &reports {
                    println!("{} -> {}", r.symbol, r.overall.tag());
                }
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
            for (name, l) in &checked.struct_layouts {
                let mut s = BTreeMap::new();
                s.insert("size".into(), JsonVal::Int(l.size as i128));
                s.insert("align".into(), JsonVal::Int(l.align as i128));
                structs.insert(name.clone(), JsonVal::Object(s));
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

fn report_to_json(r: &VerificationReport) -> JsonVal {
    let mut obj = BTreeMap::new();
    obj.insert("symbol".into(), JsonVal::Str(r.symbol.clone()));
    obj.insert("status".into(), JsonVal::Str(r.overall.tag().into()));
    obj.insert(
        "spec_closure_hash".into(),
        JsonVal::Str(r.spec_closure_hash.clone()),
    );
    match &r.overall {
        ProofStatus::Proven {
            cert_hash,
            tier,
            cache_key,
        } => {
            obj.insert("cert_hash".into(), JsonVal::Str(cert_hash.clone()));
            obj.insert("tier".into(), JsonVal::Str(tier.as_str().into()));
            obj.insert("cache_key".into(), JsonVal::Str(cache_key.clone()));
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
                    JsonVal::Object(ob)
                })
                .collect(),
        ),
    );
    JsonVal::Object(obj)
}
