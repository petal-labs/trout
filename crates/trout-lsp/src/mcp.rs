//! Agent Semantic Introspection & Edit-Verify-Test MCP Server (`trout mcp`) over stdio JSON-RPC 2.0.
//!
//! Exposes 12 first-class Model Context Protocol tools backed by `trout-db`, `trout-check`,
//! `trout-verify`, `trout-runtime`, and the `trout` native toolchain:
//!
//! Introspection tools (6):
//! - `trout_surface`     — token-minimal public signatures, contracts, pools, and effects
//! - `trout_verify`      — deterministic Tier 0/1 verification (3-valued proven/refuted/unknown)
//! - `trout_effects`     — explicit effect sets per symbol
//! - `trout_layout`      — struct byte layouts and `! Async` `FutureFrame` sizes
//! - `trout_trust_audit` — audit of `trusted extern`, `@unverified`, `[trust]`, and taint edges
//! - `trout_definition`  — cross-file definition location (file, line, column)
//!
//! Edit-Verify-Test Loop tools (6):
//! - `trout_check`       — static semantic, MVS disjointness, effect, and package policy check
//! - `trout_test`        — execute `@test` and `@sim_test` suites natively (`--json`)
//! - `trout_run`         — compile and execute `fn main()` natively (`--json`)
//! - `trout_sim`         — deterministic simulation verification (`run_canonical_planner_sim`)
//! - `trout_fmt`         — canonical Trout formatting (`check`, `write`, or in-memory `source`)
//! - `trout_spec_lock`   — compute, write, or verify transitive `trout.lock.spec` hashes

use crate::json_rpc::{
    json_bool, json_int, json_obj_get, json_str, parse_json, read_mcp_message, rpc_error,
    rpc_result, write_mcp_message,
};
use std::collections::BTreeMap;
use std::fs;
use std::io::{BufRead, Write};
use std::path::{Path, PathBuf};
use std::process::Command;
use trout_check::{
    CheckOptions, ResolveOptions, SpecLockManifest, compute_spec_lock,
    resolve_project_with_options, verify_against_baseline,
};
use trout_core::JsonVal;
use trout_db::TroutDb;
use trout_kernel::ProofStatus;
use trout_runtime::run_canonical_planner_sim;
use trout_syntax::ast::*;
use trout_syntax::{SourceFileMap, format_file, parse_source};
use trout_verify::{VerificationSummary, verify_workspace};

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
                info.insert("version".into(), JsonVal::Str("0.2.0".into()));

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
                let tools = list_all_tools();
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
                match normalize_inputs(args).and_then(|args| dispatch_tool(name, args.as_ref())) {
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

/// Decode file URIs once at the transport boundary, including for the CLI
/// subprocess tools. Native paths are never percent-decoded.
fn normalize_inputs(args: Option<&JsonVal>) -> Result<Option<JsonVal>, String> {
    fn path(value: &str) -> Result<String, String> {
        if value
            .get(..5)
            .is_some_and(|scheme| scheme.eq_ignore_ascii_case("file:"))
        {
            return trout_check::paths::path_from_uri(value)
                .and_then(|p| p.into_os_string().into_string().ok())
                .ok_or_else(|| "invalid file URI".into());
        }
        if value.contains("://") && !Path::new(value).is_absolute() {
            return Err("expected a native path or file URI".into());
        }
        Ok(value.to_string())
    }
    let mut args = args.cloned();
    if let Some(JsonVal::Object(fields)) = &mut args {
        for key in ["manifest", "output", "baseline"] {
            if let Some(JsonVal::Str(p)) = fields.get_mut(key) {
                *p = path(p)?;
            }
        }
        if let Some(JsonVal::Array(values)) = fields.get_mut("files") {
            let paths = values
                .iter()
                .map(|v| path(json_str(v).ok_or("expected file path")?))
                .collect::<Result<Vec<_>, _>>()?;
            *values = trout_check::paths::unique_inputs(&paths)
                .into_iter()
                .map(|p| JsonVal::Str(p.clone()))
                .collect();
        }
    }
    Ok(args)
}

fn prop_str(desc: &str) -> JsonVal {
    let mut o = BTreeMap::new();
    o.insert("type".into(), JsonVal::Str("string".into()));
    o.insert("description".into(), JsonVal::Str(desc.into()));
    JsonVal::Object(o)
}

fn prop_bool(desc: &str) -> JsonVal {
    let mut o = BTreeMap::new();
    o.insert("type".into(), JsonVal::Str("boolean".into()));
    o.insert("description".into(), JsonVal::Str(desc.into()));
    JsonVal::Object(o)
}

fn prop_int(desc: &str) -> JsonVal {
    let mut o = BTreeMap::new();
    o.insert("type".into(), JsonVal::Str("integer".into()));
    o.insert("description".into(), JsonVal::Str(desc.into()));
    JsonVal::Object(o)
}

fn prop_str_array(desc: &str) -> JsonVal {
    let mut item_ty = BTreeMap::new();
    item_ty.insert("type".into(), JsonVal::Str("string".into()));
    let mut o = BTreeMap::new();
    o.insert("type".into(), JsonVal::Str("array".into()));
    o.insert("items".into(), JsonVal::Object(item_ty));
    o.insert("description".into(), JsonVal::Str(desc.into()));
    JsonVal::Object(o)
}

fn workspace_input_props() -> BTreeMap<String, JsonVal> {
    let mut props = BTreeMap::new();
    props.insert(
        "target".into(),
        prop_str("Optional target triple for analysis or execution."),
    );
    props.insert(
        "files".into(),
        prop_str_array("List of `.tr` source file paths or a `trout.toml` path."),
    );
    props.insert(
        "manifest".into(),
        prop_str("Path to a `trout.toml` manifest or project directory."),
    );
    props.insert(
        "package".into(),
        prop_str("Optional workspace member package name."),
    );
    props.insert(
        "offline".into(),
        prop_bool("Resolve workspace dependencies strictly offline."),
    );
    props.insert(
        "locked".into(),
        prop_bool("Require `trout.lock` to remain unchanged during resolution."),
    );
    props
}

fn make_tool(
    name: &str,
    description: &str,
    props: BTreeMap<String, JsonVal>,
    required: &[&str],
) -> JsonVal {
    let mut schema = BTreeMap::new();
    schema.insert("type".into(), JsonVal::Str("object".into()));
    schema.insert("properties".into(), JsonVal::Object(props));
    if !required.is_empty() {
        schema.insert(
            "required".into(),
            JsonVal::Array(required.iter().map(|s| JsonVal::Str((*s).into())).collect()),
        );
    }

    let mut t = BTreeMap::new();
    t.insert("name".into(), JsonVal::Str(name.into()));
    t.insert("description".into(), JsonVal::Str(description.into()));
    t.insert("inputSchema".into(), JsonVal::Object(schema));
    JsonVal::Object(t)
}

fn list_all_tools() -> Vec<JsonVal> {
    // 1. trout_surface
    let mut surface_props = workspace_input_props();
    surface_props.insert(
        "module".into(),
        prop_str("Optional exact file-module path for a versioned namespace surface."),
    );
    let surface = make_tool(
        "trout_surface",
        "Return token-minimal public signatures, contracts, pools, and effects for Trout files or a trout.toml workspace.",
        surface_props,
        &[],
    );

    // 2. trout_verify
    let mut verify_props = workspace_input_props();
    verify_props.insert(
        "rlimit".into(),
        prop_int("Optional deterministic solver resource limit override."),
    );
    let verify = make_tool(
        "trout_verify",
        "Run the built-in Tier 0 verifier, which proves linear-arithmetic obligations and writes Alethe certificates that trout-kernel checks, and return 3-valued proven/refuted/unknown verdicts.",
        verify_props,
        &[],
    );

    // 3. trout_effects
    let effects = make_tool(
        "trout_effects",
        "Inspect explicit effect sets per symbol across files or a trout.toml project.",
        workspace_input_props(),
        &[],
    );

    // 4. trout_layout
    let layout = make_tool(
        "trout_layout",
        "Inspect struct byte layouts and Async FutureFrame sizes.",
        workspace_input_props(),
        &[],
    );

    // 5. trout_trust_audit
    let trust_audit = make_tool(
        "trout_trust_audit",
        "Audit every trusted extern, @unverified symbol, [trust] module, FFI library, and transitive taint edge.",
        workspace_input_props(),
        &[],
    );

    // 6. trout_definition
    let mut def_props = workspace_input_props();
    def_props.insert(
        "symbol".into(),
        prop_str("Symbol name or qualified `Type::method` to locate."),
    );
    let definition = make_tool(
        "trout_definition",
        "Resolve cross-file definition location (file, line, column) and signature for a symbol in a Trout workspace.",
        def_props,
        &["symbol"],
    );

    // 7. trout_check
    let mut check_props = workspace_input_props();
    check_props.insert(
        "strict".into(),
        prop_bool("Enforce strict verification taint and dependency trust rules (default true)."),
    );
    let check = make_tool(
        "trout_check",
        "Run Trout static semantic checking (MVS disjointness, @stack pool effects, linear handles, capability-gated dependencies) and return structured diagnostics.",
        check_props,
        &[],
    );

    // 8. trout_test
    let mut test_props = workspace_input_props();
    test_props.insert(
        "backend".into(),
        prop_str("Codegen backend: `cranelift` (default) or `llvm`."),
    );
    test_props.insert("release".into(), prop_bool("Use LLVM -O3 release backend."));
    test_props.insert(
        "seed".into(),
        prop_str("Deterministic simulation seed (decimal or 0x hex, e.g. `0xA1B2_C3D4`)."),
    );
    test_props.insert(
        "trace".into(),
        prop_bool("Include virtual-clock event traces for `@sim_test` runs."),
    );
    test_props.insert(
        "allow_unverified".into(),
        prop_bool("Allow running tests even if non-test symbols are not formally proven."),
    );
    let test_tool = make_tool(
        "trout_test",
        "Compile and execute `@test` and `@sim_test` functions across a Trout workspace or file list and return structured per-test results.",
        test_props,
        &[],
    );

    // 9. trout_run
    let mut run_props = workspace_input_props();
    run_props.insert(
        "backend".into(),
        prop_str("Codegen backend: `cranelift` (default) or `llvm`."),
    );
    run_props.insert("release".into(), prop_bool("Use LLVM -O3 release backend."));
    run_props.insert(
        "allow_unverified".into(),
        prop_bool("Allow running even if verification is not proven."),
    );
    let run_tool = make_tool(
        "trout_run",
        "Compile and execute `fn main()` natively and return exit_code, stdout, stderr, and compile/run timings.",
        run_props,
        &[],
    );

    // 10. trout_sim
    let mut sim_props = BTreeMap::new();
    sim_props.insert(
        "seed".into(),
        prop_str("Deterministic PRNG seed as decimal or 0x hex string (default `0xA1B2_C3D4`)."),
    );
    let sim_tool = make_tool(
        "trout_sim",
        "Run Trout's deterministic virtual-clock simulation twice for a given seed and verify byte-identical replay determinism.",
        sim_props,
        &[],
    );

    // 11. trout_fmt
    let mut fmt_props = workspace_input_props();
    fmt_props.remove("target");
    fmt_props.insert(
        "source".into(),
        prop_str("Optional inline Trout source string to format in-memory without touching disk."),
    );
    fmt_props.insert(
        "check".into(),
        prop_bool("Check formatting without writing files (default false)."),
    );
    fmt_props.insert(
        "write".into(),
        prop_bool("Write formatted output back to files when not in check mode (default true)."),
    );
    let fmt_tool = make_tool(
        "trout_fmt",
        "Format Trout source files or inline source canonically via `trout fmt`, or check whether files are already formatted.",
        fmt_props,
        &[],
    );

    // 12. trout_spec_lock
    let mut lock_props = workspace_input_props();
    lock_props.insert(
        "output".into(),
        prop_str("Optional path to write the computed `trout.lock.spec` file."),
    );
    lock_props.insert(
        "baseline".into(),
        prop_str("Optional path to an approved baseline `trout.lock.spec` file to verify against."),
    );
    let spec_lock = make_tool(
        "trout_spec_lock",
        "Compute the transitive specification lock (`trout.lock.spec`) over specs, ghost helpers, trust boundaries, and verifier policy, optionally writing or checking against a baseline.",
        lock_props,
        &[],
    );

    let mut namespace_props = workspace_input_props();
    namespace_props.insert(
        "query".into(),
        prop_str("modules, surface, declaration, references or implementations"),
    );
    namespace_props.insert("module".into(), prop_str("Exact parent or surface module"));
    namespace_props.insert(
        "symbol".into(),
        prop_str("Qualified declaration or public alias"),
    );
    let namespace = make_tool(
        "trout_namespace",
        "Query the resolved project namespace with stable declaration IDs and source ranges.",
        namespace_props,
        &["query"],
    );
    vec![
        surface,
        namespace,
        verify,
        effects,
        layout,
        trust_audit,
        definition,
        check,
        test_tool,
        run_tool,
        sim_tool,
        fmt_tool,
        spec_lock,
    ]
}

fn resolve_options_from_args(args: Option<&JsonVal>, include_dev_deps: bool) -> ResolveOptions {
    ResolveOptions {
        offline: args
            .and_then(|a| json_obj_get(a, "offline"))
            .and_then(json_bool)
            .unwrap_or(false),
        locked: args
            .and_then(|a| json_obj_get(a, "locked"))
            .and_then(json_bool)
            .unwrap_or(false),
        target_package: args
            .and_then(|a| json_obj_get(a, "package"))
            .and_then(json_str)
            .map(ToString::to_string),
        include_dev_deps,
        cache_dir: None,
        ..ResolveOptions::default()
    }
}

fn load_db_from_args(args: Option<&JsonVal>) -> Result<TroutDb, String> {
    let opts = resolve_options_from_args(args, false);
    let mut db = TroutDb::new();
    if let Some(args) = args
        && let Some(target) = crate::requested_target(args)?
    {
        db.set_target(target);
    }
    if let Some(manifest_str) = args
        .and_then(|a| json_obj_get(a, "manifest"))
        .and_then(json_str)
    {
        let proj = resolve_project_with_options(Path::new(manifest_str), &opts)
            .map_err(|e| format!("failed resolving manifest `{manifest_str}`: {e}"))?;
        db.set_resolved_project(proj);
        return Ok(db);
    }

    let Some(JsonVal::Array(file_vals)) = args.and_then(|a| json_obj_get(a, "files")) else {
        return Err("provide either `manifest` (trout.toml or directory) or `files` array".into());
    };
    let mut raw_files = Vec::new();
    for fv in file_vals {
        let p = json_str(fv).ok_or_else(|| "`files` elements must be path strings".to_string())?;
        let path = Path::new(p);
        if path.is_dir() || path.file_name().is_some_and(|n| n == "trout.toml") {
            let proj = resolve_project_with_options(path, &opts)
                .map_err(|e| format!("failed resolving `{p}`: {e}"))?;
            db.set_resolved_project(proj);
        } else {
            let src = fs::read_to_string(p).map_err(|e| format!("failed to read `{p}`: {e}"))?;
            raw_files.push((p.to_string(), src));
        }
    }
    if !raw_files.is_empty() {
        db.set_files(raw_files)?;
    }
    Ok(db)
}

fn parse_seed_arg(args: Option<&JsonVal>) -> Result<u64, String> {
    let Some(val) = args.and_then(|a| json_obj_get(a, "seed")) else {
        return Ok(0xA1B2_C3D4);
    };
    match val {
        JsonVal::Int(n) => {
            if *n < 0 {
                return Err(format!("`seed` must be non-negative, got {n}"));
            }
            u64::try_from(*n).map_err(|_| format!("`seed` out of u64 range: {n}"))
        }
        JsonVal::Str(raw) => {
            let parsed =
                if let Some(hex) = raw.strip_prefix("0x").or_else(|| raw.strip_prefix("0X")) {
                    u64::from_str_radix(&hex.replace('_', ""), 16)
                } else {
                    raw.replace('_', "").parse::<u64>()
                };
            parsed.map_err(|e| format!("invalid `seed` `{raw}`: {e}"))
        }
        _ => Err("`seed` must be a u64 integer or string".into()),
    }
}

fn resolve_trout_binary() -> Result<PathBuf, String> {
    if let Some(env_bin) = std::env::var_os("TROUT_BIN") {
        let p = PathBuf::from(env_bin);
        if p.is_file() {
            return Ok(p);
        }
    }
    if let Ok(cur) = std::env::current_exe() {
        if cur.file_stem().and_then(|s| s.to_str()) == Some("trout") {
            return Ok(cur);
        }
        let bin_name = if cfg!(windows) { "trout.exe" } else { "trout" };
        if let Some(dir) = cur.parent() {
            let sibling = dir.join(bin_name);
            if sibling.is_file() {
                return Ok(sibling);
            }
            if let Some(parent) = dir.parent() {
                let target_bin = parent.join(bin_name);
                if target_bin.is_file() {
                    return Ok(target_bin);
                }
            }
        }
    }
    Ok(PathBuf::from(if cfg!(windows) {
        "trout.exe"
    } else {
        "trout"
    }))
}

fn push_cli_workspace_args(cmd: &mut Command, args: Option<&JsonVal>) -> Result<(), String> {
    if args
        .and_then(|a| json_obj_get(a, "offline"))
        .and_then(json_bool)
        .unwrap_or(false)
    {
        cmd.arg("--offline");
    }
    if args
        .and_then(|a| json_obj_get(a, "locked"))
        .and_then(json_bool)
        .unwrap_or(false)
    {
        cmd.arg("--locked");
    }
    if let Some(pkg) = args
        .and_then(|a| json_obj_get(a, "package"))
        .and_then(json_str)
    {
        cmd.arg("--package").arg(pkg);
    }
    if let Some(m) = args
        .and_then(|a| json_obj_get(a, "manifest"))
        .and_then(json_str)
    {
        cmd.arg("--manifest").arg(m);
        return Ok(());
    }
    if let Some(JsonVal::Array(files)) = args.and_then(|a| json_obj_get(a, "files"))
        && !files.is_empty()
    {
        cmd.arg("--");
        for fv in files {
            let p =
                json_str(fv).ok_or_else(|| "`files` elements must be path strings".to_string())?;
            cmd.arg(p);
        }
        return Ok(());
    }
    Err("provide either `manifest` (trout.toml or directory) or `files` array".into())
}

fn run_trout_subcommand_json(subcmd: &str, args: Option<&JsonVal>) -> Result<JsonVal, String> {
    let bin = resolve_trout_binary()?;
    let mut cmd = Command::new(&bin);
    cmd.arg(subcmd).arg("--json");
    if let Some(args) = args
        && let Some(target) = crate::requested_target(args)?
    {
        cmd.arg("--target").arg(target.triple);
    }

    if let Some(backend) = args
        .and_then(|a| json_obj_get(a, "backend"))
        .and_then(json_str)
    {
        cmd.arg("--backend").arg(backend);
    }
    if args
        .and_then(|a| json_obj_get(a, "release"))
        .and_then(json_bool)
        .unwrap_or(false)
    {
        cmd.arg("--release");
    }
    if args
        .and_then(|a| json_obj_get(a, "allow_unverified"))
        .and_then(json_bool)
        .unwrap_or(false)
    {
        cmd.arg("--allow-unverified");
    }
    if subcmd == "test" {
        if args
            .and_then(|a| json_obj_get(a, "trace"))
            .and_then(json_bool)
            .unwrap_or(false)
        {
            cmd.arg("--trace");
        }
        if args.and_then(|a| json_obj_get(a, "seed")).is_some() {
            let seed = parse_seed_arg(args)?;
            cmd.arg("--seed").arg(format!("0x{seed:x}"));
        }
    }

    push_cli_workspace_args(&mut cmd, args)?;

    let output = cmd.output().map_err(|e| {
        format!(
            "failed invoking `{} {subcmd}`: {e} (set TROUT_BIN or build trout CLI)",
            bin.display()
        )
    })?;
    let stdout_s = String::from_utf8_lossy(&output.stdout).trim().to_string();
    let stderr_s = String::from_utf8_lossy(&output.stderr).trim().to_string();

    if !stdout_s.is_empty()
        && let Ok(parsed) = parse_json(&stdout_s)
    {
        return Ok(parsed);
    }

    let mut fallback = BTreeMap::new();
    fallback.insert("ok".into(), JsonVal::Bool(output.status.success()));
    fallback.insert(
        "exit_code".into(),
        JsonVal::Int(output.status.code().unwrap_or(1) as i128),
    );
    fallback.insert("stdout".into(), JsonVal::Str(stdout_s));
    fallback.insert("stderr".into(), JsonVal::Str(stderr_s));
    Ok(JsonVal::Object(fallback))
}

fn dispatch_fmt(args: Option<&JsonVal>) -> Result<JsonVal, String> {
    if let Some(src) = args
        .and_then(|a| json_obj_get(a, "source"))
        .and_then(json_str)
    {
        let ast =
            parse_source(src).map_err(|e| format!("parse error ({}): {}", e.code, e.message))?;
        let formatted = format_file(&ast);
        let changed = formatted != src;
        let mut o = BTreeMap::new();
        o.insert("formatted_ok".into(), JsonVal::Bool(!changed));
        o.insert("changed".into(), JsonVal::Bool(changed));
        o.insert("formatted".into(), JsonVal::Str(formatted));
        return Ok(JsonVal::Object(o));
    }

    let check_only = args
        .and_then(|a| json_obj_get(a, "check"))
        .and_then(json_bool)
        .unwrap_or(false);
    let write_back = args
        .and_then(|a| json_obj_get(a, "write"))
        .and_then(json_bool)
        .unwrap_or(!check_only);

    let mut targets: Vec<PathBuf> = Vec::new();
    if let Some(manifest_str) = args
        .and_then(|a| json_obj_get(a, "manifest"))
        .and_then(json_str)
    {
        let opts = resolve_options_from_args(args, false);
        let proj = resolve_project_with_options(Path::new(manifest_str), &opts)
            .map_err(|e| format!("failed resolving manifest `{manifest_str}`: {e}"))?;
        for (p, _, ast) in proj.files {
            if ast.std_module.is_none()
                && !ast.package_id.as_deref().is_some_and(|pkg| {
                    proj.package_policy
                        .packages
                        .get(pkg)
                        .is_some_and(|dp| dp.is_dependency)
                })
                && p.is_file()
            {
                targets.push(p);
            }
        }
    } else if let Some(JsonVal::Array(file_vals)) = args.and_then(|a| json_obj_get(a, "files")) {
        for fv in file_vals {
            let p =
                json_str(fv).ok_or_else(|| "`files` elements must be path strings".to_string())?;
            targets.push(PathBuf::from(p));
        }
    } else {
        return Err("provide `source`, `manifest`, or `files` for `trout_fmt`".into());
    }

    let mut changed_files = Vec::new();
    for path in &targets {
        let src = fs::read_to_string(path)
            .map_err(|e| format!("failed to read `{}`: {e}", path.display()))?;
        let ast = parse_source(&src).map_err(|e| {
            format!(
                "parse error in `{}` ({}): {}",
                path.display(),
                e.code,
                e.message
            )
        })?;
        let formatted = format_file(&ast);
        if formatted != src {
            changed_files.push(path.display().to_string());
            if !check_only && write_back {
                trout_check::pkg::atomic::write_formatted(path, formatted.as_bytes())
                    .map_err(|e| format!("failed to write `{}`: {e}", path.display()))?;
            }
        }
    }

    let formatted_ok = if check_only {
        changed_files.is_empty()
    } else {
        true
    };
    let mut o = BTreeMap::new();
    o.insert("formatted_ok".into(), JsonVal::Bool(formatted_ok));
    o.insert("check".into(), JsonVal::Bool(check_only));
    o.insert("files_checked".into(), JsonVal::Int(targets.len() as i128));
    o.insert(
        "changed_files".into(),
        JsonVal::Array(changed_files.into_iter().map(JsonVal::Str).collect()),
    );
    Ok(JsonVal::Object(o))
}

fn dispatch_sim(args: Option<&JsonVal>) -> Result<JsonVal, String> {
    let seed = parse_seed_arg(args)?;
    let (_, trace_a) = run_canonical_planner_sim(seed);
    let (_, trace_b) = run_canonical_planner_sim(seed);
    let deterministic = trace_a == trace_b;
    let ok = deterministic && trace_a.reclaim_after_ack && trace_a.leaked_handles == 0;

    let mut o = BTreeMap::new();
    o.insert("seed".into(), JsonVal::Str(format!("0x{seed:x}")));
    o.insert("deterministic".into(), JsonVal::Bool(deterministic));
    o.insert("ok".into(), JsonVal::Bool(ok));
    o.insert("trace".into(), trace_a.to_json());
    Ok(JsonVal::Object(o))
}

fn dispatch_spec_lock(args: Option<&JsonVal>) -> Result<JsonVal, String> {
    let db = load_db_from_args(args)?;
    let files = db.files();
    let computed = compute_spec_lock(&files, &db.trust_modules, &db.policy);
    let lockfile_text = computed.to_lockfile_text();

    let mut violations = Vec::new();
    if let Some(base_path) = args
        .and_then(|a| json_obj_get(a, "baseline"))
        .and_then(json_str)
    {
        let base_src = fs::read_to_string(base_path)
            .map_err(|e| format!("failed to read baseline `{base_path}`: {e}"))?;
        let baseline = SpecLockManifest::parse_lockfile_text(&base_src)
            .map_err(|e| format!("failed parsing baseline `{base_path}`: {e}"))?;
        violations = verify_against_baseline(&computed, &baseline, None);
    }

    let mut written_path: Option<String> = None;
    if let Some(out_path) = args
        .and_then(|a| json_obj_get(a, "output"))
        .and_then(json_str)
    {
        trout_check::pkg::write_atomic(Path::new(out_path), lockfile_text.as_bytes())
            .map_err(|e| format!("failed writing spec lock `{out_path}`: {e}"))?;
        written_path = Some(out_path.to_string());
    }

    let mut closures = BTreeMap::new();
    for (k, v) in computed.spec_closures {
        closures.insert(k, JsonVal::Str(v));
    }

    let mut o = BTreeMap::new();
    o.insert("ok".into(), JsonVal::Bool(violations.is_empty()));
    o.insert("manifest_hash".into(), JsonVal::Str(computed.manifest_hash));
    o.insert(
        "verifier_policy".into(),
        JsonVal::Str(computed.verifier_policy),
    );
    o.insert(
        "trust_modules".into(),
        JsonVal::Array(
            computed
                .trust_modules
                .into_iter()
                .map(JsonVal::Str)
                .collect(),
        ),
    );
    o.insert("spec_closures".into(), JsonVal::Object(closures));
    o.insert("lockfile_text".into(), JsonVal::Str(lockfile_text));
    if let Some(wp) = written_path {
        o.insert("written_path".into(), JsonVal::Str(wp));
    }
    o.insert(
        "violations".into(),
        JsonVal::Array(
            violations
                .into_iter()
                .map(|v| {
                    let mut vo = BTreeMap::new();
                    vo.insert("code".into(), JsonVal::Str(v.code.into()));
                    vo.insert("message".into(), JsonVal::Str(v.message));
                    JsonVal::Object(vo)
                })
                .collect(),
        ),
    );
    Ok(JsonVal::Object(o))
}

fn dispatch_tool(name: &str, args: Option<&JsonVal>) -> Result<JsonVal, String> {
    // Tools that do not require eagerly building `TroutDb`
    match name {
        "trout_sim" => return dispatch_sim(args),
        "trout_fmt" => return dispatch_fmt(args),
        "trout_test" => return run_trout_subcommand_json("test", args),
        "trout_run" => return run_trout_subcommand_json("run", args),
        "trout_spec_lock" => return dispatch_spec_lock(args),
        _ => {}
    }

    let mut db = load_db_from_args(args)?;

    let field = |key| -> Result<Option<&str>, String> {
        args.and_then(|a| json_obj_get(a, key))
            .map(|v| json_str(v).ok_or_else(|| format!("Q0401: {key} must be a string")))
            .transpose()
    };
    if name == "trout_namespace" || (name == "trout_surface" && field("module")?.is_some()) {
        let op = if name == "trout_surface" {
            "surface"
        } else {
            field("query")?.ok_or("Q0401: missing query")?
        };
        return db.query_namespace(op, field("module")?, field("symbol")?);
    }
    match name {
        "trout_check" => {
            let strict = args
                .and_then(|a| json_obj_get(a, "strict"))
                .and_then(json_bool)
                .unwrap_or(true);
            let checked = db.check(CheckOptions {
                strict_verify: strict,
            });
            let diag_arr: Vec<JsonVal> = checked
                .diagnostics
                .iter()
                .map(|d| {
                    let mut o = BTreeMap::new();
                    o.insert("code".into(), JsonVal::Str(d.code.into()));
                    o.insert("severity".into(), JsonVal::Str(d.severity.into()));
                    o.insert("symbol".into(), JsonVal::Str(d.symbol.clone()));
                    o.insert("message".into(), JsonVal::Str(d.message.clone()));
                    JsonVal::Object(o)
                })
                .collect();
            let mut o = BTreeMap::new();
            o.insert("ok".into(), JsonVal::Bool(diag_arr.is_empty()));
            o.insert("strict".into(), JsonVal::Bool(strict));
            o.insert(
                "diagnostic_count".into(),
                JsonVal::Int(diag_arr.len() as i128),
            );
            o.insert("diagnostics".into(), JsonVal::Array(diag_arr));
            Ok(JsonVal::Object(o))
        }
        "trout_surface" => {
            let checked = db.check(CheckOptions {
                strict_verify: false,
            });
            if let Some(error) = checked.diagnostics.iter().find(|d| d.code == "E0150") {
                return Err(error.message.clone());
            }
            Ok(JsonVal::Array(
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
                        o.insert(
                            "contracts".into(),
                            JsonVal::Array(s.contracts.iter().cloned().map(JsonVal::Str).collect()),
                        );
                        JsonVal::Object(o)
                    })
                    .collect(),
            ))
        }
        "trout_verify" => {
            if let Some(rl) = args
                .and_then(|a| json_obj_get(a, "rlimit"))
                .and_then(json_int)
                && rl >= 0
            {
                db.policy.rlimit = rl as u64;
            }
            let files = db.files();
            let reports = verify_workspace(&files, &db.trust_modules, &db.policy);
            let summary = VerificationSummary::from_reports(&reports);
            let verified = reports.iter().all(|r| r.overall.is_proven());
            let report_vals: Vec<JsonVal> = reports
                .iter()
                .map(|r| {
                    let mut o = BTreeMap::new();
                    o.insert("symbol".into(), JsonVal::Str(r.symbol.clone()));
                    o.insert("status".into(), JsonVal::Str(r.overall.tag().into()));
                    o.insert(
                        "obligation_count".into(),
                        JsonVal::Int(r.total_obligations() as i128),
                    );
                    if r.runtime_checked_obligations() > 0 {
                        o.insert(
                            "runtime_checked_count".into(),
                            JsonVal::Int(r.runtime_checked_obligations() as i128),
                        );
                    }
                    o.insert("has_obligations".into(), JsonVal::Bool(r.has_obligations()));
                    o.insert(
                        "spec_closure_hash".into(),
                        JsonVal::Str(r.spec_closure_hash.clone()),
                    );
                    insert_overall_fields(&mut o, &r.overall);
                    o.insert(
                        "obligations".into(),
                        JsonVal::Array(
                            r.obligations
                                .iter()
                                .map(|ob| {
                                    let mut m = BTreeMap::new();
                                    m.insert("code".into(), JsonVal::Str(ob.code.into()));
                                    m.insert("kind".into(), JsonVal::Str(ob.kind.into()));
                                    m.insert("status".into(), JsonVal::Str(ob.status.tag().into()));
                                    m.insert("message".into(), JsonVal::Str(ob.message.clone()));
                                    if ob.is_runtime_checked() {
                                        m.insert("runtime_checked".into(), JsonVal::Bool(true));
                                    }
                                    JsonVal::Object(m)
                                })
                                .collect(),
                        ),
                    );
                    JsonVal::Object(o)
                })
                .collect();
            let mut root = BTreeMap::new();
            root.insert("verified".into(), JsonVal::Bool(verified));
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
            root.insert("reports".into(), JsonVal::Array(report_vals));
            Ok(JsonVal::Object(root))
        }
        "trout_effects" => {
            let checked = db.check(CheckOptions {
                strict_verify: false,
            });
            let mut o = BTreeMap::new();
            for (k, v) in checked.effect_map {
                o.insert(k, JsonVal::Array(v.into_iter().map(JsonVal::Str).collect()));
            }
            Ok(JsonVal::Object(o))
        }
        "trout_layout" => {
            let checked = db.check(CheckOptions {
                strict_verify: false,
            });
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
                m.insert("align".into(), JsonVal::Int(v.align as i128));
                o.insert(k, JsonVal::Object(m));
            }
            Ok(JsonVal::Object(o))
        }
        "trout_trust_audit" => {
            let checked = db.check(CheckOptions {
                strict_verify: false,
            });
            Ok(JsonVal::Array(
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
            ))
        }
        "trout_definition" => {
            let query = args
                .and_then(|a| json_obj_get(a, "symbol"))
                .and_then(json_str)
                .ok_or_else(|| "missing required `symbol` string argument".to_string())?;
            let mut matches = Vec::new();
            for (file_path, src, ast) in db.parsed_entries() {
                let map = SourceFileMap::new(file_path, src);
                // Source names answer editor queries. Linked names also occur in
                // compiler reports. Both identify the same declaration span.
                let source =
                    parse_source(src).map_err(|e| format!("{file_path}: {}", e.message))?;
                let mut locations = std::collections::HashSet::new();
                for item in source.items.iter().chain(&ast.items) {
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
                        TopItemKind::Spec(sp) => {
                            let sname = sp.path.display_str();
                            let mut v = Vec::new();
                            if sname == query {
                                v.push((sname.clone(), "spec", item.span));
                            }
                            for m in &sp.members {
                                if let SpecMemberKind::FnSig(sig) = &m.kind {
                                    let qn = format!("{sname}::{}", sig.name);
                                    if sig.name == query || qn == query {
                                        v.push((qn, "spec_fn", sig.span));
                                    }
                                }
                            }
                            v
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
                        if !locations.insert(sp) {
                            continue;
                        }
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

/// Adds the verdict-specific fields of a verify report. A proven verdict without a
/// certificate reports `tier` as `none` and carries no `cert_hash`.
fn insert_overall_fields(o: &mut BTreeMap<String, JsonVal>, overall: &ProofStatus) {
    match overall {
        ProofStatus::Proven { cert: Some(cert) } => {
            o.insert("tier".into(), JsonVal::Str(cert.tier.as_str().into()));
            o.insert("cert_hash".into(), JsonVal::Str(cert.hash.clone()));
        }
        ProofStatus::Proven { cert: None } => {
            o.insert("tier".into(), JsonVal::Str("none".into()));
        }
        ProofStatus::Unknown { reason, detail } => {
            o.insert("reason".into(), JsonVal::Str(reason.as_str().into()));
            o.insert("detail".into(), JsonVal::Str(detail.clone()));
        }
        ProofStatus::Refuted { .. } => {}
    }
}

#[cfg(test)]
mod cert_tests {
    use super::*;
    use trout_kernel::ProofTier;

    #[test]
    fn cli_file_operands_are_delimited_from_options() {
        let mut fields = BTreeMap::new();
        fields.insert(
            "files".into(),
            JsonVal::Array(vec![
                JsonVal::Str("--linker".into()),
                JsonVal::Str("attacker-linker".into()),
                JsonVal::Str("main.tr".into()),
            ]),
        );
        let args = JsonVal::Object(fields);
        let mut cmd = Command::new("trout");

        push_cli_workspace_args(&mut cmd, Some(&args)).unwrap();

        let argv = cmd
            .get_args()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect::<Vec<_>>();
        assert_eq!(argv, ["--", "--linker", "attacker-linker", "main.tr"]);
    }

    #[test]
    fn certless_proven_report_has_no_cert_hash_key() {
        let mut o = BTreeMap::new();
        insert_overall_fields(&mut o, &ProofStatus::proven_without_certificate());
        assert!(!o.contains_key("cert_hash"));
        assert!(matches!(o.get("tier"), Some(JsonVal::Str(t)) if t == "none"));
    }

    #[test]
    fn certified_proven_report_keeps_cert_hash_key() {
        let mut o = BTreeMap::new();
        let s = ProofStatus::proven("sha256:x", ProofTier::Tier0Builtin, "sha256:k");
        insert_overall_fields(&mut o, &s);
        assert!(o.contains_key("cert_hash"));
    }
}
