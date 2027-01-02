//! Static semantic analyzer: MVS disjointness, `@stack` pool mutation & effects,
//! per-instance path-dependent pool identity, sync-only effect polymorphism,
//! executable contract subset, and transitive `@unverified` trust auditing.

mod callbacks;
mod privacy;
mod task_group;
mod threads;
pub use task_group::{TransferClass, group_connection_handle, state_handle};
pub use threads::thread_handle;

use crate::layout::{
    AsyncFrameLayout, StructLayoutInfo, compute_async_frame_layout_inner, compute_struct_layout,
};
use crate::manifest::TroutManifest;
use crate::pkg::{PackagePolicy, display_pkg_symbol};
use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use trout_syntax::ast::*;
use trout_syntax::span::Span;
use trout_syntax::visit;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CheckDiagnostic {
    pub code: &'static str,
    pub severity: &'static str,
    pub symbol: String,
    pub message: String,
    /// Position of `span`'s file in the checked workspace, when known.
    pub file: Option<usize>,
    pub span: Span,
}

/// `: `name`` for a value that has a short source name, as the end of a message.
pub(crate) fn named(e: &Expr) -> String {
    fn name(e: &Expr) -> Option<String> {
        match &e.kind {
            ExprKind::Ident(n) => Some(n.clone()),
            ExprKind::SelfRef => Some("self".into()),
            ExprKind::Grouped(x) | ExprKind::Try(x) | ExprKind::Await(x) => name(x),
            ExprKind::Field { target, name: f } => Some(format!("{}.{f}", name(target)?)),
            ExprKind::Path(p) => Some(p.display_str()),
            ExprKind::Call { callee, .. } => Some(format!("{}(...)", name(callee)?)),
            _ => None,
        }
    }
    name(e).map_or_else(String::new, |n| format!(": `{}`", source_name(&n)))
}

/// A linked name such as `std__fs__open` as the path `fs::open`.
pub fn source_name(name: &str) -> String {
    match name.split_once("__") {
        Some(("std" | "pkg", path)) => path.replace("__", "::"),
        _ => name.to_string(),
    }
}

/// Records which file the diagnostics are in, unless they already say.
pub(crate) fn set_file(diagnostics: &mut [CheckDiagnostic], file: usize) {
    for d in diagnostics {
        d.file.get_or_insert(file);
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SurfaceFn {
    pub qualified_name: String,
    pub signature_summary: String,
    pub effects: Vec<String>,
    pub pools: Vec<String>,
    pub is_verified: bool,
    pub is_ghost: bool,
    pub contracts: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TrustAuditEntry {
    pub symbol: String,
    pub kind: String, // "ffi_lib" | "trusted_ffi" | "unverified" | "transitively_tainted"
    pub detail: String,
    /// The dependency package whose code the entry is about; `None` for the root package
    /// and workspace members being checked.
    pub package: Option<String>,
}

#[derive(Debug, Clone)]
pub struct CheckOutput {
    pub diagnostics: Vec<CheckDiagnostic>,
    pub surface: Vec<SurfaceFn>,
    pub struct_layouts: BTreeMap<String, StructLayoutInfo>,
    pub async_frames: BTreeMap<String, AsyncFrameLayout>,
    pub trust_audit: Vec<TrustAuditEntry>,
    pub effect_map: BTreeMap<String, Vec<String>>,
}

#[derive(Debug, Clone, Copy)]
pub struct CheckOptions {
    pub strict_verify: bool,
}

impl Default for CheckOptions {
    fn default() -> Self {
        Self {
            strict_verify: true,
        }
    }
}

pub fn check_workspace(
    files: &[SourceFile],
    approved_trust_modules: &[String],
    opts: CheckOptions,
) -> CheckOutput {
    check_workspace_with_policy(
        files,
        approved_trust_modules,
        &PackagePolicy::default(),
        opts,
    )
}

pub fn check_workspace_with_policy(
    files: &[SourceFile],
    approved_trust_modules: &[String],
    pkg_policy: &PackagePolicy,
    opts: CheckOptions,
) -> CheckOutput {
    let mut diagnostics = Vec::new();
    let (checked_files, resolved_calls) = resolve_calls(files, &mut diagnostics);
    crate::receivers::check(files, &resolved_calls, &mut diagnostics);
    let files = &checked_files[..];
    let mut surface = Vec::new();
    let mut struct_layouts = BTreeMap::new();
    let mut async_frames = BTreeMap::new();
    let mut trust_audit = Vec::new();
    let mut effect_map = BTreeMap::new();

    // 0. Report unauthorized transitive capability widening and declarative [ffi] descriptors
    for w in &pkg_policy.widening_violations {
        diagnostics.push(CheckDiagnostic {
            file: None,
            code: "E0317",
            severity: "error",
            symbol: format!("{}->{}", w.requester, w.target),
            message: format!(
                "transitive capability widening denied: dependency `{}` cannot grant `! {}` to `{}` without explicit root `allow_effects` or `[capabilities]`",
                w.requester, w.effect, w.target
            ),
            span: Span::default(),
        });
    }
    for (pkg_name, dp) in &pkg_policy.packages {
        for ffi in &dp.ffi_libs {
            let sym = format!("{pkg_name}::ffi::{}", ffi.name);
            trust_audit.push(TrustAuditEntry {
                package: dp.is_dependency.then(|| pkg_name.clone()),
                symbol: sym.clone(),
                kind: "ffi_lib".to_string(),
                detail: format!(
                    "package `{pkg_name}`: declarative C FFI library `{}` ({})",
                    ffi.lib, ffi.kind
                ),
            });
            if !dp.trusted_ffi {
                diagnostics.push(CheckDiagnostic {
                    file: None,
                    code: "L0102",
                    severity: "error",
                    symbol: sym,
                    message: format!(
                        "package `{pkg_name}` declares C FFI library `{}` without root `[trust]` approval",
                        ffi.lib
                    ),
                    span: Span::default(),
                });
            }
        }
    }

    // Pass 1: Collect ghost functions, unverified functions, structs, and spec signatures
    let mut ghost_names: BTreeSet<String> = BTreeSet::new();
    let const_names: BTreeSet<String> = files
        .iter()
        .flat_map(|f| &f.items)
        .filter_map(|i| match &i.kind {
            TopItemKind::Const(c) => Some(c.name.clone()),
            _ => None,
        })
        .collect();
    let mut unverified_fns: BTreeSet<String> = BTreeSet::new();
    let mut approved_unverified_fns: BTreeSet<String> = BTreeSet::new();
    let mut fn_sigs = CallableSigs::default();
    let mut struct_decls: Vec<StructDecl> = Vec::new();

    for (file_idx, file) in files.iter().enumerate() {
        let found = diagnostics.len();
        crate::mapped_views::check(file, &mut diagnostics);
        let pkg_name = file.package_id.as_deref();
        let dep_pol = pkg_name.and_then(|p| pkg_policy.packages.get(p));
        let is_dep = file.std_module.is_none() && dep_pol.is_some_and(|d| d.is_dependency);

        for item in &file.items {
            let is_unverified = has_attr(&item.attrs, "unverified");
            match &item.kind {
                TopItemKind::GhostFn(f) => {
                    ghost_names.insert(f.sig.name.clone());
                }
                TopItemKind::Fn(f) => {
                    if is_unverified {
                        unverified_fns.insert(f.sig.name.clone());
                        if is_dep && dep_pol.is_some_and(|d| d.trusted_unverified) {
                            approved_unverified_fns.insert(f.sig.name.clone());
                        }
                    }
                    fn_sigs.callables.insert(f.sig.name.clone(), f.sig.clone());
                }
                TopItemKind::Struct(s) => {
                    struct_decls.push(s.clone());
                }
                TopItemKind::Spec(sp) => {
                    let prefix = sp.path.display_str();
                    for m in &sp.members {
                        match &m.kind {
                            SpecMemberKind::GhostFn(g) => {
                                ghost_names.insert(g.sig.name.clone());
                            }
                            SpecMemberKind::Struct(s) => {
                                struct_decls.push(s.clone());
                            }
                            SpecMemberKind::FnSig(sig) => {
                                // A receiverless declaration is known by its call path (a
                                // bare name is resolved through `CallableNames`); a method is
                                // what a `.name()` call reaches.
                                if crate::callable_keys::has_receiver(sig) {
                                    fn_sigs.methods.insert(sig.name.clone(), sig.clone());
                                    fn_sigs.add_receiver_method(
                                        format!("{}::{}", prefix.replace('.', "::"), sig.name),
                                        sig,
                                        false,
                                        false,
                                    );
                                } else {
                                    // The spec is the contract (params and contracts), but a
                                    // call of its path runs the one impl member that defines
                                    // it (E0319 refuses a second), so it is charged that
                                    // member's effects too, whichever was declared first.
                                    let key =
                                        format!("{}::{}", prefix.replace('.', "::"), sig.name);
                                    let mut decl = sig.clone();
                                    if let Some(member) = fn_sigs.callables.get(&key) {
                                        merge_effects(&mut decl, member);
                                    }
                                    fn_sigs.callables.insert(key, decl);
                                }
                                if item.visibility.is_public() && m.visibility.is_public() {
                                    surface.push(build_surface_fn(&prefix, sig, true, false));
                                }
                                if is_dep && let Some(dp) = dep_pol {
                                    check_dep_declared_effects(
                                        dp,
                                        &format!("{prefix}::{}", sig.name),
                                        &sig.effects,
                                        &mut diagnostics,
                                    );
                                }
                            }
                            _ => {}
                        }
                    }
                }
                TopItemKind::Impl(imp) => {
                    for m in &imp.members {
                        let m_unverified = is_unverified || has_attr(&m.attrs, "unverified");
                        match &m.kind {
                            ImplMemberKind::GhostFn(g) => {
                                ghost_names.insert(g.sig.name.clone());
                            }
                            ImplMemberKind::Fn(f) => {
                                // A receiverless function is known by the paths a call names
                                // it by: its call path, and `Type::name` in an impl of a spec
                                // for a type (a bare name is resolved through
                                // `CallableNames`). A generic method is also known as
                                // `Type::name`: a call the checker rewrites to that
                                // identifier reaches it by exact key (`generic_methods`),
                                // and a path written in source goes through the resolver.
                                let has_receiver = crate::callable_keys::has_receiver(&f.sig);
                                let keys: Vec<String> = if !has_receiver {
                                    std::iter::once(crate::callable_keys::static_call_path(
                                        imp,
                                        &f.sig.name,
                                    ))
                                    .chain(crate::callable_keys::type_call_path(imp, &f.sig.name))
                                    .collect()
                                } else if !f.sig.generics.is_empty()
                                    && let Some(owner) = imp.receiver_key()
                                {
                                    vec![format!("{}::{}", owner, f.sig.name)]
                                } else {
                                    Vec::new()
                                };
                                let approved = m_unverified
                                    && is_dep
                                    && dep_pol.is_some_and(|d| d.trusted_unverified);
                                if has_receiver {
                                    match keys.first() {
                                        // Its calls are rewritten to this key, so it never
                                        // stands for the bare method name.
                                        Some(key) => fn_sigs.add_generic_method(
                                            key,
                                            &f.sig,
                                            m_unverified,
                                            approved,
                                        ),
                                        None => {
                                            fn_sigs.add_method(&f.sig);
                                            let key = match imp.receiver_key() {
                                                Some(owner) => {
                                                    format!("{}::{}", owner, f.sig.name)
                                                }
                                                _ => f.sig.name.clone(),
                                            };
                                            fn_sigs.add_receiver_method(
                                                key,
                                                &f.sig,
                                                m_unverified,
                                                approved,
                                            );
                                            // A call with explicit brackets (`s.m[!Async]()`)
                                            // is rewritten for any method on a named type.
                                            if let Some(owner) = imp.receiver_key() {
                                                fn_sigs
                                                    .bracketed_methods
                                                    .entry(format!("{}::{}", owner, f.sig.name))
                                                    .or_insert_with(|| f.sig.clone());
                                            }
                                        }
                                    }
                                }
                                for key in keys {
                                    if m_unverified {
                                        unverified_fns.insert(key.clone());
                                        if approved {
                                            approved_unverified_fns.insert(key.clone());
                                        }
                                    }
                                    match fn_sigs.callables.get_mut(&key) {
                                        // A spec declaration (or an earlier member) keeps
                                        // the call path; a call of it runs this body, so it
                                        // is charged this member's effects too.
                                        Some(entry)
                                            if !has_receiver
                                                && !crate::callable_keys::has_receiver(entry) =>
                                        {
                                            merge_effects(entry, &f.sig)
                                        }
                                        Some(_) => {}
                                        None => {
                                            fn_sigs.callables.insert(key, f.sig.clone());
                                        }
                                    }
                                }
                            }
                            _ => {}
                        }
                    }
                }
                TopItemKind::ExternBlock(ex) => {
                    crate::extern_abi::check_block(ex, &mut diagnostics);
                    for sig in &ex.fns {
                        crate::extern_abi::check_contracts(
                            sig,
                            &const_names,
                            &ghost_names,
                            &mut diagnostics,
                        );
                    }
                    for (sig, c_symbol) in ex.bindings() {
                        // A trusted extern is trusted, not proven: it taints `@verified`
                        // callers like an `@unverified` function and carries its own effects.
                        unverified_fns.insert(sig.name.clone());
                        if is_dep && dep_pol.is_some_and(|d| d.trusted_ffi) {
                            approved_unverified_fns.insert(sig.name.clone());
                        }
                        fn_sigs
                            .callables
                            .entry(sig.name.clone())
                            .or_insert_with(|| sig.clone());
                        let audit_sym = if is_dep {
                            display_pkg_symbol(&sig.name, pkg_name)
                        } else {
                            sig.name.clone()
                        };
                        let bound = if c_symbol == sig.name {
                            String::new()
                        } else {
                            format!(" binding C symbol `{c_symbol}`")
                        };
                        let audit_detail = if let Some(pkg) = pkg_name.filter(|_| is_dep) {
                            format!("package `{pkg}`: trusted extern \"{}\"{bound}", ex.abi)
                        } else {
                            format!("trusted extern \"{}\"{bound}", ex.abi)
                        };
                        trust_audit.push(TrustAuditEntry {
                            package: pkg_name.filter(|_| is_dep).map(str::to_string),
                            symbol: audit_sym.clone(),
                            kind: "trusted_ffi".to_string(),
                            detail: audit_detail,
                        });
                        if !sig.effects.iter().any(|e| e.name == "FFI") {
                            diagnostics.push(CheckDiagnostic {
                                file: None,
                                code: "E0314",
                                severity: "error",
                                symbol: audit_sym.clone(),
                                message: format!(
                                    "trusted extern function `{}` must declare `! FFI` effect",
                                    sig.name
                                ),
                                span: sig.span,
                            });
                        }
                        if is_dep && let Some(dp) = dep_pol {
                            if !dp.trusted_ffi {
                                diagnostics.push(CheckDiagnostic {
                                    file: None,
                                    code: "L0102",
                                    severity: "error",
                                    symbol: audit_sym.clone(),
                                    message: format!(
                                        "transitive dependency `{}` contains `trusted extern \"{}\"` (`{}`) without root `[trust]` approval",
                                        dp.package, ex.abi, sig.name
                                    ),
                                    span: sig.span,
                                });
                            }
                            if !dp.allow_effects.contains("FFI") {
                                diagnostics.push(CheckDiagnostic {
                                    file: None,
                                    code: "E0317",
                                    severity: "error",
                                    symbol: audit_sym.clone(),
                                    message: format!(
                                        "dependency `{}` uses `! FFI` via `trusted extern`, which is denied by default; grant `allow_effects = [\"FFI\"]` in root `trout.toml`",
                                        dp.package
                                    ),
                                    span: sig.span,
                                });
                            }
                            check_dep_declared_effects(
                                dp,
                                &audit_sym,
                                &sig.effects,
                                &mut diagnostics,
                            );
                        } else if approved_trust_modules.is_empty()
                            && !dep_pol.is_some_and(|d| d.trusted_ffi)
                        {
                            diagnostics.push(CheckDiagnostic {
                                file: None,
                                code: "L0102",
                                severity: "error",
                                symbol: sig.name.clone(),
                                message: format!(
                                    "trusted extern `{}` requires an approved `[trust]` entry in trout.toml",
                                    sig.name
                                ),
                                span: sig.span,
                            });
                        }
                        check_executable_contracts(
                            &sig.name,
                            &sig.contracts,
                            &ghost_names,
                            &mut diagnostics,
                        );
                    }
                }
                _ => {}
            }
        }
        set_file(&mut diagnostics[found..], file_idx);
    }

    fn_sigs.names = crate::callable_keys::CallableNames::index(files);
    fn_sigs.index_unknown_receivers();
    fn_sigs.check_rewritten_calls(files, &mut diagnostics);
    crate::system_effects::check(
        files,
        pkg_policy,
        &fn_sigs,
        &resolved_calls,
        &mut diagnostics,
    );
    crate::test_refs::check(files, &mut diagnostics);
    crate::duplicates::check(files, &mut diagnostics);
    crate::extern_abi::check_shared_symbols(files, &mut diagnostics);
    crate::stored_functions::check(files, &mut diagnostics);
    for s in &struct_decls {
        let info = compute_struct_layout(s, &struct_layouts);
        struct_layouts.insert(s.name.clone(), info);
    }

    // Pass 2: Check all function implementations and top-level functions
    // (qualified name, verified, package, declaration, file index)
    let mut all_impl_fns: Vec<ImplFn<'_>> = Vec::new();
    for (file_idx, file) in files.iter().enumerate() {
        let found = diagnostics.len();
        let pkg_name = file.package_id.as_deref();
        let dep_pol = pkg_name.and_then(|p| pkg_policy.packages.get(p));
        let is_dep = file.std_module.is_none() && dep_pol.is_some_and(|d| d.is_dependency);

        for item in &file.items {
            let item_unverified = has_attr(&item.attrs, "unverified");
            match &item.kind {
                TopItemKind::Fn(f) => {
                    let is_ver = !item_unverified;
                    let pretty = if is_dep {
                        display_pkg_symbol(&f.sig.name, pkg_name)
                    } else {
                        f.sig.name.clone()
                    };
                    if item_unverified {
                        let detail = if let Some(pkg) = pkg_name.filter(|_| is_dep) {
                            format!("package `{pkg}`: marked @unverified")
                        } else {
                            "marked @unverified".to_string()
                        };
                        trust_audit.push(TrustAuditEntry {
                            package: pkg_name.filter(|_| is_dep).map(str::to_string),
                            symbol: pretty.clone(),
                            kind: "unverified".to_string(),
                            detail,
                        });
                        if is_dep
                            && opts.strict_verify
                            && let Some(dp) = dep_pol
                            && !dp.trusted_unverified
                        {
                            diagnostics.push(CheckDiagnostic {
                                file: None,
                                code: "L0102",
                                severity: "error",
                                symbol: pretty.clone(),
                                message: format!(
                                    "transitive dependency `{}` contains `@unverified` function `{pretty}` without root `[trust]` approval under --strict",
                                    dp.package
                                ),
                                span: f.sig.span,
                            });
                        }
                    }
                    if is_dep && let Some(dp) = dep_pol {
                        check_dep_fn_capabilities(
                            dp,
                            &pretty,
                            f,
                            &fn_sigs,
                            file_idx,
                            &resolved_calls,
                            &mut diagnostics,
                        );
                    }
                    if item.visibility.is_public() {
                        surface.push(build_surface_fn("", &f.sig, is_ver, false));
                    }
                    all_impl_fns.push((f.sig.name.clone(), is_ver, pkg_name, f, file_idx));
                }
                TopItemKind::Impl(imp) => {
                    let prefix = imp.path.display_str();
                    for m in &imp.members {
                        if let ImplMemberKind::Fn(f) = &m.kind {
                            let is_ver = !(item_unverified || has_attr(&m.attrs, "unverified"));
                            let qname = if crate::callable_keys::has_receiver(&f.sig) {
                                format!(
                                    "{}::{}",
                                    imp.receiver_key().unwrap_or_else(|| imp.path.owner_key()),
                                    f.sig.name
                                )
                            } else {
                                format!("{prefix}::{}", f.sig.name)
                            };
                            // The trust audit (and so a release record) names the member by
                            // its report symbol, which keeps impls of one spec apart.
                            let symbol = crate::callable_keys::member_symbol(imp, &f.sig.name);
                            let pretty = if is_dep {
                                display_pkg_symbol(&symbol, pkg_name)
                            } else {
                                symbol
                            };
                            if !is_ver {
                                let detail = if let Some(pkg) = pkg_name.filter(|_| is_dep) {
                                    format!("package `{pkg}`: marked @unverified")
                                } else {
                                    "marked @unverified".to_string()
                                };
                                trust_audit.push(TrustAuditEntry {
                                    package: pkg_name.filter(|_| is_dep).map(str::to_string),
                                    symbol: pretty.clone(),
                                    kind: "unverified".to_string(),
                                    detail,
                                });
                                if is_dep
                                    && opts.strict_verify
                                    && let Some(dp) = dep_pol
                                    && !dp.trusted_unverified
                                {
                                    diagnostics.push(CheckDiagnostic {
                                        file: None,
                                        code: "L0102",
                                        severity: "error",
                                        symbol: pretty.clone(),
                                        message: format!(
                                            "transitive dependency `{}` contains `@unverified` method `{pretty}` without root `[trust]` approval under --strict",
                                            dp.package
                                        ),
                                        span: f.sig.span,
                                    });
                                }
                            }
                            if is_dep && let Some(dp) = dep_pol {
                                check_dep_fn_capabilities(
                                    dp,
                                    &pretty,
                                    f,
                                    &fn_sigs,
                                    file_idx,
                                    &resolved_calls,
                                    &mut diagnostics,
                                );
                            }
                            all_impl_fns.push((qname, is_ver, pkg_name, f, file_idx));
                        }
                    }
                }
                _ => {}
            }
        }
        set_file(&mut diagnostics[found..], file_idx);
    }

    for &(ref qname, is_verified, pkg_name, f, file_idx) in &all_impl_fns {
        let effs: Vec<String> = f.sig.effects.iter().map(format_effect).collect();
        effect_map.insert(qname.clone(), effs);
        let owner = pkg_name
            .filter(|p| pkg_policy.packages.get(*p).is_some_and(|d| d.is_dependency))
            .map(str::to_string);
        let audit_start = trust_audit.len();
        let found = diagnostics.len();

        check_fn_decl(
            qname,
            is_verified,
            f,
            &fn_sigs,
            &ghost_names,
            &unverified_fns,
            &approved_unverified_fns,
            &resolved_calls,
            file_idx,
            opts,
            &mut diagnostics,
            &mut trust_audit,
        );
        set_file(&mut diagnostics[found..], file_idx);
        for entry in &mut trust_audit[audit_start..] {
            entry.package = owner.clone();
        }
    }

    // Reverse-call graph: every function that reaches a trusted or `@unverified` symbol.
    let mut callers: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    let mut caller_owner: BTreeMap<&str, String> = BTreeMap::new();
    for (qname, _, pkg_name, f, file_idx) in &all_impl_fns {
        if let Some(p) =
            pkg_name.filter(|p| pkg_policy.packages.get(*p).is_some_and(|d| d.is_dependency))
        {
            caller_owner.insert(qname, p.to_string());
        }
        visit::block(&f.body, &mut |e| {
            if let ExprKind::Call { callee, .. } = &e.kind {
                let key = resolved_calls
                    .get(&(*file_idx, e.span))
                    .and_then(|r| r.method.as_ref()?.key.clone())
                    .or_else(|| {
                        crate::layout::callee_path(callee).and_then(|p| fn_sigs.names.key(&p))
                    });
                if let Some(key) = key.filter(|k| k != qname) {
                    callers.entry(key).or_default().insert(qname.clone());
                }
            }
        });
    }
    for root in &unverified_fns {
        let mut seen: BTreeSet<&String> = BTreeSet::new();
        let mut queue: Vec<&String> = vec![root];
        while let Some(callee) = queue.pop() {
            for caller in callers.get(callee).into_iter().flatten() {
                if caller != root && seen.insert(caller) {
                    queue.push(caller);
                }
            }
        }
        for caller in seen {
            trust_audit.push(TrustAuditEntry {
                package: caller_owner.get(caller.as_str()).cloned(),
                symbol: display_pkg_symbol(caller, None),
                kind: "reverse_caller".to_string(),
                detail: format!(
                    "transitively calls trusted or @unverified `{}`",
                    display_pkg_symbol(root, None)
                ),
            });
        }
    }

    // Fixed-point Async FutureFrame layout calculation (Spec v0.1 + v0.3 effect-polymorphic async):
    // 1. Collect all concrete `! Async` / `[!E: Async]` functions and discover all `[!E]`
    //    effect-polymorphic combinators instantiated with `Async`.
    let poly_async_targets = discover_poly_async_instantiations(&all_impl_fns, &fn_sigs);
    let mut frames = BTreeMap::new();
    let mut functions = Vec::new();
    for (qname, _, _, f, file_idx) in &all_impl_fns {
        let direct = fn_has_direct_async(&f.sig);
        if !direct && !poly_async_targets.contains(qname) {
            continue;
        }
        let mut targets = BTreeMap::new();
        visit::block(&f.body, &mut |e| {
            if let ExprKind::Call { callee, .. } = &e.kind {
                let key = resolved_calls
                    .get(&(*file_idx, e.span))
                    .and_then(|r| r.method.as_ref()?.key.clone())
                    .or_else(|| {
                        crate::layout::callee_path(callee).and_then(|p| fn_sigs.names.key(&p))
                    });
                if let Some(key) = key {
                    targets.insert(callee.span.start, key);
                }
            }
        });
        let key = if direct {
            qname.clone()
        } else {
            format!("{qname}[!Async]")
        };
        functions.push((key, f, !direct, targets));
    }
    let max_iters = (functions.len() + 2).min(16);
    for _ in 0..max_iters {
        let mut changed = false;
        for (symbol, f, poly, targets) in &functions {
            if let Some(layout) = compute_async_frame_layout_inner(
                f,
                &struct_layouts,
                &frames,
                crate::TargetProfile::LINUX_X64,
                *poly,
                targets,
            ) {
                let key = symbol.replace('.', "::");
                if frames.get(&key) != Some(&layout) {
                    frames.insert(key, layout.clone());
                    changed = true;
                }
                async_frames.insert(symbol.clone(), layout);
            }
        }
        if !changed {
            break;
        }
    }

    if diagnostics.iter().any(|d| d.code == "E0150") {
        surface.clear();
    }

    // Only manifest problems have no place in a source file.
    debug_assert!(
        diagnostics.iter().all(|d| {
            let manifest = d.span == Span::default() && matches!(d.code, "E0317" | "L0102");
            manifest || d.file.is_some() && d.span != Span::default()
        }),
        "a diagnostic has no position: {diagnostics:?}"
    );
    CheckOutput {
        diagnostics,
        surface,
        struct_layouts,
        async_frames,
        trust_audit,
        effect_map,
    }
}

fn check_dep_declared_effects(
    dp: &crate::pkg::DependencyPolicy,
    symbol: &str,
    effects: &[EffectSpec],
    diagnostics: &mut Vec<CheckDiagnostic>,
) {
    for eff in effects {
        if TroutManifest::is_ambient_effect(&eff.name) && !dp.allow_effects.contains(&eff.name) {
            diagnostics.push(CheckDiagnostic {
                file: None,
                code: "E0317",
                severity: "error",
                symbol: symbol.to_string(),
                message: format!(
                    "dependency `{}` uses `! {}`, which is denied by default; grant `allow_effects = [\"{}\"]` in root `trout.toml`",
                    dp.package, eff.name, eff.name
                ),
                span: eff.span,
            });
        }
    }
}

fn check_dep_fn_capabilities(
    dp: &crate::pkg::DependencyPolicy,
    symbol: &str,
    f: &FnDecl,
    sigs: &CallableSigs,
    file_idx: usize,
    resolved_calls: &ResolvedCalls,
    diagnostics: &mut Vec<CheckDiagnostic>,
) {
    let mut reported: BTreeSet<String> = BTreeSet::new();
    for eff in &f.sig.effects {
        if TroutManifest::is_ambient_effect(&eff.name)
            && !dp.allow_effects.contains(&eff.name)
            && reported.insert(eff.name.clone())
        {
            diagnostics.push(CheckDiagnostic {
                file: None,
                code: "E0317",
                severity: "error",
                symbol: symbol.to_string(),
                message: format!(
                    "dependency `{}` uses `! {}`, which is denied by default; grant `allow_effects = [\"{}\"]` in root `trout.toml`",
                    dp.package, eff.name, eff.name
                ),
                span: eff.span,
            });
        }
    }

    // Also inspect the body so omitting `! Net` / `! FS` from a signature cannot bypass E0317.
    visit::block(&f.body, &mut |e| {
        let mut needed: Vec<(&str, Span)> = Vec::new();
        match &e.kind {
            ExprKind::Await(_) | ExprKind::AsyncScope { .. } => needed.push(("Async", e.span)),
            ExprKind::Call { callee, .. } => {
                let constructor = match &callee.kind {
                    ExprKind::Bracket { target, .. } => target.as_ref(),
                    _ => callee,
                };
                let cname = match &constructor.kind {
                    ExprKind::Ident(n) | ExprKind::Field { name: n, .. } => Some(n.clone()),
                    ExprKind::Path(p) => Some(p.display_str()),
                    _ => None,
                };
                let resolved = resolved_calls.get(&(file_idx, e.span));
                let callee_sig = resolved
                    .and_then(|r| r.method.as_ref().map(|m| &m.signature))
                    .or_else(|| sigs.callee(constructor));
                if let Some(res) = resolved {
                    needed.extend(
                        res.effects
                            .iter()
                            .filter(|n| TroutManifest::is_ambient_effect(n))
                            .map(|n| (n.as_str(), e.span)),
                    );
                }
                if let Some(n) = cname {
                    needed.extend(
                        crate::system_effects::host_effects(&n)
                            .iter()
                            .map(|eff| (*eff, e.span)),
                    );
                    if matches!(
                        n.as_str(),
                        "StackPool::virtual"
                            | "StackPool::try_reserve"
                            | "SlotPool::try_reserve"
                            | "SlicePool::try_reserve"
                            | "ArenaPool::try_reserve"
                            | "SharedPool::try_reserve"
                            | "TaskPool::reserve"
                    ) {
                        needed.push(("Mem", e.span));
                    }
                    if let Some(callee_sig) = callee_sig {
                        for ce in &callee_sig.effects {
                            if TroutManifest::is_ambient_effect(&ce.name) {
                                needed.push((ce.name.as_str(), e.span));
                            }
                        }
                    }
                }
            }
            _ => {}
        }
        for (eff, sp) in needed {
            if !dp.allow_effects.contains(eff) && reported.insert(eff.to_string()) {
                diagnostics.push(CheckDiagnostic {
                    file: None,
                    code: "E0317",
                    severity: "error",
                    symbol: symbol.to_string(),
                    message: format!(
                        "dependency `{}` invokes `! {eff}` operation without root `allow_effects = [\"{eff}\"]` grant",
                        dp.package
                    ),
                    span: sp,
                });
            }
        }
    });
}

/// A generic method, as a call the checker rewrote to `Type::name` reaches it.
struct GenericMethod {
    sig: FnSig,
    /// Marked `@unverified`.
    unverified: bool,
    /// `@unverified` in a dependency whose unverified code the root trusts.
    approved: bool,
}

/// A method with a receiver that a `.name()` call of unknown receiver type may reach: a
/// spec method declaration or a non-generic impl method.
struct ReceiverMethod {
    /// `Type::name` (`Spec::name` for a spec declaration), else the bare name: what a
    /// diagnostic calls it.
    key: String,
    sig: FnSig,
    /// Marked `@unverified`.
    unverified: bool,
    /// `@unverified` in a dependency whose unverified code the root trusts.
    approved: bool,
}

/// The signatures a call can reach. A name or path written in source is looked up only
/// through the shared resolver ([`crate::callable_keys::CallableNames`]), so the checker
/// means the definition lowering and the verifier reach. A generic method call the checker
/// itself rewrote ([`generic_method_key`]) is looked up by its exact key and nothing else.
#[derive(Default)]
pub(crate) struct CallableSigs {
    names: crate::callable_keys::CallableNames,
    /// Top-level functions by name, receiverless impl functions and spec declarations by
    /// call path (and `Type::name` for an impl of a spec for a type), and generic methods
    /// by `Type::name` for a path written in source.
    callables: BTreeMap<String, FnSig>,
    /// Methods with a receiver, by name: the base signature (params, contracts) of a
    /// name's `unknown_receiver` entry. A spec declaration replaces an impl method, else
    /// the first impl method is kept. Only `index_unknown_receivers` reads it. A generic
    /// method on a named type is not here: its calls are rewritten, and reach
    /// `generic_methods`.
    methods: BTreeMap<String, FnSig>,
    /// Generic methods on a named type by `Type::name`, for the identifiers the checker
    /// rewrites their calls to. Never consulted for anything written in source.
    generic_methods: BTreeMap<String, GenericMethod>,
    /// Non-generic methods on a named type by `Type::name`: the checker also rewrites a
    /// call of one when it has explicit brackets (`s.m[!Async]()`). Such a rewritten call
    /// is never tainted (as on main).
    bracketed_methods: BTreeMap<String, FnSig>,
    /// Every spec method declaration and non-generic impl method with a receiver, by
    /// name, in declaration order.
    receiver_methods: BTreeMap<String, Vec<ReceiverMethod>>,
    /// What a `.name()` call reaches when it was not rewritten and the typed resolver did
    /// not find its method, its receiver type being unknown (a closure parameter): the
    /// signature `methods` holds for the name, else the first generic method's, with the
    /// effects of every method of that name added (`receiver_methods` and generic
    /// methods). Such a call may be any of them, so it answers for all.
    unknown_receiver: BTreeMap<String, FnSig>,
}

/// Adds to `into` each effect of `from` that `into` does not already name. An effect
/// variable of `from` bounded by `Async` means `Async` outside its function; a variable
/// named like a system effect is charged by that name (as a direct call charges it); any
/// other effect variable means nothing outside its function and is skipped (only system
/// effects and `Async` are charged, and its name could collide with a variable of `into`).
fn merge_effects(into: &mut FnSig, from: &FnSig) {
    for e in &from.effects {
        let var = from
            .generics
            .iter()
            .find(|v| v.is_effect && v.name == e.name);
        let name = match var {
            Some(v) if v.bounds.iter().any(|b| b.last_ident() == "Async") => "Async",
            Some(_) if !crate::system_effects::is_system_effect(&e.name) => continue,
            _ => e.name.as_str(),
        };
        if !into.effects.iter().any(|m| m.name == name) {
            into.effects.push(EffectSpec {
                name: name.to_owned(),
                ..e.clone()
            });
        }
    }
}

/// Of candidate methods `(key, unverified, approved)`, the `@unverified` one a call is
/// charged: one the root does not trust first, so the call is approved only if every
/// tainting candidate is.
fn pick_taint<K>(candidates: impl Iterator<Item = (K, bool, bool)>) -> Option<(K, bool)> {
    let mut fallback = None;
    for (key, _, approved) in candidates.filter(|(_, unverified, _)| *unverified) {
        if !approved {
            return Some((key, false));
        }
        fallback.get_or_insert((key, true));
    }
    fallback
}

/// The key of a generic method call the checker rewrote (`s.m(x)` to `S::m(s, x)`): the
/// rewrite's callee is the single identifier `S::m`. Source cannot spell it, since an
/// identifier token holds no `::` and a written `S::m` is an `ExprKind::Path`.
fn generic_method_key(callee: &Expr) -> Option<&str> {
    match &callee.kind {
        ExprKind::Ident(n) if n.contains("::") => Some(n),
        _ => None,
    }
}

impl CallableSigs {
    /// Adds an impl's method, unless a spec declaration or an earlier method already
    /// took its name (as on main).
    fn add_method(&mut self, sig: &FnSig) {
        self.methods
            .entry(sig.name.clone())
            .or_insert_with(|| sig.clone());
    }

    /// Records a method with a receiver that an unknown-receiver `.name()` call may reach.
    fn add_receiver_method(&mut self, key: String, sig: &FnSig, unverified: bool, approved: bool) {
        self.receiver_methods
            .entry(sig.name.clone())
            .or_default()
            .push(ReceiverMethod {
                key,
                sig: sig.clone(),
                unverified,
                approved,
            });
    }

    /// Adds a generic method under its `Type::name` key. Of two with one key the first
    /// signature is kept and either's `@unverified` taints the key (as on main).
    fn add_generic_method(&mut self, key: &str, sig: &FnSig, unverified: bool, approved: bool) {
        let method = self
            .generic_methods
            .entry(key.to_owned())
            .or_insert_with(|| GenericMethod {
                sig: sig.clone(),
                unverified: false,
                approved: false,
            });
        method.unverified |= unverified;
        method.approved |= approved;
    }

    /// Builds `unknown_receiver`, once every method is known: for every method name, the
    /// first signature with the effects of every method of that name.
    fn index_unknown_receivers(&mut self) {
        let sigs = self
            .receiver_methods
            .values()
            .flatten()
            .map(|m| &m.sig)
            .chain(self.generic_methods.values().map(|m| &m.sig));
        for sig in sigs {
            let merged = self
                .unknown_receiver
                .entry(sig.name.clone())
                .or_insert_with(|| {
                    self.methods
                        .get(&sig.name)
                        .cloned()
                        .unwrap_or_else(|| FnSig {
                            effects: Vec::new(),
                            ..sig.clone()
                        })
                });
            merge_effects(merged, sig);
        }
    }

    /// Refuses (E0216) a rewritten method call whose key names no method on that type,
    /// so no later check can pass by finding no signature for it.
    fn check_rewritten_calls(&self, files: &[SourceFile], diagnostics: &mut Vec<CheckDiagnostic>) {
        let functions = files
            .iter()
            .enumerate()
            .flat_map(|(i, file)| visit::functions(file).into_iter().map(move |f| (i, f)));
        for (file_idx, f) in functions {
            let mut scan = |e: &Expr| {
                if let Some(key) = generic_method_key(e)
                    && !self.generic_methods.contains_key(key)
                    && !self.bracketed_methods.contains_key(key)
                {
                    diagnostics.push(CheckDiagnostic {
                        file: Some(file_idx),
                        code: "E0216",
                        severity: "error",
                        symbol: f.sig.name.clone(),
                        message: format!("call to `{key}` does not name a method"),
                        span: e.span,
                    });
                }
            };
            for c in &f.sig.contracts {
                visit::expr(&c.expr, &mut scan);
            }
            visit::block(&f.body, &mut scan);
        }
    }

    /// The key of a function referred to by `reference` (a bare name or a path), as the
    /// resolver resolves it; `None` when it is ambiguous (E0319).
    pub(crate) fn key(&self, reference: &str) -> Option<String> {
        self.names.key(reference)
    }

    /// The signature of the function `reference` names.
    pub(crate) fn named(&self, reference: &str) -> Option<&FnSig> {
        self.key(reference).and_then(|k| self.callables.get(&k))
    }

    /// The signature of a function used as a value (`apply(f)`, `apply(T::f)`), or of the
    /// generic method a rewritten call names.
    pub(crate) fn value(&self, e: &Expr) -> Option<&FnSig> {
        if let Some(key) = generic_method_key(e) {
            return self
                .generic_methods
                .get(key)
                .map(|m| &m.sig)
                .or_else(|| self.bracketed_methods.get(key));
        }
        match &e.kind {
            ExprKind::Ident(n) => self.named(n),
            ExprKind::Path(p) => self.named(&p.display_str()),
            _ => None,
        }
    }

    /// The signature a call's callee reaches: the method for `x.name(..)` (with the
    /// effects of every method it may be, see `unknown_receiver`), else the named
    /// function.
    pub(crate) fn callee(&self, callee: &Expr) -> Option<&FnSig> {
        match &callee.kind {
            ExprKind::Bracket { target, .. } | ExprKind::Grouped(target) => self.callee(target),
            ExprKind::Field { name, .. } => self.unknown_receiver.get(name),
            _ => self.value(callee),
        }
    }

    /// Whether a receiver method call `.name(args...)` consumes its receiver (`move self`),
    /// disambiguating same-name methods on distinct types by argument count when possible.
    pub(crate) fn receiver_moves(&self, name: &str, arg_count: usize) -> bool {
        if let Some(methods) = self.receiver_methods.get(name) {
            let matching: Vec<_> = methods
                .iter()
                .filter(|m| m.sig.params.len().saturating_sub(1) == arg_count)
                .collect();
            if !matching.is_empty() {
                return matching.iter().any(|m| {
                    matches!(
                        m.sig.params.first(),
                        Some(Param::Receiver {
                            mode: ParamMode::Move,
                            ..
                        })
                    )
                });
            }
        }
        self.unknown_receiver.get(name).is_some_and(|s| {
            matches!(
                s.params.first(),
                Some(Param::Receiver {
                    mode: ParamMode::Move,
                    ..
                })
            )
        })
    }

    /// The method `key` (`Type::name`, named `name`) if it is `@unverified`: its key, and
    /// whether the root trusts it.
    pub(crate) fn unverified_method(&self, key: &str, name: &str) -> Option<(String, bool)> {
        let generic = self
            .generic_methods
            .get(key)
            .map(|m| (m.unverified, m.approved));
        let plain = self
            .receiver_methods
            .get(name)
            .into_iter()
            .flatten()
            .filter(|m| m.key == key)
            .map(|m| (m.unverified, m.approved));
        pick_taint(
            generic
                .into_iter()
                .chain(plain)
                .map(|(unverified, approved)| (key, unverified, approved)),
        )
        .map(|(key, approved)| (key.to_owned(), approved))
    }

    /// The `@unverified` function a call's callee reaches, if it is one: its key, and
    /// whether the root trusts it. A rewritten generic method call is judged by its own
    /// method alone; a `.name()` call that was not rewritten by every method of that name
    /// (generic methods and `receiver_methods`), one the root does not trust first; any
    /// other callee by its resolved key in `unverified` (never an ambiguous reference).
    pub(crate) fn unverified_callee(
        &self,
        callee: &Expr,
        unverified: &BTreeSet<String>,
        approved: &BTreeSet<String>,
    ) -> Option<(String, bool)> {
        if let Some(key) = generic_method_key(callee) {
            let method = self.generic_methods.get(key).filter(|m| m.unverified)?;
            return Some((key.to_owned(), method.approved));
        }
        let key = match &callee.kind {
            ExprKind::Bracket { target, .. } => {
                return self.unverified_callee(target, unverified, approved);
            }
            ExprKind::Field { name, .. } => {
                let generic = self
                    .generic_methods
                    .iter()
                    .filter(|(_, m)| m.sig.name == *name)
                    .map(|(key, m)| (key, m.unverified, m.approved));
                let plain = self
                    .receiver_methods
                    .get(name)
                    .into_iter()
                    .flatten()
                    .map(|m| (&m.key, m.unverified, m.approved));
                return pick_taint(generic.chain(plain))
                    .map(|(key, approved)| (key.clone(), approved));
            }
            ExprKind::Ident(n) => self.key(n),
            ExprKind::Path(p) => self.key(&p.display_str()),
            _ => None,
        }?;
        unverified
            .contains(&key)
            .then(|| (key.clone(), approved.contains(&key)))
    }
}

#[allow(clippy::too_many_arguments)]
fn check_fn_decl(
    qname: &str,
    is_verified: bool,
    f: &FnDecl,
    fn_sigs: &CallableSigs,
    ghost_names: &BTreeSet<String>,
    unverified_fns: &BTreeSet<String>,
    approved_unverified_fns: &BTreeSet<String>,
    resolved_calls: &ResolvedCalls,
    file_idx: usize,
    opts: CheckOptions,
    diagnostics: &mut Vec<CheckDiagnostic>,
    trust_audit: &mut Vec<TrustAuditEntry>,
) {
    // 1. Effect polymorphism bounds check (Spec v0.3: `[!E]` and `[!E: Async]` are allowed;
    //    `[!E: Sync]` forbids Async instantiation; contradictory `[!E: Sync + Async]` is E0313).
    let effect_vars: BTreeSet<&str> = f
        .sig
        .generics
        .iter()
        .filter(|g| g.is_effect)
        .map(|g| g.name.as_str())
        .collect();
    for g in &f.sig.generics {
        if g.is_effect {
            let has_sync = g.bounds.iter().any(|b| b.last_ident() == "Sync");
            let has_async = g.bounds.iter().any(|b| b.last_ident() == "Async");
            if has_sync && has_async {
                diagnostics.push(CheckDiagnostic {
                    file: None,
                    code: "E0313",
                    severity: "error",
                    symbol: qname.to_string(),
                    message: format!(
                        "effect variable `!{}` cannot combine contradictory `Sync` and `Async` bounds",
                        g.name
                    ),
                    span: g.span,
                });
            }
        }
    }

    // 2. Collect pool parameter modes & declared effects
    let mut stack_pools: BTreeMap<String, ParamMode> = BTreeMap::new();
    for p in &f.sig.params {
        if let Param::Named {
            mode,
            name,
            ty: ParamType::StackPool,
            ..
        } = p
        {
            stack_pools.insert(name.clone(), *mode);
        }
    }
    let declared_allocs: BTreeSet<String> = f
        .sig
        .effects
        .iter()
        .filter(|e| e.name == "Alloc")
        .filter_map(|e| e.arg.clone())
        .collect();
    let has_mem_effect = f.sig.effects.iter().any(|e| e.name == "Mem");
    let has_async_effect = fn_has_direct_async(&f.sig);

    // 3. If @unverified, enforce executable contract subset (Spec v0.1 §5.1)
    if !is_verified {
        check_executable_contracts(qname, &f.sig.contracts, ghost_names, diagnostics);
    }

    // 4. Track local pools and path-dependent pool index bindings (`let idx = a.nodes.push(...)`)
    let mut local_pools: BTreeSet<String> = BTreeSet::new();
    let mut subpool_origins: BTreeMap<String, String> = BTreeMap::new();
    let mut idx_roots: BTreeMap<String, String> = BTreeMap::new();

    let mut ctx = FnCheckCtx {
        qname,
        is_verified,
        fn_sigs,
        stack_pools: &stack_pools,
        local_pools: &mut local_pools,
        subpool_origins: &mut subpool_origins,
        idx_roots: &mut idx_roots,
        callback_accesses: BTreeMap::new(),
        declared_allocs: &declared_allocs,
        has_mem_effect,
        has_async_effect,
        effect_vars: &effect_vars,
        unverified_fns,
        approved_unverified_fns,
        resolved_calls,
        file_idx,
        opts,
        diagnostics,
        trust_audit,
    };

    check_block(&f.body, &mut ctx);
}

struct FnCheckCtx<'a> {
    qname: &'a str,
    is_verified: bool,
    fn_sigs: &'a CallableSigs,
    stack_pools: &'a BTreeMap<String, ParamMode>,
    local_pools: &'a mut BTreeSet<String>,
    subpool_origins: &'a mut BTreeMap<String, String>,
    idx_roots: &'a mut BTreeMap<String, String>,
    callback_accesses: BTreeMap<String, BranchAccesses>,
    declared_allocs: &'a BTreeSet<String>,
    has_mem_effect: bool,
    has_async_effect: bool,
    effect_vars: &'a BTreeSet<&'a str>,
    unverified_fns: &'a BTreeSet<String>,
    approved_unverified_fns: &'a BTreeSet<String>,
    /// The typed resolver's calls, and this function's file among them.
    resolved_calls: &'a ResolvedCalls,
    file_idx: usize,
    opts: CheckOptions,
    diagnostics: &'a mut Vec<CheckDiagnostic>,
    trust_audit: &'a mut Vec<TrustAuditEntry>,
}

/// Match a formal type against an argument, retaining one consistent binding
/// per type parameter. The checker and MIR supply their own type representation.
pub fn infer_type_arguments<T: Clone + Eq>(
    formal: &TypeExpr,
    actual: &T,
    generics: &[GenericParam],
    bindings: &mut BTreeMap<String, T>,
    children: for<'a> fn(&'a T, &str) -> Option<&'a [T]>,
) -> Result<(), String> {
    match &formal.kind {
        TypeKind::Named { path, args, .. } => {
            let owner = path.owner_key();
            let name = owner.as_ref();
            if args.is_empty() && generics.iter().any(|g| !g.is_effect && g.name == name) {
                match bindings.get(name) {
                    Some(bound) if bound != actual => {
                        return Err(format!("conflicting types for type parameter `{name}`"));
                    }
                    None => {
                        bindings.insert(name.to_owned(), actual.clone());
                    }
                    _ => {}
                }
            } else if let Some(parts) = children(actual, name) {
                let formals = args.iter().filter_map(|a| match a {
                    TypeArg::Type(t) => Some(t),
                    TypeArg::Effect(_) => None,
                });
                for (f, a) in formals.zip(parts) {
                    infer_type_arguments(f, a, generics, bindings, children)?;
                }
            }
        }
        TypeKind::Tuple(items) => {
            if let Some(parts) = children(actual, "()") {
                for (f, a) in items.iter().zip(parts) {
                    infer_type_arguments(f, a, generics, bindings, children)?;
                }
            }
        }
        _ => {}
    }
    Ok(())
}

pub fn cannot_infer(param: &str) -> String {
    format!("cannot infer type parameter `{param}`; specify the type arguments explicitly")
}

/// Brackets on a method supply its own type arguments. Its impl arguments
/// come from matching the receiver, regardless of the method's bracket list.
pub fn explicit_bindings<T: Clone>(
    name: &str,
    generics: &[GenericParam],
    explicit: &[T],
) -> Result<BTreeMap<String, T>, String> {
    let params = generics.iter().filter(|g| !g.is_effect);
    if !explicit.is_empty() && explicit.len() != params.clone().count() {
        return Err(format!(
            "`{name}` expects {} explicit type arguments, got {}",
            params.count(),
            explicit.len()
        ));
    }
    Ok(params
        .zip(explicit)
        .map(|(g, t)| (g.name.clone(), t.clone()))
        .collect())
}

// Region names belong to the pool checker. Type argument inference compares the
// value type and its arguments independently of spelling, spans and region names.
#[derive(Clone, Debug, PartialEq, Eq)]
struct ValueType {
    name: String,
    args: Vec<Self>,
}

impl ValueType {
    fn named(name: &str) -> Self {
        Self {
            name: name.into(),
            args: Vec::new(),
        }
    }

    fn from_ast(ty: &TypeExpr, bindings: &BTreeMap<String, Self>) -> Option<Self> {
        match &ty.kind {
            TypeKind::Named {
                path, args, member, ..
            } => {
                let owner = path.owner_key();
                let name = owner.as_ref();
                if let Some(member) = member {
                    return Some(Self::named(&format!("{name}.{member}")));
                }
                if args.is_empty()
                    && let Some(bound) = bindings.get(name)
                {
                    return Some(bound.clone());
                }
                Some(Self {
                    name: name.into(),
                    args: args
                        .iter()
                        .filter_map(|a| match a {
                            TypeArg::Type(t) => Some(Self::from_ast(t, bindings)),
                            TypeArg::Effect(_) => None,
                        })
                        .collect::<Option<_>>()?,
                })
            }
            TypeKind::Tuple(items) => Some(Self {
                name: "()".into(),
                args: items
                    .iter()
                    .map(|t| Self::from_ast(t, bindings))
                    .collect::<Option<_>>()?,
            }),
            TypeKind::Array { elem, .. } => Some(Self {
                name: "[]".into(),
                args: vec![Self::from_ast(elem, bindings)?],
            }),
            TypeKind::Dyn(path) => Some(Self::named(&format!("dyn {}", path.owner_key()))),
            TypeKind::Fn { .. } => Some(Self::named("fn")),
        }
    }

    fn children<'a>(&'a self, name: &str) -> Option<&'a [Self]> {
        (self.name == name).then_some(&self.args)
    }

    fn contains(&self, name: &str) -> bool {
        self.name == name || self.args.iter().any(|a| a.contains(name))
    }

    fn contains_buffer(&self) -> bool {
        crate::bytes_freeze::is_buffer_name(&self.name)
            || self.args.iter().any(Self::contains_buffer)
    }

    fn is_integer(&self) -> bool {
        matches!(
            self.name.as_str(),
            "i8" | "i16"
                | "i32"
                | "i64"
                | "i128"
                | "int"
                | "isize"
                | "u8"
                | "u16"
                | "u32"
                | "u64"
                | "u128"
                | "usize"
        )
    }

    fn is_float(&self) -> bool {
        matches!(self.name.as_str(), "f32" | "f64")
    }
}

#[derive(Clone)]
struct CallDecl<'a> {
    sig: &'a FnSig,
    receiver: Option<TypeExpr>,
}

#[derive(Debug, Default, Clone)]
pub(crate) struct ResolvedCall {
    pub(crate) method: Option<ResolvedMethod>,
    pub(crate) effects: Vec<String>,
}

#[derive(Debug, Clone)]
pub(crate) struct ResolvedMethod {
    pub(crate) signature: FnSig,
    /// `Type::name` of the one method a call on a concrete receiver runs; `None` for a
    /// call through a spec-bounded type parameter, which may run any impl.
    pub(crate) key: Option<String>,
    /// Whether the instantiated return type may carry a Bytes or Writer alias.
    pub(crate) returns_buffer: bool,
}

#[derive(Default)]
struct CallIndex<'a> {
    privacy: privacy::Privacy<'a>,
    functions: BTreeMap<String, CallDecl<'a>>,
    statics: BTreeMap<String, CallDecl<'a>>,
    consts: BTreeMap<String, ValueType>,
    structs: BTreeMap<String, &'a StructDecl>,
    enums: BTreeMap<String, &'a EnumDecl>,
    /// Every enum that declares each variant name, in declaration order, and whether that
    /// enum is declared in a std file.
    variants: BTreeMap<String, Vec<(String, bool)>>,
    specs: BTreeMap<std::borrow::Cow<'a, str>, &'a SpecDecl>,
    implementations: BTreeSet<(std::borrow::Cow<'a, str>, std::borrow::Cow<'a, str>)>,
    names: crate::callable_keys::CallableNames,
    /// `trusted extern` signatures by C symbol; they take priority over Trout functions.
    externs: BTreeMap<String, &'a FnSig>,
}

impl<'a> CallIndex<'a> {
    fn new(files: &'a [SourceFile]) -> Self {
        let mut index = Self {
            privacy: privacy::Privacy::new(files),
            ..Self::default()
        };
        for (f, item) in files
            .iter()
            .flat_map(|f| f.items.iter().map(move |i| (f, i)))
        {
            let std_file = f.std_module.is_some();
            match &item.kind {
                TopItemKind::Const(c) => {
                    if let Some(ty) = ValueType::from_ast(&c.ty, &BTreeMap::new()) {
                        index.consts.insert(c.name.clone(), ty);
                    }
                }
                TopItemKind::Struct(s) => {
                    index.structs.insert(s.name.clone(), s);
                }
                TopItemKind::Enum(e) => {
                    index.add_variants(e, std_file);
                    index.enums.insert(e.name.clone(), e);
                }
                TopItemKind::Impl(i) => {
                    if let Some(TypeExpr {
                        kind: TypeKind::Named { path, .. },
                        ..
                    }) = &i.for_type
                    {
                        index
                            .implementations
                            .insert((path.owner_key(), i.path.owner_key()));
                    }
                    for m in &i.members {
                        if let ImplMemberKind::Fn(f) = &m.kind {
                            if crate::callable_keys::has_receiver(&f.sig) {
                                index.insert(&f.sig, Some(i));
                            } else {
                                let decl = CallDecl {
                                    sig: &f.sig,
                                    receiver: None,
                                };
                                let path = crate::callable_keys::static_call_path(i, &f.sig.name);
                                for key in std::iter::once(path)
                                    .chain(crate::callable_keys::type_call_path(i, &f.sig.name))
                                {
                                    index.statics.entry(key).or_insert(decl.clone());
                                }
                            }
                        }
                    }
                }
                TopItemKind::ExternBlock(ex) => {
                    for sig in &ex.fns {
                        index.externs.entry(sig.name.clone()).or_insert(sig);
                    }
                }
                TopItemKind::Spec(s) => {
                    index.specs.insert(s.path.owner_key(), s);
                    for m in &s.members {
                        match &m.kind {
                            SpecMemberKind::Struct(s) => {
                                index.structs.insert(s.name.clone(), s);
                            }
                            SpecMemberKind::Enum(e) => index.add_variants(e, std_file),
                            _ => {}
                        }
                    }
                }
                _ => {}
            }
        }
        for item in files.iter().flat_map(|f| &f.items) {
            if let TopItemKind::Fn(f) = &item.kind {
                index.insert(&f.sig, None);
            }
        }
        index.names = crate::callable_keys::CallableNames::index(files);
        index
    }

    fn add_variants(&mut self, e: &EnumDecl, std_file: bool) {
        for v in e.variants.iter().filter(|v| !v.shadows_builtin) {
            let enums = self.variants.entry(v.name.clone()).or_default();
            if !enums.iter().any(|(n, _)| n == &e.name) {
                enums.push((e.name.clone(), std_file));
            }
        }
    }

    /// The enums a bare variant name can build: the built-in `Option` or `Result` for
    /// `Some`, `None`, `Ok` and `Err`, then every other declared enum with the variant. An
    /// enum declared under the built-in's own name is that one candidate, not a second one.
    /// In std code (`std_code`) user enums are not candidates, so a user enum never makes
    /// std ambiguous.
    fn variant_candidates(&self, variant: &str, std_code: bool) -> Vec<String> {
        let builtin = builtin_variant_owner(variant);
        builtin
            .map(str::to_owned)
            .into_iter()
            .chain(
                self.variants
                    .get(variant)
                    .into_iter()
                    .flatten()
                    .filter(|(e, std_enum)| (*std_enum || !std_code) && builtin != Some(e.as_str()))
                    .map(|(e, _)| e.clone()),
            )
            .collect()
    }

    /// The payload types of `enum_name::variant`, instantiated from `outer` when it names
    /// that enum.
    fn variant_fields(
        &self,
        enum_name: &str,
        variant: &str,
        outer: Option<&ValueType>,
    ) -> Vec<Option<ValueType>> {
        let outer = outer.filter(|t| t.name == enum_name);
        match (enum_name, variant) {
            ("Option", "Some") | ("Result", "Ok") => {
                vec![outer.and_then(|t| t.args.first()).cloned()]
            }
            ("Result", "Err") => vec![outer.and_then(|t| t.args.get(1)).cloned()],
            _ => {
                let Some(decl) = self.enums.get(enum_name) else {
                    return Vec::new();
                };
                let Some(v) = decl.variants.iter().find(|v| v.name == variant) else {
                    return Vec::new();
                };
                let bindings = outer
                    .map(|t| {
                        decl.generics
                            .iter()
                            .filter(|g| !g.is_effect)
                            .zip(&t.args)
                            .map(|(g, a)| (g.name.clone(), a.clone()))
                            .collect()
                    })
                    .unwrap_or_default();
                v.fields
                    .iter()
                    .map(|f| ValueType::from_ast(f, &bindings))
                    .collect()
            }
        }
    }

    fn implements(&self, ty: &str, bound: &str) -> bool {
        if self.implementations.contains(&(ty.into(), bound.into())) {
            return true;
        }
        let Some(spec) = self.specs.get(bound) else {
            return false;
        };
        let mut required = spec
            .members
            .iter()
            .filter_map(|m| match &m.kind {
                SpecMemberKind::FnSig(f)
                    if matches!(f.params.first(), Some(Param::Receiver { .. })) =>
                {
                    Some(&f.name)
                }
                _ => None,
            })
            .peekable();
        required.peek().is_some()
            && required.all(|method| self.functions.contains_key(&format!("{ty}::{method}")))
    }

    fn insert(&mut self, sig: &'a FnSig, owner: Option<&ImplDecl>) {
        let receiver = owner
            .filter(|_| matches!(sig.params.first(), Some(Param::Receiver { .. })))
            .map(ImplDecl::receiver_type);
        let name = match receiver.as_ref().map(|r| &r.kind) {
            Some(TypeKind::Named { path, .. }) => format!("{}::{}", path.owner_key(), sig.name),
            _ => sig.name.clone(),
        };
        self.functions.insert(name, CallDecl { sig, receiver });
    }
}

struct CallChecker<'a> {
    contract_visibility: Visibility,
    member_callees: HashSet<Span>,
    generics: &'a [GenericParam],
    thread_library: bool,
    index: &'a CallIndex<'a>,
    file_idx: usize,
    symbol: &'a str,
    // Even a local with an unknown type shadows a static namespace.
    locals: BTreeMap<String, Option<ValueType>>,
    types: HashMap<Span, ValueType>,
    // Calls whose resolved callee declares no return type, so they evaluate to unit.
    unit_calls: HashSet<Span>,
    /// Checking a function declared in a std file.
    std_code: bool,
    /// The declared return type that `return` values and the body's tail are expected to have.
    ret: Option<ValueType>,
    /// Bare variant names that several enums declare and no expected type has settled yet.
    pending_variants: Vec<PendingVariant>,
    resolved_calls: &'a mut ResolvedCalls,
    diagnostics: &'a mut Vec<CheckDiagnostic>,
    scope_var: Option<String>,
    /// How the function's own callback parameters pass their arguments.
    callback_modes: BTreeMap<String, Vec<ParamMode>>,
    /// Parameter types of closure arguments, by the closure's position.
    closure_params: HashMap<Span, Vec<Option<ValueType>>>,
}

/// A bare use of a variant name that more than one enum declares.
struct PendingVariant {
    span: Span,
    name: String,
    candidates: Vec<String>,
}

impl<'a> CallChecker<'a> {
    /// Holds a bare variant use that several enums declare until an expected type settles it.
    fn note_bare_variant(&mut self, span: Span, name: &str) {
        let candidates = self.index.variant_candidates(name, self.std_code);
        if candidates.len() > 1 {
            self.pending_variants.push(PendingVariant {
                span,
                name: name.to_owned(),
                candidates,
            });
        }
    }

    /// Settles the pending variant at `span` when `ty` names one of its candidate enums.
    fn settle_variant(&mut self, span: Span, ty: &ValueType) {
        self.pending_variants.retain(|p| {
            p.span != span
                || !(p.candidates.contains(&ty.name)
                    || self
                        .index
                        .enums
                        .get(&ty.name)
                        .is_some_and(|e| e.variants.iter().any(|v| v.name == p.name)))
        });
    }

    /// The enum and variant a constructor call builds: the qualifier of `Enum::Variant(..)`,
    /// else the expected enum of a pending bare name, else the only enum that declares it.
    fn variant_target(
        &self,
        span: Span,
        callee: &Expr,
        expected: Option<&ValueType>,
    ) -> Option<(String, String)> {
        match &callee.kind {
            ExprKind::Ident(n) => {
                if let Some(ty) = expected
                    && self
                        .index
                        .enums
                        .get(&ty.name)
                        .is_some_and(|e| e.variants.iter().any(|v| v.name == *n))
                {
                    return Some((ty.name.clone(), n.clone()));
                }
                if let Some(p) = self.pending_variants.iter().find(|p| p.span == span) {
                    let ty = expected.filter(|t| p.candidates.contains(&t.name))?;
                    return Some((ty.name.clone(), n.clone()));
                }
                match self.index.variant_candidates(n, self.std_code).as_slice() {
                    [only] => Some((only.clone(), n.clone())),
                    _ => None,
                }
            }
            ExprKind::Path(p) if p.segments.len() >= 2 => {
                let enum_name = &p.segments[p.segments.len() - 2].name;
                let known = matches!(enum_name.as_str(), "Option" | "Result")
                    || self.index.enums.contains_key(enum_name);
                known.then(|| (enum_name.clone(), p.last_ident().to_owned()))
            }
            _ => None,
        }
    }

    /// Passes the expected type of `e` down to the bare variants it evaluates to, the way
    /// lowering does: through blocks, `if` and `match` arms, and variant payloads.
    fn expect(&mut self, e: &Expr, ty: &ValueType) {
        match &e.kind {
            ExprKind::Grouped(x) => self.expect(x, ty),
            ExprKind::Block(b) => self.expect_tail(b, ty),
            ExprKind::If {
                then_branch,
                else_branch,
                ..
            } => {
                self.expect_tail(then_branch, ty);
                if let Some(other) = else_branch {
                    self.expect(other, ty);
                }
            }
            ExprKind::Match { arms, .. } => {
                for arm in arms {
                    self.expect(&arm.body, ty);
                }
            }
            ExprKind::Ident(_) => self.settle_variant(e.span, ty),
            ExprKind::StructLit { path, fields } => self.expect_fields(path, fields, Some(ty)),
            ExprKind::Call { callee, args } => {
                if let Some((enum_name, variant)) = self.variant_target(e.span, callee, Some(ty)) {
                    self.settle_variant(e.span, ty);
                    self.expect_payload(&enum_name, &variant, args, Some(ty));
                }
            }
            _ => {}
        }
    }

    /// Expected types of struct literal fields. The struct's type parameters bind from
    /// `outer` when it names the struct, then from earlier fields whose types are known.
    fn expect_fields(&mut self, path: &Path, fields: &[StructLitField], outer: Option<&ValueType>) {
        let Some(decl) = self.index.structs.get(path.owner_key().as_ref()) else {
            return;
        };
        let mut bindings: BTreeMap<String, ValueType> = outer
            .filter(|t| t.name == decl.name)
            .map(|t| {
                decl.generics
                    .iter()
                    .filter(|g| !g.is_effect)
                    .zip(&t.args)
                    .map(|(g, a)| (g.name.clone(), a.clone()))
                    .collect()
            })
            .unwrap_or_default();
        // Lowering binds in source order, so a field sees only earlier fields' types.
        for field in fields {
            let Some(formal) = decl.fields.iter().find(|f| f.name == field.name) else {
                continue;
            };
            if let Some(ty) = ValueType::from_ast(&formal.ty, &bindings) {
                self.expect(&field.value, &ty);
            }
            if let Some(actual) = self.types.get(&field.value.span) {
                let mut inferred = bindings.clone();
                if infer_type_arguments(
                    &formal.ty,
                    actual,
                    &decl.generics,
                    &mut inferred,
                    ValueType::children,
                )
                .is_ok()
                {
                    bindings = inferred;
                }
            }
        }
    }

    fn field_error(&mut self, message: String, span: Span) {
        self.diagnostics.push(CheckDiagnostic {
            file: None,
            code: "E0322",
            severity: "error",
            symbol: self.symbol.into(),
            message,
            span,
        });
    }

    fn check_literal_fields(&mut self, path: &Path, fields: &[StructLitField], span: Span) {
        let Some(decl) = self.index.structs.get(path.owner_key().as_ref()) else {
            return;
        };
        let name = &decl.name;
        let mut errors = Vec::new();
        for (i, field) in fields.iter().enumerate() {
            if !decl.fields.iter().any(|f| f.name == field.name) {
                errors.push((
                    format!("unknown field `{}` in `{name}`", field.name),
                    field.span,
                ));
            } else if fields[..i].iter().any(|f| f.name == field.name) {
                errors.push((
                    format!("field `{}` is set twice in `{name}`", field.name),
                    field.span,
                ));
            }
        }
        for f in &decl.fields {
            if !fields.iter().any(|given| given.name == f.name) {
                errors.push((format!("missing field `{}` in `{name}`", f.name), span));
            }
        }
        for (message, span) in errors {
            self.field_error(message, span);
        }
    }

    fn expect_tail(&mut self, b: &Block, ty: &ValueType) {
        if let Some(tail) = &b.tail {
            self.expect(tail, ty);
        }
    }

    fn expect_payload(
        &mut self,
        enum_name: &str,
        variant: &str,
        args: &[CallArg],
        outer: Option<&ValueType>,
    ) {
        let fields = self.index.variant_fields(enum_name, variant, outer);
        for (field, arg) in fields.iter().zip(args) {
            if let Some(ty) = field {
                self.expect(&arg.expr, ty);
            }
        }
    }

    /// Checks a call of a `trusted extern` function against its declared C signature.
    fn check_extern_call(
        &mut self,
        call_span: Span,
        sig: &FnSig,
        args: &[CallArg],
    ) -> Result<Option<ValueType>, String> {
        if args.len() != sig.params.len() {
            return Err(format!(
                "`trusted extern` function `{}` expects {} arguments, got {}",
                sig.name,
                sig.params.len(),
                args.len()
            ));
        }
        for (param, arg) in sig.params.iter().zip(args) {
            let Param::Named {
                name,
                ty: ParamType::Type(formal),
                ..
            } = param
            else {
                continue;
            };
            if arg.mode != ParamMode::In {
                return Err(format!(
                    "`trusted extern` function `{}` takes parameter `{name}` by value",
                    sig.name
                ));
            }
            let Some(expected) = ValueType::from_ast(formal, &BTreeMap::new()) else {
                continue;
            };
            self.expect(&arg.expr, &expected);
            if let Some(actual) = self.types.get(&arg.expr.span) {
                let literal_fits = (expected.is_integer()
                    && matches!(arg.expr.kind, ExprKind::IntLit(_)))
                    || (expected.is_float() && matches!(arg.expr.kind, ExprKind::FloatLit(_)));
                if !literal_fits && *actual != expected {
                    return Err(format!(
                        "expected `{}` for `{name}` of `trusted extern` function `{}`, found `{}`",
                        expected.name, sig.name, actual.name
                    ));
                }
            }
        }
        if sig.ret_type.is_none() {
            self.unit_calls.insert(call_span);
        }
        Ok(sig
            .ret_type
            .as_ref()
            .and_then(|t| ValueType::from_ast(t, &BTreeMap::new())))
    }

    /// Expected types of call arguments, from the parameters with the bindings known so far.
    fn expect_args(
        &mut self,
        params: &[Param],
        args: &[CallArg],
        bindings: &BTreeMap<String, ValueType>,
    ) {
        for (param, arg) in params.iter().zip(args) {
            if let Param::Named {
                ty: ParamType::Type(formal),
                ..
            } = param
                && let Some(ty) = ValueType::from_ast(formal, bindings)
            {
                self.expect(&arg.expr, &ty);
            }
        }
    }

    /// Reports every bare variant use that no expected type settled (`E0180`).
    fn report_ambiguous_variants(&mut self) {
        for p in std::mem::take(&mut self.pending_variants) {
            let enums = p
                .candidates
                .iter()
                .map(|c| format!("`{c}`"))
                .collect::<Vec<_>>();
            let (last, rest) = enums.split_last().expect("two or more candidates");
            let quantifier = if rest.len() == 1 { "both" } else { "all" };
            let qualified = p
                .candidates
                .iter()
                .map(|c| format!("`{c}::{}`", p.name))
                .collect::<Vec<_>>()
                .join(" or ");
            self.diagnostics.push(CheckDiagnostic {
                file: None,
                code: "E0180",
                severity: "error",
                symbol: self.symbol.into(),
                span: p.span,
                message: format!(
                    "variant `{}` is ambiguous: {} and {last} {quantifier} declare it, and no expected type chooses one; write {qualified}",
                    p.name,
                    rest.join(", "),
                ),
            });
        }
    }

    fn bind(&mut self, pat: &Pattern, ty: Option<&ValueType>) {
        match pat {
            Pattern::Ident(n, _) | Pattern::MutIdent(n, _) => {
                self.locals.insert(n.clone(), ty.cloned());
            }
            Pattern::Tuple(items, _) => {
                for (i, p) in items.iter().enumerate() {
                    self.bind(p, ty.and_then(|t| t.args.get(i)));
                }
            }
            Pattern::Variant { path, args, .. } => {
                let vname = path.last_ident();
                if let Some(t) = ty {
                    if let Some(inner) = match (t.name.as_str(), vname) {
                        ("Option", "Some") | ("Result", "Ok") => t.args.first(),
                        ("Result", "Err") => t.args.get(1),
                        _ => None,
                    } {
                        for p in args {
                            self.bind(p, Some(inner));
                        }
                        return;
                    }
                    if let Some(e) = self.index.enums.get(&t.name)
                        && let Some(v) = e.variants.iter().find(|v| v.name == vname)
                    {
                        let bindings: BTreeMap<String, ValueType> = e
                            .generics
                            .iter()
                            .filter(|g| !g.is_effect)
                            .map(|g| g.name.clone())
                            .zip(t.args.iter().cloned())
                            .collect();
                        for (i, p) in args.iter().enumerate() {
                            let fty = v
                                .fields
                                .get(i)
                                .and_then(|ft| ValueType::from_ast(ft, &bindings));
                            self.bind(p, fty.as_ref());
                        }
                        return;
                    }
                }
                for p in args {
                    self.bind(p, None);
                }
            }
            _ => {}
        }
    }

    /// True when `e` is known to evaluate to unit: a loop, `()`, a call whose callee declares
    /// no return type, a block that ends without a tail, an `if` without `else`, a `match` or
    /// `if`/`else` with a unit arm, or an expression whose inferred type is the empty tuple.
    fn is_unit_expr(&self, e: &Expr) -> bool {
        match &e.kind {
            ExprKind::While { .. } | ExprKind::For { .. } => true,
            ExprKind::Tuple(items) => items.is_empty(),
            ExprKind::Grouped(x) => self.is_unit_expr(x),
            ExprKind::Block(b) => self.is_unit_block(b),
            ExprKind::If {
                then_branch,
                else_branch,
                ..
            } => match else_branch {
                None => true,
                Some(other) => self.is_unit_block(then_branch) || self.is_unit_expr(other),
            },
            ExprKind::Match { arms, .. } => arms.iter().any(|a| self.is_unit_expr(&a.body)),
            ExprKind::Call { .. } if self.unit_calls.contains(&e.span) => true,
            _ => self
                .types
                .get(&e.span)
                .is_some_and(|t| t.name == "()" && t.args.is_empty()),
        }
    }

    /// A block is unit when its tail is, or when it has no tail and does not end by leaving
    /// the enclosing code.
    fn is_unit_block(&self, b: &Block) -> bool {
        match &b.tail {
            Some(tail) => self.is_unit_expr(tail),
            None => !matches!(
                b.stmts.last().map(|s| &s.kind),
                Some(StmtKind::Expr(Expr {
                    kind: ExprKind::Return(_) | ExprKind::Break | ExprKind::Continue,
                    ..
                }))
            ),
        }
    }

    fn value_type(&self, e: &Expr) -> Option<ValueType> {
        let known = |x: &Expr| self.types.get(&x.span).cloned();
        match &e.kind {
            ExprKind::Ident(n) => {
                if let Some(local) = self.locals.get(n) {
                    local.clone()
                } else {
                    self.index.consts.get(n).cloned()
                }
            }
            ExprKind::Path(p) => {
                if p.segments.len() == 2
                    && matches!(p.segments[1].name.as_str(), "MIN" | "MAX")
                    && (is_integer_type_name(&p.segments[0].name)
                        || matches!(p.segments[0].name.as_str(), "f32" | "f64"))
                {
                    return Some(ValueType::named(&p.segments[0].name));
                }
                self.index.consts.get(p.last_ident()).cloned()
            }
            ExprKind::SelfRef => self.locals.get("self")?.clone(),
            ExprKind::IntLit(_) => Some(ValueType::named("i64")),
            ExprKind::FloatLit(_) => Some(ValueType::named("f64")),
            ExprKind::BoolLit(_) => Some(ValueType::named("bool")),
            ExprKind::StringLit(_) => Some(ValueType::named("Str")),
            ExprKind::Cast { ty, .. } => ValueType::from_ast(ty, &BTreeMap::new()),
            ExprKind::Grouped(x) | ExprKind::Unary { expr: x, .. } | ExprKind::Await(x) => known(x),
            ExprKind::Binary { op, lhs, rhs } => match op {
                BinOp::Eq
                | BinOp::Ne
                | BinOp::Lt
                | BinOp::Le
                | BinOp::Gt
                | BinOp::Ge
                | BinOp::And
                | BinOp::Or => Some(ValueType::named("bool")),
                BinOp::AddChk | BinOp::SubChk | BinOp::MulChk => {
                    let inner = if matches!(lhs.kind, ExprKind::IntLit(_)) {
                        known(rhs).or_else(|| known(lhs))?
                    } else {
                        known(lhs)?
                    };
                    Some(ValueType {
                        name: "Option".into(),
                        args: vec![inner],
                    })
                }
                BinOp::Add
                | BinOp::Sub
                | BinOp::Mul
                | BinOp::Div
                | BinOp::Rem
                | BinOp::AddWrap
                | BinOp::SubWrap
                | BinOp::MulWrap
                | BinOp::AddSat
                | BinOp::SubSat
                | BinOp::MulSat
                | BinOp::BitAnd
                | BinOp::BitOr
                | BinOp::BitXor => {
                    if matches!(lhs.kind, ExprKind::IntLit(_) | ExprKind::FloatLit(_)) {
                        known(rhs).or_else(|| known(lhs))
                    } else {
                        known(lhs)
                    }
                }
                BinOp::Range => None,
                _ => known(lhs),
            },
            ExprKind::Tuple(items) => Some(ValueType {
                name: "()".into(),
                args: items.iter().map(known).collect::<Option<_>>()?,
            }),
            ExprKind::ArrayLit(items) => Some(ValueType {
                name: "Slice".into(),
                args: vec![known(items.first()?)?],
            }),
            ExprKind::Try(x) | ExprKind::Bracket { target: x, .. } => {
                known(x)?.args.first().cloned()
            }
            ExprKind::Block(b) | ExprKind::If { then_branch: b, .. } => {
                b.tail.as_deref().and_then(known)
            }
            ExprKind::Match { arms, .. } => arms.iter().find_map(|a| known(&a.body)),
            ExprKind::Field { target, name } => {
                let parent = known(target)?;
                let decl = self
                    .index
                    .structs
                    .get(self.index.privacy.concrete(&parent.name))?;
                let field = decl.fields.iter().find(|f| &f.name == name)?;
                let bindings = decl
                    .generics
                    .iter()
                    .filter(|g| !g.is_effect)
                    .zip(parent.args)
                    .map(|(g, a)| (g.name.clone(), a))
                    .collect();
                ValueType::from_ast(&field.ty, &bindings)
            }
            ExprKind::StructLit { path, fields } => {
                let decl = self.index.structs.get(path.owner_key().as_ref())?;
                let mut bindings = BTreeMap::new();
                for field in fields {
                    if let Some(f) = decl.fields.iter().find(|f| f.name == field.name)
                        && let Some(actual) = known(&field.value)
                    {
                        infer_type_arguments(
                            &f.ty,
                            &actual,
                            &decl.generics,
                            &mut bindings,
                            ValueType::children,
                        )
                        .ok()?;
                    }
                }
                let args = decl
                    .generics
                    .iter()
                    .filter(|g| !g.is_effect)
                    .map(|g| bindings.remove(&g.name))
                    .collect::<Option<_>>()?;
                Some(ValueType {
                    name: decl.name.clone(),
                    args,
                })
            }
            _ => None,
        }
    }

    /// The functions called `name` in the bounds of a type parameter, each with its spec.
    fn bound_functions(
        &self,
        parameter: &str,
        name: &str,
        receiver: bool,
    ) -> Option<Vec<(&'a SpecDecl, &'a FnSig)>> {
        let param = self
            .generics
            .iter()
            .find(|g| !g.is_effect && g.name == parameter)?;
        let specs = param
            .bounds
            .iter()
            .filter_map(|p| self.index.specs.get(&p.owner_key()).copied());
        let functions = specs.flat_map(|spec| {
            spec.members.iter().filter_map(move |m| match &m.kind {
                SpecMemberKind::FnSig(sig)
                    if sig.name == name && crate::callable_keys::has_receiver(sig) == receiver =>
                {
                    Some((spec, sig))
                }
                _ => None,
            })
        });
        Some(functions.collect())
    }

    /// `A::name(...)`, where `A` is a type parameter: the one function its bounds declare.
    fn bounded_static(
        &mut self,
        call_span: Span,
        path: &Path,
        args: &[CallArg],
    ) -> Result<Option<Option<ValueType>>, String> {
        let [parameter, name] = path.segments.as_slice() else {
            return Ok(None);
        };
        let (parameter, name) = (&parameter.name, &name.name);
        let Some(found) = self.bound_functions(parameter, name, false) else {
            return Ok(None);
        };
        let sig = match found.as_slice() {
            [(_, sig)] => *sig,
            [] => {
                return Err(format!(
                    "no bound of `{parameter}` declares a function `{name}` without `self`"
                ));
            }
            [(a, _), (b, _), ..] => {
                return Err(format!(
                    "`{parameter}::{name}` is ambiguous: both `{}` and `{}` declare it",
                    source_name(&a.path.display_str()),
                    source_name(&b.path.display_str())
                ));
            }
        };
        let modes = sig.params.iter().map(|p| match p {
            Param::Named { mode, .. } | Param::Receiver { mode, .. } => mode,
        });
        if sig.params.len() != args.len() {
            return Err(format!(
                "`{parameter}::{name}` expects {} arguments, got {}",
                sig.params.len(),
                args.len()
            ));
        }
        if !modes.copied().eq(args.iter().map(|a| a.mode)) {
            return Err(format!(
                "`{parameter}::{name}` requires its declared argument passing modes"
            ));
        }
        let own = ValueType::named(parameter);
        let (resolved, result) = self.bounded_call(&own, sig, std::iter::empty());
        let bindings = BTreeMap::from([("Self".into(), own)]);
        self.expect_args(&sig.params, args, &bindings);
        if sig.ret_type.is_none() {
            self.unit_calls.insert(call_span);
        }
        self.resolved_calls
            .insert((self.file_idx, call_span), resolved);
        Ok(Some(result))
    }

    /// Calls through a type parameter resolve against its declared spec. A concrete
    /// instantiation imports its implementation's effects at that call site.
    fn bounded_method(
        &self,
        receiver: &ValueType,
        name: &str,
    ) -> Option<(ResolvedCall, Option<ValueType>)> {
        let found = self.bound_functions(&receiver.name, name, true)?;
        let mut methods = found.into_iter().map(|(_, sig)| sig);
        let sig = methods.next()?;
        Some(self.bounded_call(receiver, sig, methods))
    }

    fn bounded_call<'m>(
        &self,
        receiver: &ValueType,
        sig: &'m FnSig,
        methods: impl Iterator<Item = &'m FnSig>,
    ) -> (ResolvedCall, Option<ValueType>) {
        let bindings = BTreeMap::from([("Self".into(), receiver.clone())]);
        let result = sig
            .ret_type
            .as_ref()
            .and_then(|ty| ValueType::from_ast(ty, &bindings));
        let mut effects = BTreeSet::new();
        for method in std::iter::once(sig).chain(methods) {
            effects.extend(
                method
                    .effects
                    .iter()
                    .filter(|e| crate::system_effects::is_system_effect(&e.name))
                    .map(|e| e.name.clone()),
            );
            if method.generics.iter().any(|g| {
                g.is_effect
                    && method.effects.iter().any(|e| e.name == g.name)
                    && g.bounds.iter().any(|b| b.last_ident() == "Async")
            }) {
                effects.insert("Async".into());
            }
        }
        let returns_buffer = result.as_ref().is_some_and(ValueType::contains_buffer)
            || sig
                .ret_type
                .as_ref()
                .is_some_and(crate::bytes_freeze::is_bytes_or_writer_type);
        (
            ResolvedCall {
                method: Some(ResolvedMethod {
                    signature: sig.clone(),
                    key: None,
                    returns_buffer,
                }),
                effects: effects.into_iter().collect(),
            },
            result,
        )
    }
    fn call(
        &mut self,
        call_span: Span,
        callee: &mut Expr,
        args: &mut Vec<CallArg>,
    ) -> Result<Option<ValueType>, String> {
        let (target, explicit) = match &mut callee.kind {
            ExprKind::Bracket { target, items } => (target.as_mut(), items.as_slice()),
            _ => (callee, &[][..]),
        };
        if let ExprKind::Field { target: recv, name } = &target.kind
            && matches!(&recv.kind, ExprKind::Ident(s) if Some(s) == self.scope_var.as_ref())
            && matches!(
                name.as_str(),
                "group"
                    | "group_with"
                    | "group_budgeted"
                    | "group_with_budget"
                    | "group_on"
                    | "group_with_on"
                    | "group_budgeted_on"
                    | "group_with_budget_on"
            )
        {
            return self.check_task_group_call(call_span, name, explicit, args);
        }
        if let ExprKind::Ident(n) = &target.kind {
            self.check_callback_call(n, args)?;
        }
        let receiver = match &target.kind {
            ExprKind::Field { target, .. } => self.types.get(&target.span).cloned(),
            _ => None,
        };
        let receiver = receiver.as_ref();
        let name = match &target.kind {
            ExprKind::Ident(n) if !self.locals.contains_key(n) => n.clone(),
            ExprKind::Path(p) => {
                if let Some(result) = self.bounded_static(call_span, p, args)? {
                    return Ok(result);
                }
                // The shared resolver says which static or top-level function a path
                // names. A path that names no static but spells a method is a malformed
                // call, whatever else has the method's name.
                let path = p.display_str().replace('.', "::");
                let resolution = self.index.names.resolve(&path);
                if !matches!(resolution, crate::callable_keys::Resolution::Path(_))
                    && self
                        .index
                        .functions
                        .get(&path)
                        .is_some_and(|d| d.receiver.is_some())
                {
                    return Err(format!(
                        "`{path}` requires a receiver. Use `value.{}(...)`",
                        p.last_ident()
                    ));
                }
                match resolution {
                    crate::callable_keys::Resolution::Free(key)
                    | crate::callable_keys::Resolution::Path(key) => key.to_owned(),
                    crate::callable_keys::Resolution::NotCallable => path,
                    crate::callable_keys::Resolution::Ambiguous => return Ok(None),
                }
            }
            ExprKind::Field { target, name } => match receiver {
                Some(r) => {
                    if let Some((resolved, result)) = self.bounded_method(r, name) {
                        let sig = &resolved.method.as_ref().unwrap().signature;
                        let params = &sig.params[1..];
                        if params.len() != args.len() {
                            return Err(format!("method {name} needs {} arguments", params.len()));
                        }
                        for (param, arg) in params.iter().zip(args.iter()) {
                            if let Param::Named { mode, .. } = param
                                && *mode != arg.mode
                            {
                                return Err(format!(
                                    "method {name} requires its declared argument passing mode"
                                ));
                            }
                        }
                        let returns_unit = sig.ret_type.is_none();
                        self.resolved_calls
                            .insert((self.file_idx, call_span), resolved);
                        if returns_unit {
                            self.unit_calls.insert(call_span);
                        }
                        return Ok(result);
                    }
                    if is_integer_type_name(&r.name)
                        && let Some(ret) =
                            check_bit_intrinsic_call(name, args, Some(r), &self.types)?
                    {
                        return Ok(Some(ret));
                    }
                    format!("{}::{name}", r.name)
                }
                None => {
                    if let ExprKind::Ident(owner) = &target.kind
                        && !self.locals.contains_key(owner)
                    {
                        let key = format!("{owner}::{name}");
                        if self.index.statics.contains_key(&key) {
                            return Err(format!("Static member `{name}` requires `{key}(...)`"));
                        }
                    }
                    return Ok(None);
                }
            },
            _ => return Ok(None),
        };
        if let ExprKind::Path(p) = &target.kind {
            let path = p.display_str().replace('.', "::");
            if let Some(intrinsic) = path.strip_prefix("core::")
                && let Some(ret) = check_bit_intrinsic_call(intrinsic, args, None, &self.types)?
            {
                return Ok(Some(ret));
            }
        }
        if let Some(sig) = self.index.externs.get(&name).copied() {
            return self.check_extern_call(call_span, sig, args);
        }
        let decl = if matches!(target.kind, ExprKind::Path(_)) {
            self.index.statics.get(&name)
        } else {
            None
        };
        let Some(decl) = decl.or_else(|| self.index.functions.get(&name)) else {
            return Ok(None);
        };
        self.check_thread_call(&name, args)?;
        let key = name.clone();
        let mut bindings = BTreeMap::new();
        if !decl.sig.generics.is_empty() || !explicit.is_empty() {
            let types = explicit
                .iter()
                .filter_map(|item| match item {
                    BracketItem::Type(t) => Some(ValueType::from_ast(t, &BTreeMap::new())),
                    BracketItem::Expr(Expr {
                        kind: ExprKind::Ident(n),
                        ..
                    }) => Some(Some(ValueType::named(n))),
                    BracketItem::Effect(_) => None,
                    _ => Some(None),
                })
                .collect::<Option<Vec<_>>>()
                .ok_or("expected a type argument")?;
            bindings = explicit_bindings(&name, decl.sig.declared_generics(), &types)?;
            if let (Some(formal), Some(actual)) = (&decl.receiver, receiver) {
                infer_type_arguments(
                    formal,
                    actual,
                    &decl.sig.generics,
                    &mut bindings,
                    ValueType::children,
                )?;
                if ValueType::from_ast(formal, &bindings).as_ref() != Some(actual) {
                    return Err(format!("receiver type does not match impl for `{name}`"));
                }
            }
            let params = &decl.sig.params[usize::from(receiver.is_some())..];
            if args.len() != params.len() {
                return Err(format!(
                    "`{name}` expects {} arguments, got {}",
                    params.len(),
                    args.len()
                ));
            }
            // Integer and float literals take their context from the receiver and typed arguments.
            let pairs = params.iter().zip(&*args);
            let mut unknown = Vec::new();
            for (p, a) in pairs
                .clone()
                .filter(|(_, a)| {
                    !matches!(a.expr.kind, ExprKind::IntLit(_) | ExprKind::FloatLit(_))
                })
                .chain(pairs.filter(|(_, a)| {
                    matches!(a.expr.kind, ExprKind::IntLit(_) | ExprKind::FloatLit(_))
                }))
            {
                let Param::Named {
                    mode,
                    ty,
                    name: param,
                    ..
                } = p
                else {
                    continue;
                };
                if *mode == ParamMode::Mut && a.mode != ParamMode::Mut {
                    return Err(format!(
                        "mutable parameter `{param}` requires a `mut` argument"
                    ));
                }
                let ParamType::Type(formal) = ty else {
                    continue;
                };
                if let Some(shape) = callbacks::shape(formal) {
                    self.infer_callback_result(formal, &a.expr, &decl.sig.generics, &mut bindings);
                    unknown.push(shape);
                    continue;
                }
                if let Some(actual) = self.types.get(&a.expr.span) {
                    let expected = ValueType::from_ast(formal, &bindings);
                    let actual = expected
                        .as_ref()
                        .filter(|ty| {
                            (ty.is_integer() && matches!(a.expr.kind, ExprKind::IntLit(_)))
                                || (ty.is_float() && matches!(a.expr.kind, ExprKind::FloatLit(_)))
                        })
                        .unwrap_or(actual);
                    infer_type_arguments(
                        formal,
                        actual,
                        &decl.sig.generics,
                        &mut bindings,
                        ValueType::children,
                    )?;
                    // A bound T inside Slice[T] also constrains the container itself.
                    if let Some(pattern) = ValueType::from_ast(formal, &BTreeMap::new())
                        && decl.sig.generics.iter().any(|g| pattern.contains(&g.name))
                        && let Some(expected) = ValueType::from_ast(formal, &bindings)
                        && expected != *actual
                    {
                        return Err(format!(
                            "expected `{}` for `{param}`, found `{}`",
                            expected.name, actual.name
                        ));
                    }
                } else if let Some(shape) = ValueType::from_ast(formal, &BTreeMap::new()) {
                    unknown.push(shape);
                }
            }
            for g in decl.sig.generics.iter().filter(|g| !g.is_effect) {
                if !bindings.contains_key(&g.name) && !unknown.iter().any(|t| t.contains(&g.name)) {
                    return Err(cannot_infer(&g.name));
                }
                if let Some(t) = bindings.get(&g.name)
                    && (self.index.structs.contains_key(&t.name)
                        || self.index.enums.contains_key(&t.name)
                        || trout_syntax::is_primitive_type(&t.name)
                        || crate::callable_keys::is_builtin_receiver_type(&t.name))
                {
                    for bound in &g.bounds {
                        if !self.index.implements(&t.name, &bound.owner_key()) {
                            if t.name == "Bytes" && bound.last_ident().ends_with("Hash") {
                                return Err(format!(
                                    "type `Bytes` cannot be used as hash keys: does not implement `{}`",
                                    bound.display_str()
                                ));
                            }
                            return Err(format!(
                                "type `{}` does not implement `{}`",
                                t.name,
                                bound.display_str()
                            ));
                        }
                    }
                }
            }
            self.expect_args(params, args, &bindings);
            // Expose the implicit receiver to the ordinary MVS, pool and effect checks.
            if let Some(Param::Receiver { mode, .. }) = decl.sig.params.first()
                && let ExprKind::Field { target: recv, .. } =
                    std::mem::replace(&mut target.kind, ExprKind::Ident(name))
            {
                args.insert(
                    0,
                    CallArg {
                        span: recv.span,
                        expr: *recv,
                        mode: *mode,
                    },
                );
            }
        } else {
            let params = &decl.sig.params[usize::from(receiver.is_some())..];
            self.expect_args(params, args, &bindings);
        }
        let result = decl
            .sig
            .ret_type
            .as_ref()
            .and_then(|t| ValueType::from_ast(t, &bindings));
        if decl.sig.ret_type.is_none() {
            self.unit_calls.insert(call_span);
        }
        let mut resolved = ResolvedCall {
            method: receiver.map(|_| ResolvedMethod {
                signature: decl.sig.clone(),
                key: Some(key.clone()),
                returns_buffer: result.as_ref().map_or_else(
                    || {
                        decl.sig
                            .ret_type
                            .as_ref()
                            .is_some_and(crate::bytes_freeze::is_bytes_or_writer_type)
                    },
                    ValueType::contains_buffer,
                ),
            }),
            effects: Vec::new(),
        };
        let push_sig_effects = |sig: &FnSig, out: &mut Vec<String>| {
            for e in &sig.effects {
                if crate::system_effects::is_system_effect(&e.name)
                    && !out.iter().any(|x| x == &e.name)
                {
                    out.push(e.name.clone());
                }
            }
            if sig.generics.iter().any(|g| {
                g.is_effect
                    && sig.effects.iter().any(|e| e.name == g.name)
                    && g.bounds.iter().any(|b| b.last_ident() == "Async")
            }) && !out.iter().any(|x| x == "Async")
            {
                out.push("Async".into());
            }
        };
        if resolved.method.is_some() {
            push_sig_effects(decl.sig, &mut resolved.effects);
        }
        for g in decl.sig.generics.iter().filter(|g| !g.is_effect) {
            let Some(t) = bindings.get(&g.name) else {
                continue;
            };
            for bound in &g.bounds {
                let Some(spec) = self.index.specs.get(&bound.owner_key()) else {
                    continue;
                };
                for m in &spec.members {
                    if let SpecMemberKind::FnSig(msig) = &m.kind
                        && let key = format!("{}::{}", t.name, msig.name)
                        && let Some(impl_decl) = if crate::callable_keys::has_receiver(msig) {
                            self.index.functions.get(&key)
                        } else {
                            self.index.statics.get(&key)
                        }
                    {
                        push_sig_effects(impl_decl.sig, &mut resolved.effects);
                    }
                }
            }
        }
        if resolved.method.is_some() || !resolved.effects.is_empty() {
            self.resolved_calls
                .insert((self.file_idx, call_span), resolved);
        }
        Ok(result.filter(|ty| {
            !decl
                .sig
                .generics
                .iter()
                .any(|g| !bindings.contains_key(&g.name) && ty.contains(&g.name))
        }))
    }
}

fn is_integer_type_name(name: &str) -> bool {
    matches!(
        name,
        "i8" | "i16"
            | "i32"
            | "i64"
            | "i128"
            | "isize"
            | "u8"
            | "u16"
            | "u32"
            | "u64"
            | "u128"
            | "usize"
    )
}

/// Source text of the arithmetic and bitwise operators that cannot take a unit operand.
fn arithmetic_or_bitwise_symbol(op: BinOp) -> Option<&'static str> {
    Some(match op {
        BinOp::Add => "+",
        BinOp::Sub => "-",
        BinOp::Mul => "*",
        BinOp::Div => "/",
        BinOp::Rem => "%",
        BinOp::AddWrap => "+%",
        BinOp::SubWrap => "-%",
        BinOp::MulWrap => "*%",
        BinOp::AddSat => "+|",
        BinOp::SubSat => "-|",
        BinOp::MulSat => "*|",
        BinOp::AddChk => "+?",
        BinOp::SubChk => "-?",
        BinOp::MulChk => "*?",
        BinOp::BitAnd => "&",
        BinOp::BitOr => "|",
        BinOp::BitXor => "^",
        BinOp::Shl => "<<",
        BinOp::Shr => ">>",
        _ => return None,
    })
}

fn is_known_non_integer_type(name: &str, structs: &BTreeMap<String, &StructDecl>) -> bool {
    !is_integer_type_name(name)
        && (matches!(
            name,
            "bool" | "f64" | "f32" | "Str" | "Bytes" | "Slice" | "Option" | "Result" | "()"
        ) || structs.contains_key(name))
}

fn check_bit_intrinsic_call(
    name: &str,
    args: &[CallArg],
    receiver: Option<&ValueType>,
    types: &HashMap<Span, ValueType>,
) -> Result<Option<ValueType>, String> {
    let is_unary_count = matches!(name, "leading_zeros" | "trailing_zeros" | "count_ones");
    let is_swap = name == "swap_bytes";
    let is_rotate = matches!(name, "rotate_left" | "rotate_right");
    if !is_unary_count && !is_swap && !is_rotate {
        return Ok(None);
    }
    let expected = if receiver.is_some() {
        usize::from(is_rotate)
    } else if is_rotate {
        2
    } else {
        1
    };
    if args.len() != expected {
        return Err(format!(
            "`{name}` expects {expected} argument(s), got {}",
            args.len()
        ));
    }
    for arg in args {
        if let Some(ty) = types.get(&arg.expr.span)
            && !is_integer_type_name(&ty.name)
            && matches!(
                ty.name.as_str(),
                "bool" | "f64" | "f32" | "Str" | "Bytes" | "Slice" | "Option" | "Result" | "()"
            )
        {
            return Err(format!(
                "`{name}` requires integer operands, got `{}`",
                ty.name
            ));
        }
    }
    let ret = if is_unary_count {
        ValueType::named("i64")
    } else if let Some(r) = receiver {
        r.clone()
    } else if let Some(first) = args.first().and_then(|a| types.get(&a.expr.span)) {
        first.clone()
    } else {
        ValueType::named("i64")
    };
    Ok(Some(ret))
}

impl visit::VisitMut for CallChecker<'_> {
    fn expr(&mut self, e: &mut Expr) {
        if let ExprKind::Call { callee, .. } = &e.kind {
            let target = match &callee.kind {
                ExprKind::Bracket { target, .. } => target,
                _ => callee,
            };
            if matches!(target.kind, ExprKind::Field { .. }) {
                self.member_callees.insert(target.span);
            }
        }

        if let ExprKind::Match { scrutinee, arms } = &mut e.kind {
            self.expr(scrutinee);
            let ty = self.types.get(&scrutinee.span).cloned();
            for arm in arms {
                let outer = self.locals.clone();
                self.bind(&arm.pattern, ty.as_ref());
                self.expr(&mut arm.body);
                self.locals = outer;
            }
        } else if let ExprKind::Call { callee, args } = &mut e.kind
            && (args.iter()).any(|a| matches!(a.expr.kind, ExprKind::Closure { .. }))
        {
            self.call_with_closures(callee, args);
        } else if let ExprKind::Closure { params, body, .. } = &mut e.kind {
            let outer = self.locals.clone();
            let types = self.closure_params.remove(&e.span).unwrap_or_default();
            for (i, p) in params.iter().enumerate() {
                let ty = types.get(i).cloned().flatten();
                self.locals.insert(p.clone(), ty);
            }
            let outer_ret = self.ret.take();
            self.expr(body);
            self.ret = outer_ret;
            self.locals = outer;
        } else if let ExprKind::AsyncScope {
            pool_expr,
            scope_var,
            body,
        } = &mut e.kind
        {
            self.expr(&mut pool_expr.expr);
            let prev_scope = self.scope_var.replace(scope_var.clone());
            let outer = self.locals.clone();
            self.locals.insert(scope_var.clone(), None);
            self.block(body);
            self.locals = outer;
            self.scope_var = prev_scope;
        } else {
            visit::walk_expr_mut(e, self);
        }
        match &e.kind {
            ExprKind::Field { target, name } => {
                let is_field = !self.member_callees.remove(&e.span);
                if let Some(owner) = self.types.get(&target.span).map(|t| t.name.clone()) {
                    self.check_member_access(&owner, name, is_field, e.span);
                    if is_field
                        && let Some(decl) =
                            (self.index.structs).get(self.index.privacy.concrete(&owner))
                        && !decl.fields.iter().any(|f| &f.name == name)
                    {
                        let message = format!("struct `{}` has no field `{name}`", decl.name);
                        self.field_error(message, e.span);
                    }
                }
            }
            ExprKind::StructLit { path, fields } => {
                self.check_literal_fields(path, fields, e.span);
                for field in fields {
                    self.check_member_access(path.last_ident(), &field.name, true, field.span);
                }
            }
            ExprKind::Path(p) if p.segments.len() > 1 => {
                if let Some((owner, name)) = p.owner_key().rsplit_once("::") {
                    self.check_member_access(owner, name, false, p.span);
                }
            }
            _ => {}
        }
        match &e.kind {
            ExprKind::Unary {
                op: op @ (UnaryOp::Neg | UnaryOp::BitNot),
                expr: inner,
            } if self.is_unit_expr(inner) => {
                let sym = if matches!(op, UnaryOp::Neg) { "-" } else { "~" };
                self.diagnostics.push(CheckDiagnostic {
                    file: None,
                    code: "E0181",
                    severity: "error",
                    symbol: self.symbol.into(),
                    span: e.span,
                    message: format!("operator `{sym}` has a unit operand; unit has no value"),
                });
            }
            ExprKind::Binary { op, lhs, rhs } => {
                if let Some(sym) = arithmetic_or_bitwise_symbol(*op) {
                    let lhs_unit = self.is_unit_expr(lhs);
                    if lhs_unit || self.is_unit_expr(rhs) {
                        let side = if lhs_unit { "left" } else { "right" };
                        self.diagnostics.push(CheckDiagnostic {
                            file: None,
                            code: "E0181",
                            severity: "error",
                            symbol: self.symbol.into(),
                            span: e.span,
                            message: format!(
                                "operator `{sym}` has a unit operand (the {side} operand is unit); unit has no value"
                            ),
                        });
                    }
                }
            }
            _ => {}
        }
        match &e.kind {
            ExprKind::Unary {
                op: UnaryOp::BitNot,
                expr: inner,
            } => {
                if let Some(ty) = self.types.get(&inner.span)
                    && is_known_non_integer_type(&ty.name, &self.index.structs)
                {
                    self.diagnostics.push(CheckDiagnostic {
                        file: None,
                        code: "E0216",
                        severity: "error",
                        symbol: self.symbol.into(),
                        span: e.span,
                        message: format!(
                            "bitwise `~` requires an integer operand, got `{}`",
                            ty.name
                        ),
                    });
                }
            }
            ExprKind::Binary {
                op: op @ (BinOp::BitAnd | BinOp::BitOr | BinOp::BitXor),
                lhs,
                rhs,
            } => {
                let sym = match op {
                    BinOp::BitAnd => "&",
                    BinOp::BitOr => "|",
                    BinOp::BitXor => "^",
                    _ => unreachable!(),
                };
                for operand in [lhs.as_ref(), rhs.as_ref()] {
                    if let Some(ty) = self.types.get(&operand.span)
                        && is_known_non_integer_type(&ty.name, &self.index.structs)
                    {
                        self.diagnostics.push(CheckDiagnostic {
                            file: None,
                            code: "E0216",
                            severity: "error",
                            symbol: self.symbol.into(),
                            span: e.span,
                            message: format!(
                                "bitwise `{sym}` requires integer operands, got `{}`",
                                ty.name
                            ),
                        });
                    }
                }
            }
            _ => {}
        }
        let call_span = e.span;
        let ty = if let ExprKind::Call { callee, args } = &mut e.kind {
            match self.call(call_span, callee, args) {
                Ok(ty) => ty,
                Err(message) => {
                    self.diagnostics.push(CheckDiagnostic {
                        file: None,
                        code: "E0216",
                        severity: "error",
                        symbol: self.symbol.into(),
                        span: e.span,
                        message,
                    });
                    None
                }
            }
        } else {
            self.value_type(e)
        };
        if !self.thread_library
            && (matches!(&e.kind,ExprKind::StructLit{path,..} if crate::thread_handle(path.last_ident()))
                || matches!(&e.kind,ExprKind::Field{target,name} if matches!(name.as_str(),"handle"|"initial") && self.types.get(&target.span).is_some_and(|t|crate::thread_handle(&t.name))))
        {
            self.diagnostics.push(CheckDiagnostic {
                file: None,
                code: "E0320",
                severity: "error",
                symbol: self.symbol.into(),
                span: e.span,
                message: "synchronization state is private to std::thread".into(),
            });
        }
        if let Some(ty) = ty {
            self.types.insert(e.span, ty);
        }
        match &e.kind {
            ExprKind::Ident(n) if !self.locals.contains_key(n) => self.note_bare_variant(e.span, n),
            ExprKind::Call { callee, args } => {
                // The callee name was noted as an expression of its own; the call is the use.
                self.pending_variants.retain(|p| p.span != callee.span);
                if let ExprKind::Ident(n) = &callee.kind
                    && !self.locals.contains_key(n)
                {
                    self.note_bare_variant(e.span, n);
                }
                if let Some((enum_name, variant)) = self.variant_target(e.span, callee, None) {
                    self.expect_payload(&enum_name, &variant, args, None);
                }
            }
            ExprKind::Return(Some(value)) => {
                if let Some(ret) = self.ret.clone() {
                    self.expect(value, &ret);
                }
            }
            ExprKind::StructLit { path, fields } => self.expect_fields(path, fields, None),
            ExprKind::Binary { lhs, rhs, .. } => {
                if let Some(ty) = self.types.get(&lhs.span).cloned() {
                    self.expect(rhs, &ty);
                }
            }
            _ => {}
        }
    }

    fn block(&mut self, block: &mut Block) {
        let outer = self.locals.clone();
        for stmt in &mut block.stmts {
            match &mut stmt.kind {
                StmtKind::Let {
                    pattern, ty, value, ..
                } => {
                    self.expr(value);
                    let annotated = ty
                        .as_ref()
                        .and_then(|t| ValueType::from_ast(t, &BTreeMap::new()));
                    if let Some(t) = &annotated {
                        self.expect(value, t);
                    }
                    let ty = annotated.or_else(|| self.types.get(&value.span).cloned());
                    self.bind(pattern, ty.as_ref());
                }
                StmtKind::Assign { target, value, .. } => {
                    self.expr(target);
                    self.expr(value);
                    if let Some(t) = self.types.get(&target.span).cloned() {
                        self.expect(value, &t);
                    }
                }
                StmtKind::Pool { name, value } => {
                    self.expr(value);
                    self.locals.insert(name.clone(), None);
                }
                StmtKind::Expr(value) => {
                    self.expr(value);
                    if let ExprKind::Unary {
                        op: UnaryOp::Neg,
                        expr,
                    } = &value.kind
                    {
                        let what = if is_pure_value(expr) {
                            "this negation has no effect"
                        } else {
                            "the value of this negation is discarded"
                        };
                        self.diagnostics.push(CheckDiagnostic {
                            file: None,
                            code: "E0182",
                            severity: "error",
                            symbol: self.symbol.into(),
                            span: value.span,
                            message: format!("{what}; if it was meant to continue the previous line as a subtraction, put the `-` on that line"),
                        });
                    }
                }
            }
        }
        if let Some(tail) = &mut block.tail {
            // `a` then `- b` on the next line, ending a block, parses as a discarded `a`
            // and a `-b` result: almost always a subtraction split across lines.
            if matches!(
                tail.kind,
                ExprKind::Unary {
                    op: UnaryOp::Neg,
                    ..
                }
            ) && let Some(Stmt {
                kind: StmtKind::Expr(prev),
                ..
            }) = block.stmts.last()
                && is_pure_value(prev)
            {
                self.diagnostics.push(CheckDiagnostic {
                    file: None,
                    code: "E0182",
                    severity: "error",
                    symbol: self.symbol.into(),
                    span: tail.span,
                    message: "this negation starts a new expression, so the value of the previous line is discarded; if it was meant to continue the previous line as a subtraction, put the `-` on that line".into(),
                });
            }
            self.expr(tail);
        }
        self.locals = outer;
    }
}

/// Whether evaluating `e` only computes a value: identifiers, literals, field accesses, and
/// arithmetic or comparisons of those. Calls, method calls, `await`, control flow and
/// assignments (blocks with a non-expression statement) are not pure values.
fn is_pure_value(e: &Expr) -> bool {
    match &e.kind {
        ExprKind::IntLit(_)
        | ExprKind::FloatLit(_)
        | ExprKind::StringLit(_)
        | ExprKind::BoolLit(_)
        | ExprKind::Ident(_)
        | ExprKind::Path(_)
        | ExprKind::SelfRef => true,
        ExprKind::Grouped(inner) | ExprKind::Unary { expr: inner, .. } => is_pure_value(inner),
        ExprKind::Cast { expr, .. } => is_pure_value(expr),
        ExprKind::Field { target, .. } => is_pure_value(target),
        ExprKind::Binary { lhs, rhs, .. } => is_pure_value(lhs) && is_pure_value(rhs),
        ExprKind::Block(b) => {
            b.stmts
                .iter()
                .all(|st| matches!(&st.kind, StmtKind::Expr(v) if is_pure_value(v)))
                && b.tail.as_deref().is_none_or(is_pure_value)
        }
        _ => false,
    }
}

pub(crate) type ResolvedCalls = HashMap<(usize, Span), ResolvedCall>;

fn resolve_calls<'a>(
    files: &'a [SourceFile],
    diagnostics: &mut Vec<CheckDiagnostic>,
) -> (Cow<'a, [SourceFile]>, ResolvedCalls) {
    use visit::VisitMut;
    let index = CallIndex::new(files);
    let mut resolved_calls = HashMap::new();
    let mut checked = files.to_vec();
    enum Context<'a> {
        Function(&'a mut FnSig, Option<&'a mut Block>),
        Constant(&'a mut ConstDecl),
        Record(&'a mut StructDecl),
    }
    let mut check = |file_idx: usize,
                     context: Context,
                     receiver: Option<&TypeExpr>,
                     visibility: Visibility,
                     proof_only: bool| {
        enum Expressions<'a> {
            Signature(&'a mut [ContractClause], Option<&'a mut Block>),
            Initializer(&'a mut Expr),
            Invariants(&'a mut [ContractClause]),
        }
        let (symbol, params, generics, ret_type, expressions) = match context {
            Context::Function(sig, body) => (
                sig.name.as_str(),
                sig.params.as_slice(),
                sig.generics.as_slice(),
                sig.ret_type.as_ref(),
                Expressions::Signature(&mut sig.contracts, body),
            ),
            Context::Constant(c) => (
                c.name.as_str(),
                &[][..],
                &[][..],
                None,
                Expressions::Initializer(&mut c.value),
            ),
            Context::Record(s) => (
                s.name.as_str(),
                &[][..],
                s.generics.as_slice(),
                None,
                Expressions::Invariants(&mut s.invariants),
            ),
        };
        let mut locals = BTreeMap::new();
        for p in params {
            let binding = match p {
                Param::Named {
                    name,
                    ty: ParamType::Type(t),
                    ..
                } => Some((name.as_str(), t)),
                Param::Receiver { .. } => receiver.map(|t| ("self", t)),
                _ => None,
            };
            if let Some((n, t)) = binding {
                locals.insert(n.to_string(), ValueType::from_ast(t, &BTreeMap::new()));
            } else if let Param::Named { name, .. } = p {
                locals.insert(name.clone(), None);
            }
        }
        let ret = ret_type.and_then(|t| match (&t.kind, receiver) {
            (TypeKind::Named { path, args, .. }, Some(recv))
                if args.is_empty() && path.last_ident() == "Self" =>
            {
                ValueType::from_ast(recv, &BTreeMap::new())
            }
            _ => ValueType::from_ast(t, &BTreeMap::new()),
        });
        let previous_diagnostics = diagnostics.len();
        let mut checker = CallChecker {
            contract_visibility: visibility,
            member_callees: Default::default(),
            generics,
            thread_library: files[file_idx].bundled_std
                && files[file_idx].std_module.as_deref() == Some("std::thread"),
            index: &index,
            file_idx,
            symbol,
            locals,
            types: Default::default(),
            unit_calls: Default::default(),
            std_code: files[file_idx].std_module.is_some(),
            ret,
            pending_variants: Vec::new(),
            resolved_calls: &mut resolved_calls,
            diagnostics,
            scope_var: None,
            callback_modes: callbacks::modes(params),
            closure_params: Default::default(),
        };
        match expressions {
            Expressions::Initializer(expr) => checker.expr(expr),
            Expressions::Invariants(clauses) => {
                checker
                    .locals
                    .insert("self".into(), Some(ValueType::named(symbol)));
                for clause in clauses {
                    checker.expr(&mut clause.expr);
                }
            }
            Expressions::Signature(contracts, body) => {
                let ret_binding = checker.locals.insert("ret".into(), checker.ret.clone());
                for c in contracts {
                    checker.expr(&mut c.expr);
                }
                if let Some(value) = ret_binding {
                    checker.locals.insert("ret".into(), value);
                } else {
                    checker.locals.remove("ret");
                }
                checker.contract_visibility = Visibility::Module;
                if let Some(body) = body {
                    checker.block(body);
                    if let (Some(ret), Some(tail)) = (checker.ret.clone(), &body.tail) {
                        checker.expect(tail, &ret);
                    }
                }
            }
        }
        checker.report_ambiguous_variants();
        set_file(&mut diagnostics[previous_diagnostics..], file_idx);
        if proof_only {
            // Ghost expressions have their own type and effect rules.
            let extra = diagnostics.split_off(previous_diagnostics);
            diagnostics.extend(extra.into_iter().filter(|d| d.code == "E0150"));
        }
    };
    for (file_idx, file) in checked.iter_mut().enumerate() {
        for item in &mut file.items {
            let ghost = matches!(item.kind, TopItemKind::GhostFn(_));
            match &mut item.kind {
                TopItemKind::Fn(f) | TopItemKind::GhostFn(f) => check(
                    file_idx,
                    Context::Function(&mut f.sig, Some(&mut f.body)),
                    None,
                    item.visibility,
                    ghost,
                ),
                TopItemKind::Struct(r) if !r.invariants.is_empty() => {
                    check(file_idx, Context::Record(r), None, item.visibility, true)
                }
                TopItemKind::Const(c) => check(
                    file_idx,
                    Context::Constant(c),
                    None,
                    Visibility::Module,
                    true,
                ),
                TopItemKind::Impl(i) => {
                    let receiver = i.receiver_type();
                    for m in &mut i.members {
                        if let ImplMemberKind::Const(c) = &mut m.kind {
                            check(
                                file_idx,
                                Context::Constant(c),
                                None,
                                Visibility::Module,
                                true,
                            );
                        }
                        let ghost = matches!(m.kind, ImplMemberKind::GhostFn(_));
                        if let ImplMemberKind::Fn(f) | ImplMemberKind::GhostFn(f) = &mut m.kind {
                            check(
                                file_idx,
                                Context::Function(&mut f.sig, Some(&mut f.body)),
                                Some(&receiver),
                                m.visibility,
                                ghost,
                            );
                        }
                    }
                }
                TopItemKind::Spec(s) => {
                    let receiver = TypeExpr {
                        span: s.path.span,
                        kind: TypeKind::Named {
                            path: s.path.clone(),
                            args: Vec::new(),
                            member: None,
                            region: None,
                        },
                    };
                    for m in &mut s.members {
                        let vis = item.visibility.min(m.visibility);
                        match &mut m.kind {
                            SpecMemberKind::Struct(r) if !r.invariants.is_empty() => {
                                check(file_idx, Context::Record(r), None, vis, true)
                            }
                            SpecMemberKind::Const(c) => check(
                                file_idx,
                                Context::Constant(c),
                                None,
                                Visibility::Module,
                                true,
                            ),
                            SpecMemberKind::FnSig(sig) => check(
                                file_idx,
                                Context::Function(sig, None),
                                Some(&receiver),
                                vis,
                                true,
                            ),
                            SpecMemberKind::GhostFn(f) => check(
                                file_idx,
                                Context::Function(&mut f.sig, Some(&mut f.body)),
                                Some(&receiver),
                                vis,
                                true,
                            ),
                            _ => {}
                        }
                    }
                }
                TopItemKind::ExternBlock(b) => {
                    for sig in &mut b.fns {
                        let vis = b
                            .visibility
                            .get(&sig.span.start)
                            .copied()
                            .unwrap_or(item.visibility);
                        check(file_idx, Context::Function(sig, None), None, vis, true);
                    }
                }
                _ => {}
            }
        }
    }
    (Cow::Owned(checked), resolved_calls)
}

fn check_block(blk: &Block, ctx: &mut FnCheckCtx<'_>) {
    let outer_callbacks = ctx.callback_accesses.clone();
    for st in &blk.stmts {
        match &st.kind {
            StmtKind::Pool { name, value } => {
                ctx.local_pools.insert(name.clone());
                check_expr(value, ctx);
            }
            StmtKind::Let { pattern, value, .. } => {
                // Track subpool split origin: `let (mut p1, mut p2) = p.try_split(...)`
                if let Some(parent_pool) = extract_split_parent(value)
                    && let Pattern::Tuple(pats, _) = pattern
                {
                    for p in pats {
                        if let Pattern::MutIdent(n, _) | Pattern::Ident(n, _) = p {
                            ctx.subpool_origins.insert(n.clone(), parent_pool.clone());
                        }
                    }
                }
                // Track path-dependent pool index binding: `let i = a.nodes.push(...)`
                if let Pattern::Ident(var, _) = pattern
                    && let Some(pool_path) = extract_pool_push_path(value)
                {
                    ctx.idx_roots.insert(var.clone(), pool_path);
                }
                check_expr(value, ctx);
                if let Pattern::Ident(name, _) | Pattern::MutIdent(name, _) = pattern {
                    bind_callback(name, value, ctx);
                }
            }
            StmtKind::Assign { target, value, .. } => {
                check_expr(target, ctx);
                check_expr(value, ctx);
                if let ExprKind::Ident(name) = &target.kind {
                    bind_callback(name, value, ctx);
                }
            }
            StmtKind::Expr(e) => check_expr(e, ctx),
        }
    }
    if let Some(tail) = &blk.tail {
        check_expr(tail, ctx);
    }
    ctx.callback_accesses = outer_callbacks;
}

fn check_expr(expr: &Expr, ctx: &mut FnCheckCtx<'_>) {
    match &expr.kind {
        ExprKind::Await(inner) => {
            if !ctx.has_async_effect {
                ctx.diagnostics.push(CheckDiagnostic {
                    file: None,
                    code: "E0315",
                    severity: "error",
                    symbol: ctx.qname.to_string(),
                    message: "`.await` requires `! Async` in function effect set".to_string(),
                    span: expr.span,
                });
            }
            check_expr(inner, ctx);
        }
        ExprKind::AsyncScope {
            pool_expr,
            scope_var,
            body,
        } => {
            if !ctx.has_async_effect {
                ctx.diagnostics.push(CheckDiagnostic {
                    file: None,
                    code: "E0315",
                    severity: "error",
                    symbol: ctx.qname.to_string(),
                    message: "`async scope` requires `! Async` in function effect set".to_string(),
                    span: expr.span,
                });
            }
            check_expr(&pool_expr.expr, ctx);
            // Enforce MVS disjointness on concurrent `s.spawn(...)` mutable pool args!
            let mut spawned_mut_pools: BTreeMap<String, (ParamMode, Span)> = BTreeMap::new();
            check_concurrent_spawns(body, scope_var, &mut spawned_mut_pools, ctx);
            check_block(body, ctx);
        }
        ExprKind::Call { callee, args } => {
            let target = match &callee.kind {
                ExprKind::Bracket { target, .. } => target.as_ref(),
                _ => callee,
            };
            if matches!(&target.kind, ExprKind::Ident(n) if matches!(n.as_str(), "std__clock__race" | "std__clock__select"))
            {
                let mut sibling_accesses = BTreeMap::new();
                for arg in args {
                    collect_mut_pool_args(&arg.expr, &mut sibling_accesses, ctx);
                }
            }
            // 1. Local MVS call-site disjointness check (`f(mut a, mut a)` or `f(mut a, a)`)
            let mut mut_roots: Vec<(String, Span)> = Vec::new();
            let mut all_roots: Vec<(String, ParamMode, Span)> = Vec::new();
            for a in args {
                if let Some(root) = expr_path_root(&a.expr) {
                    if a.mode == ParamMode::Mut {
                        mut_roots.push((root.clone(), a.span));
                    }
                    all_roots.push((root, a.mode, a.span));
                }
            }
            for (i, (r1, m1, sp1)) in all_roots.iter().enumerate() {
                for (r2, m2, sp2) in all_roots.iter().skip(i + 1) {
                    if (*m1 == ParamMode::Mut || *m2 == ParamMode::Mut) && paths_overlap(r1, r2) {
                        ctx.diagnostics.push(CheckDiagnostic {
                            file: None,
                            code: "E0304",
                            severity: "error",
                            symbol: ctx.qname.to_string(),
                            message: format!(
                                "MVS disjointness violation: overlapping paths `{r1}` and `{r2}` passed to call with mutable access"
                            ),
                            span: sp1.merge(*sp2),
                        });
                    }
                }
            }

            // 2. Check `! Mem` on OS root pool reservations
            let constructor = match &callee.kind {
                ExprKind::Bracket { target, .. } => target.as_ref(),
                _ => callee,
            };
            if let ExprKind::Path(p) = &constructor.kind {
                let disp = p.display_str();
                if matches!(
                    disp.as_str(),
                    "StackPool::virtual"
                        | "StackPool::try_reserve"
                        | "SlotPool::try_reserve"
                        | "SlicePool::try_reserve"
                        | "ArenaPool::try_reserve"
                        | "SharedPool::try_reserve"
                        | "TaskPool::reserve"
                ) && !ctx.has_mem_effect
                {
                    ctx.diagnostics.push(CheckDiagnostic {
                        file: None,
                        code: "E0312",
                        severity: "error",
                        symbol: ctx.qname.to_string(),
                        message: format!("`{disp}` reserves OS memory and requires `! Mem` effect"),
                        span: expr.span,
                    });
                }
            }

            // 3. Check pool mutation (`mut p: @stack`) and `! Alloc(p)` on `.alloc_slice`, `.try_alloc_slice`, `.alloc_box`, `.try_alloc_box`, `.try_split`
            if let Some((recv_name, method_name)) = extract_method_call(callee) {
                if matches!(
                    method_name,
                    "alloc_slice"
                        | "try_alloc_slice"
                        | "alloc_box"
                        | "try_alloc_box"
                        | "alloc"
                        | "try_alloc"
                        | "try_split"
                ) {
                    verify_pool_alloc_access(recv_name, expr.span, ctx);
                }

                // 4. Per-instance path-dependent pool identity check (`a.nodes.get(idx_from_b)`)
                if method_name == "get"
                    && let Some(recv_path) = extract_receiver_path(callee)
                    && let Some(first_arg) = args.first()
                    && let ExprKind::Ident(idx_var) = &first_arg.expr.kind
                    && let Some(origin_path) = ctx.idx_roots.get(idx_var)
                    && origin_path != &recv_path
                {
                    ctx.diagnostics.push(CheckDiagnostic {
                        file: None,
                        code: "E0215",
                        severity: "error",
                        symbol: ctx.qname.to_string(),
                        message: format!(
                            "path-dependent pool identity mismatch: `{idx_var}` belongs to `{origin_path}` and cannot index `{recv_path}`"
                        ),
                        span: first_arg.span,
                    });
                }
            }

            // 5. Check passing `mut p` to a callee where `p` is an immutable `@stack` param
            for (r, sp) in &mut_roots {
                if ctx.stack_pools.contains_key(r) || ctx.subpool_origins.contains_key(r) {
                    verify_pool_alloc_access(r, *sp, ctx);
                }
            }

            // 6. Check effect polymorphism instantiation with `Async` (Spec v0.3):
            //    - Sync-bounded `[!E: Sync]` rejects `[!Async]` with E0313.
            //    - Explicit `[!Async]` instantiation requires `! Async` (or `[!E: Async]`) in caller (E0315).
            if let ExprKind::Bracket { target, items } = &callee.kind {
                let callee_sig = ctx.fn_sigs.callee(target);
                let callee_sync_bounded = callee_sig.is_some_and(|sig| {
                    sig.generics
                        .iter()
                        .any(|g| g.is_effect && g.bounds.iter().any(|b| b.last_ident() == "Sync"))
                });
                for it in items {
                    if let BracketItem::Effect(eff) = it
                        && eff.name == "Async"
                        && !ctx.effect_vars.contains("Async")
                    {
                        if callee_sync_bounded {
                            ctx.diagnostics.push(CheckDiagnostic {
                                file: None,
                                code: "E0313",
                                severity: "error",
                                symbol: ctx.qname.to_string(),
                                message:
                                    "cannot instantiate sync-bounded effect variable with `!Async`"
                                        .to_string(),
                                span: eff.span,
                            });
                        } else if !ctx.has_async_effect {
                            ctx.diagnostics.push(CheckDiagnostic {
                                file: None,
                                code: "E0315",
                                severity: "error",
                                symbol: ctx.qname.to_string(),
                                message:
                                    "instantiating `!Async` requires `! Async` in function effect set"
                                        .to_string(),
                                span: eff.span,
                            });
                        }
                    }
                }
            }

            // 7. Transitive `@unverified` taint check (Spec v0.1 §5.3 + v0.2 package quarantine)
            // The callee is the function the shared resolver names, as lowering calls it,
            // or the generic method a rewritten call names. A `.name()` call on a concrete
            // receiver is judged by the one method it runs; one through a spec-bounded type
            // parameter, or of unknown receiver, by every method of that name.
            let concrete_method = match constructor.kind {
                ExprKind::Field { ref name, .. } => ctx
                    .resolved_calls
                    .get(&(ctx.file_idx, expr.span))
                    .and_then(|r| r.method.as_ref())
                    .and_then(|m| m.key.as_deref())
                    .map(|key| (key, name.as_str())),
                _ => None,
            };
            let taint = match concrete_method {
                Some((key, name)) => ctx.fn_sigs.unverified_method(key, name),
                None => ctx.fn_sigs.unverified_callee(
                    constructor,
                    ctx.unverified_fns,
                    ctx.approved_unverified_fns,
                ),
            };
            if ctx.is_verified
                && let Some((callee_name, approved)) = taint
            {
                let pretty_callee = display_pkg_symbol(&callee_name, None);
                ctx.trust_audit.push(TrustAuditEntry {
                    // Ownership is filled in by the caller, which knows the function's package.
                    package: None,
                    symbol: display_pkg_symbol(ctx.qname, None),
                    kind: "transitively_tainted".to_string(),
                    detail: format!("verified function calls @unverified `{pretty_callee}`"),
                });
                if ctx.opts.strict_verify && !approved {
                    ctx.diagnostics.push(CheckDiagnostic {
                        file: None,
                        code: "V0301",
                        severity: "error",
                        symbol: display_pkg_symbol(ctx.qname, None),
                        message: format!(
                            "@verified function `{}` cannot call @unverified `{pretty_callee}` under --strict",
                            display_pkg_symbol(ctx.qname, None)
                        ),
                        span: expr.span,
                    });
                }
            }

            check_expr(callee, ctx);
            for a in args {
                check_expr(&a.expr, ctx);
            }
        }
        ExprKind::Bracket { target, items } => {
            // Disambiguation check: mixing explicit type/effect args with value exprs is E0118
            let has_type_or_eff = items
                .iter()
                .any(|i| matches!(i, BracketItem::Type(_) | BracketItem::Effect(_)));
            let has_value_expr = items
                .iter()
                .any(|i| matches!(i, BracketItem::Expr(e) if !looks_like_type_ident(e)));
            if has_type_or_eff && has_value_expr {
                ctx.diagnostics.push(CheckDiagnostic {
                    file: None,
                    code: "E0118",
                    severity: "error",
                    symbol: ctx.qname.to_string(),
                    message:
                        "ambiguous bracket suffix mixes type/effect arguments and value expressions"
                            .to_string(),
                    span: expr.span,
                });
            }
            check_expr(target, ctx);
            for it in items {
                if let BracketItem::Expr(e) = it {
                    check_expr(e, ctx);
                }
            }
        }
        ExprKind::Block(b) => check_block(b, ctx),
        ExprKind::If {
            cond,
            then_branch,
            else_branch,
        } => {
            check_expr(cond, ctx);
            check_block(then_branch, ctx);
            if let Some(el) = else_branch {
                check_expr(el, ctx);
            }
        }
        ExprKind::Match { scrutinee, arms } => {
            check_expr(scrutinee, ctx);
            for arm in arms {
                check_expr(&arm.body, ctx);
            }
        }
        ExprKind::For { iter, body, .. } => {
            check_expr(iter, ctx);
            check_block(body, ctx);
        }
        ExprKind::While { cond, body, .. } => {
            check_expr(cond, ctx);
            check_block(body, ctx);
        }
        ExprKind::Binary { lhs, rhs, .. } => {
            check_expr(lhs, ctx);
            check_expr(rhs, ctx);
        }
        ExprKind::Unary { expr: inner, .. }
        | ExprKind::Grouped(inner)
        | ExprKind::Try(inner)
        | ExprKind::Field { target: inner, .. }
        | ExprKind::Cast { expr: inner, .. }
        | ExprKind::Old(inner)
        | ExprKind::Closure { body: inner, .. } => check_expr(inner, ctx),
        ExprKind::Return(Some(e)) => check_expr(e, ctx),
        ExprKind::Tuple(es) | ExprKind::ArrayLit(es) => {
            for e in es {
                check_expr(e, ctx);
            }
        }
        ExprKind::StructLit { fields, .. } => {
            for f in fields {
                check_expr(&f.value, ctx);
            }
        }
        ExprKind::Quant { domain, body, .. } => {
            check_expr(domain, ctx);
            check_expr(body, ctx);
        }
        _ => {}
    }
}

fn verify_pool_alloc_access(pool_name: &str, span: Span, ctx: &mut FnCheckCtx<'_>) {
    let root_pool = ctx
        .subpool_origins
        .get(pool_name)
        .map(String::as_str)
        .unwrap_or(pool_name);

    if ctx.local_pools.contains(root_pool) {
        return;
    }

    if let Some(&mode) = ctx.stack_pools.get(root_pool) {
        if mode != ParamMode::Mut {
            ctx.diagnostics.push(CheckDiagnostic {
                file: None,
                code: "E0310",
                severity: "error",
                symbol: ctx.qname.to_string(),
                message: format!(
                    "allocating in stack pool `{root_pool}` mutates its cursor and requires `mut {root_pool}: @stack`"
                ),
                span,
            });
        }
        if !ctx.declared_allocs.contains(root_pool) {
            ctx.diagnostics.push(CheckDiagnostic {
                file: None,
                code: "E0311",
                severity: "error",
                symbol: ctx.qname.to_string(),
                message: format!(
                    "allocating in stack pool `{root_pool}` requires `! Alloc({root_pool})` in function effect set"
                ),
                span,
            });
        }
    }
}

fn check_concurrent_spawns(
    blk: &Block,
    scope_var: &str,
    spawned_mut_pools: &mut BTreeMap<String, (ParamMode, Span)>,
    ctx: &mut FnCheckCtx<'_>,
) {
    for st in &blk.stmts {
        let e = match &st.kind {
            StmtKind::Let { value, .. }
            | StmtKind::Pool { value, .. }
            | StmtKind::Assign { value, .. }
            | StmtKind::Expr(value) => value,
        };
        scan_spawn_expr(e, scope_var, spawned_mut_pools, ctx);
    }
    if let Some(tail) = &blk.tail {
        scan_spawn_expr(tail, scope_var, spawned_mut_pools, ctx);
    }
}

fn scan_spawn_expr(
    expr: &Expr,
    scope_var: &str,
    spawned_mut_pools: &mut BTreeMap<String, (ParamMode, Span)>,
    ctx: &mut FnCheckCtx<'_>,
) {
    if let ExprKind::Call { callee, args } = &expr.kind
        && let ExprKind::Field { target, name } = &callee.kind
        && name == "spawn"
        && matches!(&target.kind, ExprKind::Ident(s) if s == scope_var)
    {
        for a in args {
            collect_mut_pool_args(&a.expr, spawned_mut_pools, ctx);
        }
    }
}

type BranchAccesses = BTreeMap<String, (ParamMode, Span)>;

fn bind_callback(name: &str, value: &Expr, ctx: &mut FnCheckCtx<'_>) {
    let accesses = match &value.kind {
        ExprKind::Closure { .. } => Some(branch_accesses(value, ctx)),
        ExprKind::Ident(alias) => ctx.callback_accesses.get(alias).cloned(),
        _ => None,
    };
    if let Some(accesses) = accesses {
        ctx.callback_accesses.insert(name.to_owned(), accesses);
    } else {
        ctx.callback_accesses.remove(name);
    }
}

/// Enumerate explicit argument borrows and implicit pool-method receiver borrows.
/// Specialization uses the same rules after resolving forwarded callback captures.
pub fn visit_branch_accesses(
    expr: &Expr,
    is_pool: impl Fn(&str) -> bool,
    mut add: impl FnMut(String, ParamMode, Span),
) {
    visit::expr(expr, &mut |e| {
        if let ExprKind::Call { callee, args } = &e.kind {
            let target = match &callee.kind {
                ExprKind::Bracket { target, .. } => target.as_ref(),
                _ => callee,
            };
            if let ExprKind::Field { target: recv, name } = &target.kind
                && let Some(root) = expr_path_root(recv)
                && is_pool(&root)
            {
                let mode = if matches!(
                    name.as_str(),
                    "alloc"
                        | "try_alloc"
                        | "alloc_slice"
                        | "try_alloc_slice"
                        | "alloc_box"
                        | "try_alloc_box"
                        | "try_split"
                ) {
                    ParamMode::Mut
                } else {
                    ParamMode::In
                };
                add(root, mode, recv.span);
            }
            for a in args {
                if let Some(root) = expr_path_root(&a.expr) {
                    add(root, a.mode, a.span);
                }
            }
        }
    });
}

fn branch_accesses(expr: &Expr, ctx: &FnCheckCtx<'_>) -> BranchAccesses {
    let mut branch = BranchAccesses::new();
    let mut add = |root, mode, span| {
        let entry = branch.entry(root).or_insert((mode, span));
        if mode != ParamMode::In {
            *entry = (mode, span);
        }
    };
    visit_branch_accesses(
        expr,
        |root| {
            ctx.stack_pools.contains_key(root)
                || ctx.local_pools.contains(root)
                || ctx.subpool_origins.contains_key(root)
        },
        &mut add,
    );
    visit::expr(expr, &mut |e| {
        if let ExprKind::Ident(name) = &e.kind
            && let Some(accesses) = ctx.callback_accesses.get(name)
        {
            for (root, (mode, span)) in accesses {
                add(root.clone(), *mode, *span);
            }
        }
    });
    branch
}

fn collect_mut_pool_args(
    expr: &Expr,
    spawned_mut_pools: &mut BranchAccesses,
    ctx: &mut FnCheckCtx<'_>,
) {
    // A branch may borrow the same input sequentially. Compare only with siblings.
    let branch = branch_accesses(expr, ctx);
    for (root, (mode, span)) in &branch {
        if let Some((prior, (_, previous))) = spawned_mut_pools.iter().find(|(path, (m, _))| {
            paths_overlap(root, path) && (*m != ParamMode::In || *mode != ParamMode::In)
        }) {
            ctx.diagnostics.push(CheckDiagnostic {
                file: None,
                code: "E0305", severity: "error", symbol: ctx.qname.to_string(),
                message: format!("concurrent sibling tasks require disjoint mutable arguments: `{prior}` overlaps `{root}`"),
                span: previous.merge(*span),
            });
        }
    }
    spawned_mut_pools.extend(branch);
}

fn fn_has_direct_async(sig: &FnSig) -> bool {
    sig.effects.iter().any(|e| {
        e.name == "Async"
            || sig.generics.iter().any(|g| {
                g.is_effect
                    && g.name == e.name
                    && g.bounds.iter().any(|b| b.last_ident() == "Async")
            })
    })
}

fn fn_is_async_polymorphic(sig: &FnSig) -> bool {
    !fn_has_direct_async(sig)
        && sig.generics.iter().any(|g| {
            g.is_effect
                && !g.bounds.iter().any(|b| b.last_ident() == "Sync")
                && sig.effects.iter().any(|e| e.name == g.name)
        })
}

/// A function body to check: qualified name, whether it is verified, its package, its
/// declaration, and its file's index.
type ImplFn<'a> = (String, bool, Option<&'a str>, &'a FnDecl, usize);

fn discover_poly_async_instantiations(
    all_impl_fns: &[ImplFn<'_>],
    fn_sigs: &CallableSigs,
) -> BTreeSet<String> {
    let poly: BTreeMap<_, _> = all_impl_fns
        .iter()
        .filter(|(_, _, _, f, _)| fn_is_async_polymorphic(&f.sig))
        .map(|(q, ..)| (q.replace('.', "::"), q.as_str()))
        .collect();
    let mut async_instantiated: BTreeSet<String> = BTreeSet::new();
    let max_iters = (all_impl_fns.len() + 2).min(12);
    for _ in 0..max_iters {
        let mut changed = false;
        for (qname, _, _, f, _) in all_impl_fns {
            let caller_is_async = fn_has_direct_async(&f.sig) || async_instantiated.contains(qname);
            if !caller_is_async {
                continue;
            }
            let caller_poly_cbs: BTreeSet<&str> = f
                .sig
                .params
                .iter()
                .filter_map(|p| match p {
                    Param::Named {
                        name,
                        ty:
                            ParamType::Type(TypeExpr {
                                kind: TypeKind::Fn { effects, .. },
                                ..
                            }),
                        ..
                    } if !effects.is_empty() => Some(name.as_str()),
                    _ => None,
                })
                .collect();
            visit::block(&f.body, &mut |e| {
                let ExprKind::Call { callee, args } = &e.kind else {
                    return;
                };
                let explicit_async = matches!(&callee.kind, ExprKind::Bracket { items, .. }
                    if items.iter().any(|it| matches!(it, BracketItem::Effect(e) if e.name == "Async")));
                let Some(target) =
                    crate::layout::callee_path(callee).and_then(|p| fn_sigs.names.key(&p))
                else {
                    return;
                };
                if let Some(&symbol) = poly.get(&target)
                    && (explicit_async
                        || args.iter().any(|a| {
                            expr_passes_async(
                                &a.expr,
                                fn_sigs,
                                &async_instantiated,
                                &caller_poly_cbs,
                            )
                        }))
                {
                    changed |= async_instantiated.insert(symbol.to_string());
                }
            });
        }
        if !changed {
            break;
        }
    }
    async_instantiated
}

fn expr_passes_async(
    expr: &Expr,
    fn_sigs: &CallableSigs,
    async_instantiated: &BTreeSet<String>,
    caller_poly_cbs: &BTreeSet<&str>,
) -> bool {
    let mut found = false;
    visit::expr(expr, &mut |x| {
        if found {
            return;
        }
        match &x.kind {
            ExprKind::Await(_) | ExprKind::AsyncScope { .. } => found = true,
            ExprKind::Ident(n) => {
                if fn_sigs.value(x).is_some_and(fn_has_direct_async)
                    || caller_poly_cbs.contains(n.as_str())
                {
                    found = true;
                }
            }
            ExprKind::Path(_) => {
                if fn_sigs.value(x).is_some_and(fn_has_direct_async) {
                    found = true;
                }
            }
            ExprKind::Call { callee, .. } => {
                if let ExprKind::Bracket { items, .. } = &callee.kind
                    && items
                        .iter()
                        .any(|it| matches!(it, BracketItem::Effect(e) if e.name == "Async"))
                {
                    found = true;
                    return;
                }
                if let Some(path) = crate::layout::callee_path(callee)
                    && (matches!(path.as_ref(), "clock_sleep" | "clock_sleep_ns")
                        || fn_sigs.callee(callee).is_some_and(fn_has_direct_async)
                        || fn_sigs
                            .names
                            .key(&path)
                            .is_some_and(|key| async_instantiated.contains(&key))
                        || caller_poly_cbs.contains(path.as_ref()))
                {
                    found = true;
                }
            }
            _ => {}
        }
    });
    found
}

fn check_executable_contracts(
    symbol: &str,
    contracts: &[ContractClause],
    ghost_names: &BTreeSet<String>,
    diagnostics: &mut Vec<CheckDiagnostic>,
) {
    for c in contracts {
        scan_non_executable_expr(symbol, &c.expr, ghost_names, diagnostics);
    }
}

fn scan_non_executable_expr(
    symbol: &str,
    expr: &Expr,
    ghost_names: &BTreeSet<String>,
    diagnostics: &mut Vec<CheckDiagnostic>,
) {
    match &expr.kind {
        ExprKind::Call { callee, args } => {
            if let ExprKind::Ident(name) = &callee.kind
                && ghost_names.contains(name)
            {
                diagnostics.push(CheckDiagnostic {
                    file: None,
                    code: "V0302",
                    severity: "error",
                    symbol: symbol.to_string(),
                    message: format!(
                        "runtime-checked contract on `{symbol}` references erased `ghost fn {name}` (outside executable contract subset)"
                    ),
                    span: expr.span,
                });
            }
            for a in args {
                scan_non_executable_expr(symbol, &a.expr, ghost_names, diagnostics);
            }
        }
        ExprKind::Cast { expr: inner, ty } => {
            if let TypeKind::Named { path, .. } = &ty.kind
                && matches!(path.last_ident(), "real" | "int")
            {
                diagnostics.push(CheckDiagnostic {
                    file: None,
                    code: "V0302",
                    severity: "error",
                    symbol: symbol.to_string(),
                    message: format!(
                        "runtime-checked contract on `{symbol}` uses mathematical ghost type `{}`",
                        path.last_ident()
                    ),
                    span: expr.span,
                });
            }
            scan_non_executable_expr(symbol, inner, ghost_names, diagnostics);
        }
        ExprKind::Quant { .. } => {
            diagnostics.push(CheckDiagnostic {
                file: None,
                code: "V0302",
                severity: "error",
                symbol: symbol.to_string(),
                message: format!(
                    "runtime-checked contract on `{symbol}` uses a quantifier, which the runtime cannot evaluate"
                ),
                span: expr.span,
            });
        }
        ExprKind::Old(_) => {
            diagnostics.push(CheckDiagnostic {
                file: None,
                code: "V0302",
                severity: "error",
                symbol: symbol.to_string(),
                message: format!(
                    "runtime-checked contract on `{symbol}` uses `old(..)`, which the runtime cannot evaluate"
                ),
                span: expr.span,
            });
        }
        ExprKind::Binary { lhs, rhs, .. } => {
            scan_non_executable_expr(symbol, lhs, ghost_names, diagnostics);
            scan_non_executable_expr(symbol, rhs, ghost_names, diagnostics);
        }
        ExprKind::Unary { expr: inner, .. } | ExprKind::Grouped(inner) => {
            scan_non_executable_expr(symbol, inner, ghost_names, diagnostics)
        }
        ExprKind::Match { scrutinee, arms } => {
            scan_non_executable_expr(symbol, scrutinee, ghost_names, diagnostics);
            for a in arms {
                scan_non_executable_expr(symbol, &a.body, ghost_names, diagnostics);
            }
        }
        _ => {}
    }
}

fn extract_method_call(callee: &Expr) -> Option<(&str, &str)> {
    match &callee.kind {
        ExprKind::Field { target, name } => {
            if let ExprKind::Ident(recv) = &target.kind {
                return Some((recv.as_str(), name.as_str()));
            }
            if let ExprKind::Field { name: inner, .. } = &target.kind {
                return Some((inner.as_str(), name.as_str()));
            }
            None
        }
        ExprKind::Bracket { target, .. } => extract_method_call(target),
        _ => None,
    }
}

fn extract_receiver_path(callee: &Expr) -> Option<String> {
    match &callee.kind {
        ExprKind::Field { target, .. } => expr_path_root(target),
        ExprKind::Bracket { target, .. } => extract_receiver_path(target),
        _ => None,
    }
}

fn extract_split_parent(expr: &Expr) -> Option<String> {
    match &expr.kind {
        ExprKind::Try(inner) => extract_split_parent(inner),
        ExprKind::Call { callee, .. } => {
            if let ExprKind::Field { target, name } = &callee.kind
                && name == "try_split"
                && let ExprKind::Ident(p) = &target.kind
            {
                return Some(p.clone());
            }
            None
        }
        _ => None,
    }
}

fn extract_pool_push_path(expr: &Expr) -> Option<String> {
    match &expr.kind {
        ExprKind::Try(inner) => extract_pool_push_path(inner),
        ExprKind::Call { callee, .. } => {
            if let ExprKind::Field { target, name } = &callee.kind
                && matches!(name.as_str(), "push" | "try_push" | "insert" | "try_insert")
            {
                return expr_path_root(target);
            }
            None
        }
        _ => None,
    }
}

fn expr_path_root(expr: &Expr) -> Option<String> {
    match &expr.kind {
        ExprKind::Grouped(inner) => expr_path_root(inner),
        ExprKind::Ident(s) => Some(s.clone()),
        ExprKind::SelfRef => Some("self".to_string()),
        ExprKind::Field { target, name } => Some(format!("{}.{name}", expr_path_root(target)?)),
        _ => None,
    }
}

fn paths_overlap(a: &str, b: &str) -> bool {
    if a == b {
        return true;
    }
    if let Some(rest) = a.strip_prefix(b)
        && rest.starts_with('.')
    {
        return true;
    }
    if let Some(rest) = b.strip_prefix(a)
        && rest.starts_with('.')
    {
        return true;
    }
    false
}

fn ident_starts_uppercase(s: &str) -> bool {
    s.rsplit("__")
        .next()
        .unwrap_or(s)
        .chars()
        .next()
        .is_some_and(|c| c.is_ascii_uppercase())
}

fn looks_like_type_ident(e: &Expr) -> bool {
    match &e.kind {
        ExprKind::Ident(s) => ident_starts_uppercase(s),
        ExprKind::Path(p) => ident_starts_uppercase(p.last_ident()),
        _ => false,
    }
}

fn has_attr(attrs: &[Attr], name: &str) -> bool {
    attrs.iter().any(|a| a.name == name)
}

fn format_effect(e: &EffectSpec) -> String {
    match &e.arg {
        Some(a) => format!("{}({a})", e.name),
        None => e.name.clone(),
    }
}

fn build_surface_fn(prefix: &str, sig: &FnSig, is_verified: bool, is_ghost: bool) -> SurfaceFn {
    let qualified_name = if prefix.is_empty() {
        sig.name.clone()
    } else {
        format!("{prefix}::{}", sig.name)
    };
    let effects: Vec<String> = sig.effects.iter().map(format_effect).collect();
    let pools: Vec<String> = sig
        .params
        .iter()
        .filter_map(|p| match p {
            Param::Named {
                mode,
                name,
                ty: ParamType::StackPool,
                ..
            } => Some(format!(
                "{}{name}: @stack",
                match mode {
                    ParamMode::Mut => "mut ",
                    ParamMode::Move => "move ",
                    ParamMode::In => "",
                }
            )),
            _ => None,
        })
        .collect();
    let mut dummy_file = SourceFile {
        origin: None,
        unbound_values: None,
        local_values: Default::default(),
        lock_reads: Default::default(),
        std_module: None,
        bundled_std: false,
        package_id: None,
        imports: Vec::new(),
        items: vec![TopItem {
            comments: Vec::new(),
            attrs: Vec::new(),
            visibility: Visibility::Public,
            kind: TopItemKind::Spec(SpecDecl {
                resolved_ghosts: Vec::new(),
                path: Path {
                    segments: vec![PathSegment {
                        name: "_".into(),
                        sep: PathSep::None,
                    }],
                    span: Span::default(),
                },
                generics: Vec::new(),
                bounds: Vec::new(),
                members: vec![SpecMember {
                    comments: Vec::new(),
                    attrs: Vec::new(),
                    visibility: Visibility::Public,
                    kind: SpecMemberKind::FnSig(FnSig {
                        contracts: Vec::new(),
                        ..sig.clone()
                    }),
                    span: sig.span,
                }],
            }),
            span: sig.span,
        }],
        trailing_comments: Vec::new(),
    };
    let formatted = trout_syntax::format_file(&dummy_file);
    let sig_line = formatted.lines().nth(1).unwrap_or("").trim().to_string();

    // Format individual contract clauses cleanly
    let mut contracts = Vec::new();
    for c in &sig.contracts {
        dummy_file.items[0].kind = TopItemKind::Spec(SpecDecl {
            resolved_ghosts: Vec::new(),
            path: Path {
                segments: vec![PathSegment {
                    name: "_".into(),
                    sep: PathSep::None,
                }],
                span: Span::default(),
            },
            generics: Vec::new(),
            bounds: Vec::new(),
            members: vec![SpecMember {
                comments: Vec::new(),
                attrs: Vec::new(),
                visibility: Visibility::Module,
                kind: SpecMemberKind::FnSig(FnSig {
                    name: "_".into(),
                    generics: Vec::new(),
                    inherited_generics: 0,
                    params: Vec::new(),
                    ret_type: None,
                    effects: Vec::new(),
                    contracts: vec![c.clone()],
                    span: c.span,
                }),
                span: c.span,
            }],
        });
        let cf = trout_syntax::format_file(&dummy_file);
        if let Some(line) = cf.lines().nth(2) {
            contracts.push(line.trim().to_string());
        }
    }

    SurfaceFn {
        qualified_name,
        signature_summary: sig_line,
        effects,
        pools,
        is_verified,
        is_ghost,
        contracts,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A rewritten generic method call is never looked up through the resolver, and a
    /// key that names no generic method is an error, not a call without a signature.
    #[test]
    fn a_rewritten_call_naming_no_generic_method_is_an_error() {
        let mut file = trout_syntax::parse_source(
            "pub fn m() -> i64 ! IO {\n    0\n}\n\npub fn caller() -> i64 {\n    m()\n}\n",
        )
        .unwrap();
        let TopItemKind::Fn(caller) = &mut file.items[1].kind else {
            panic!("caller is a function");
        };
        let Some(Expr {
            kind: ExprKind::Call { callee, .. },
            ..
        }) = caller.body.tail.as_deref_mut()
        else {
            panic!("caller's body is a call");
        };
        callee.kind = ExprKind::Ident("S::m".into());
        let callee = callee.clone();
        let files = [file];

        let mut sigs = CallableSigs {
            names: crate::callable_keys::CallableNames::index(&files),
            ..Default::default()
        };
        let TopItemKind::Fn(m) = &files[0].items[0].kind else {
            panic!("m is a function");
        };
        sigs.callables.insert("m".into(), m.sig.clone());
        // A free function cannot satisfy either spelling of an absent method.
        assert!(sigs.named("S::m").is_none());
        assert!(sigs.callee(&callee).is_none());

        let mut diagnostics = Vec::new();
        sigs.check_rewritten_calls(&files, &mut diagnostics);
        assert_eq!(diagnostics.len(), 1, "{diagnostics:?}");
        assert_eq!(diagnostics[0].code, "E0216");
        assert_eq!(diagnostics[0].symbol, "caller");
        assert!(diagnostics[0].message.contains("`S::m`"));

        sigs.add_generic_method("S::m", &m.sig, false, false);
        diagnostics.clear();
        sigs.check_rewritten_calls(&files, &mut diagnostics);
        assert!(diagnostics.is_empty(), "{diagnostics:?}");
        assert!(sigs.callee(&callee).is_some());
    }
}
