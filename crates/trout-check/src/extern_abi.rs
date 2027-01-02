//! Validate `trusted extern` declarations (`E0328`): the ABI string, the C-ABI type
//! allowlist, parameter shapes, reserved symbol names, and the target.
//!
//! Call sites are checked against these signatures by the call checker, so an invalid
//! call fails in `trout check` rather than later in lowering or code generation.

use crate::checker::CheckDiagnostic;
use crate::target::TargetProfile;
use std::collections::{BTreeMap, BTreeSet};
use trout_syntax::visit;
use trout_syntax::{ast::*, span::Span};

/// The only foreign ABI Trout binds.
pub(crate) const SUPPORTED_ABI: &str = "C";

/// Prefixes owned by Trout's own exported and runtime symbols.
const RESERVED_PREFIXES: [&str; 2] = ["trout_", "pkg__"];

const C_SCALARS: [&str; 13] = [
    "bool", "i8", "i16", "i32", "i64", "isize", "u8", "u16", "u32", "u64", "usize", "f32", "f64",
];

/// Whether `name` is a scalar type that crosses the C ABI by value.
pub(crate) fn is_c_scalar(name: &str) -> bool {
    C_SCALARS.contains(&name)
}

/// The C scalar a type expression names, if it names one.
pub(crate) fn c_scalar_name(ty: &TypeExpr) -> Option<&str> {
    match &ty.kind {
        TypeKind::Named {
            path,
            args,
            member: None,
            region: None,
        } if args.is_empty() && path.segments.len() == 1 && is_c_scalar(path.last_ident()) => {
            Some(path.last_ident())
        }
        _ => None,
    }
}

fn describe(ty: &TypeExpr) -> String {
    match &ty.kind {
        TypeKind::Named { path, .. } => path.display_str(),
        TypeKind::Array { .. } => "an array".into(),
        TypeKind::Tuple(_) => "a tuple".into(),
        TypeKind::Dyn(_) => "a `dyn` spec object".into(),
        TypeKind::Fn { .. } => "a function type".into(),
    }
}

fn diag(sig: &FnSig, span: Span, message: String) -> CheckDiagnostic {
    CheckDiagnostic {
        code: "E0328",
        severity: "error",
        symbol: sig.name.clone(),
        message,
        file: None,
        span,
    }
}

fn diag_in(file: usize, sig: &FnSig, span: Span, message: String) -> CheckDiagnostic {
    CheckDiagnostic {
        file: Some(file),
        ..diag(sig, span, message)
    }
}

/// Reports every way a `trusted extern` block is not a valid C ABI binding.
pub(crate) fn check_block(ex: &ExternBlock, out: &mut Vec<CheckDiagnostic>) {
    for (index, (sig, symbol)) in ex.bindings().enumerate() {
        if ex.is_blocking(index) {
            check_blocking(sig, out);
        }
        if ex.abi != SUPPORTED_ABI {
            out.push(diag(
                sig,
                sig.span,
                format!(
                    "unsupported ABI \"{}\" for `trusted extern` function `{}`: only \"{SUPPORTED_ABI}\" is supported",
                    ex.abi, sig.name
                ),
            ));
        }
        if let Some(prefix) = RESERVED_PREFIXES.iter().find(|p| symbol.starts_with(**p)) {
            out.push(diag(
                sig,
                sig.span,
                format!(
                    "`trusted extern` function `{}` binds C symbol `{symbol}`, which uses the reserved `{prefix}` prefix; bind it under another name with `@link_name`",
                    sig.name
                ),
            ));
        }
        if !sig.generics.is_empty() {
            out.push(diag(
                sig,
                sig.span,
                format!(
                    "`trusted extern` function `{}` cannot be generic: C has no monomorphization",
                    sig.name
                ),
            ));
        }
        for param in &sig.params {
            match param {
                Param::Receiver { span, .. } => out.push(diag(
                    sig,
                    *span,
                    format!(
                        "`trusted extern` function `{}` cannot take a `self` receiver",
                        sig.name
                    ),
                )),
                Param::Named {
                    mode,
                    name,
                    ty,
                    span,
                } => {
                    if *mode != ParamMode::In {
                        out.push(diag(
                            sig,
                            *span,
                            format!(
                                "parameter `{name}` of `trusted extern` function `{}` must be passed by value; `mut` and `move` modes have no C ABI meaning",
                                sig.name
                            ),
                        ));
                    }
                    match ty {
                        ParamType::StackPool => out.push(diag(
                            sig,
                            *span,
                            format!(
                                "parameter `{name}` of `trusted extern` function `{}` cannot be a `@stack` pool: pools are not C ABI values",
                                sig.name
                            ),
                        )),
                        ParamType::Type(t) if c_scalar_name(t).is_none() => out.push(diag(
                            sig,
                            t.span,
                            unsupported_type(sig, &format!("parameter `{name}`"), t),
                        )),
                        ParamType::Type(_) => {}
                    }
                }
            }
        }
        if let Some(ret) = &sig.ret_type
            && c_scalar_name(ret).is_none()
        {
            out.push(diag(
                sig,
                ret.span,
                unsupported_type(sig, "return type", ret),
            ));
        }
    }
}

/// A `@blocking` function runs on a pool worker through the registered
/// `int64_t (*)(int64_t)` entry point, so it takes one integer and returns one integer.
fn check_blocking(sig: &FnSig, out: &mut Vec<CheckDiagnostic>) {
    fn integer(t: &TypeExpr) -> bool {
        c_scalar_name(t).is_some_and(|n| !matches!(n, "f32" | "f64"))
    }
    let param_ok = matches!(
        sig.params.as_slice(),
        [Param::Named { ty: ParamType::Type(t), .. }] if integer(t)
    );
    let ret_ok = sig.ret_type.as_ref().is_some_and(integer);
    if !param_ok || !ret_ok {
        out.push(diag(
            sig,
            sig.span,
            format!(
                "`@blocking` function `{}` must take exactly one integer or `bool` parameter and return an integer or `bool`: it is offloaded through an `int64_t (*)(int64_t)` worker entry",
                sig.name
            ),
        ));
    }
}

fn unsupported_type(sig: &FnSig, what: &str, ty: &TypeExpr) -> String {
    format!(
        "{what} of `trusted extern` function `{}` has type {} which is not a C ABI scalar (bool, i8-i64, u8-u64, usize, f32, f64)",
        sig.name,
        describe(ty)
    )
}

/// Reports `trusted extern` declarations on a target that has no C ABI to import from.
pub fn check_target(files: &[SourceFile], target: TargetProfile) -> Vec<CheckDiagnostic> {
    if !target.is_wasm() {
        return Vec::new();
    }
    let mut out = Vec::new();
    for item in files.iter().flat_map(|f| &f.items) {
        if let TopItemKind::ExternBlock(ex) = &item.kind {
            for sig in &ex.fns {
                out.push(diag(
                    sig,
                    sig.span,
                    format!(
                        "`trusted extern \"{}\"` function `{}` is not supported on `{}`: FFI is available on native targets only",
                        ex.abi, sig.name, target.triple
                    ),
                ));
            }
        }
    }
    out
}

/// Reports declarations that disagree about a C symbol or about what a Trout name binds.
/// Packages may bind one C symbol, under one name or several, so long as they agree on its
/// C signature; one Trout name must bind one C symbol because lowering resolves it globally.
pub(crate) fn check_shared_symbols(files: &[SourceFile], out: &mut Vec<CheckDiagnostic>) {
    let mut by_symbol: BTreeMap<&str, (Option<&str>, &FnSig)> = BTreeMap::new();
    let mut by_name: BTreeMap<&str, (Option<&str>, &str)> = BTreeMap::new();
    for (file_idx, file) in files.iter().enumerate() {
        let pkg = file.package_id.as_deref();
        let place = |p: Option<&str>| p.map_or_else(String::new, |p| format!(" (package `{p}`)"));
        for item in &file.items {
            let TopItemKind::ExternBlock(ex) = &item.kind else {
                continue;
            };
            for (sig, symbol) in ex.bindings() {
                match by_symbol.get(symbol) {
                    Some((first_pkg, first)) if !same_c_signature(first, sig) => {
                        out.push(diag_in(
                            file_idx,
                            sig,
                            sig.span,
                            format!(
                                "C symbol `{symbol}` is declared with conflicting signatures{} and{}",
                                place(*first_pkg),
                                place(pkg),
                            ),
                        ));
                    }
                    Some(_) => {}
                    None => {
                        by_symbol.insert(symbol, (pkg, sig));
                    }
                }
                match by_name.get(sig.name.as_str()) {
                    Some((first_pkg, first)) if *first != symbol => {
                        out.push(diag_in(
                            file_idx,
                            sig,
                            sig.span,
                            format!(
                                "`trusted extern` function `{}` binds C symbol `{symbol}` but is already bound to `{first}`{}; rename one or use `@link_name`",
                                sig.name,
                                place(*first_pkg),
                            ),
                        ));
                    }
                    Some(_) => {}
                    None => {
                        by_name.insert(&sig.name, (pkg, symbol));
                    }
                }
            }
        }
    }
}

fn same_c_signature(a: &FnSig, b: &FnSig) -> bool {
    let shape = |s: &FnSig| -> Vec<Option<String>> {
        s.params
            .iter()
            .map(|p| match p {
                Param::Named {
                    ty: ParamType::Type(t),
                    ..
                } => Some(describe(t)),
                _ => None,
            })
            .chain(std::iter::once(s.ret_type.as_ref().map(describe)))
            .collect()
    };
    shape(a) == shape(b)
}

/// Checks the `req`/`ens` guards of a `trusted extern`. They are compiled to runtime checks
/// around the foreign call, so each must be a boolean expression over the parameters, the
/// result (`ret`, `ens` only) and constants, using only forms the MIR lowering evaluates:
/// `old(..)` and quantifiers are not among them.
pub(crate) fn check_contracts(
    sig: &FnSig,
    consts: &BTreeSet<String>,
    ghosts: &BTreeSet<String>,
    out: &mut Vec<CheckDiagnostic>,
) {
    let params: BTreeSet<&str> = sig
        .params
        .iter()
        .filter_map(|p| match p {
            Param::Named { name, .. } => Some(name.as_str()),
            Param::Receiver { .. } => None,
        })
        .collect();
    let returns_value = sig.ret_type.is_some();
    for clause in &sig.contracts {
        let is_ens = clause.kind == ContractKind::Ens;
        if !matches!(clause.kind, ContractKind::Req | ContractKind::Ens) {
            out.push(diag(
                sig,
                clause.span,
                format!(
                    "`trusted extern` function `{}` accepts only `req` and `ens` clauses",
                    sig.name
                ),
            ));
            continue;
        }
        let mut callees = BTreeSet::new();
        visit::expr(&clause.expr, &mut |e| {
            if let ExprKind::Call { callee, .. } = &e.kind {
                callees.insert((callee.span.start, callee.span.end));
            }
        });
        let mut bad = Vec::new();
        visit::expr(&clause.expr, &mut |e| match &e.kind {
            ExprKind::Old(_) => bad.push((
                "V0302",
                e.span,
                "`old(..)` is not supported in a runtime-checked extern guard".to_string(),
            )),
            ExprKind::Quant { .. } => bad.push((
                "V0302",
                e.span,
                "quantifiers are not supported in a runtime-checked extern guard".to_string(),
            )),
            ExprKind::Ident(n) if !callees.contains(&(e.span.start, e.span.end)) => {
                let known = params.contains(n.as_str())
                    || consts.contains(n)
                    || (n == "ret" && is_ens && returns_value);
                if !known && !ghosts.contains(n) {
                    bad.push((
                        "E0328",
                        e.span,
                        format!("unknown name `{n}` in extern guard"),
                    ));
                }
            }
            _ => {}
        });
        for (code, span, message) in bad {
            out.push(CheckDiagnostic {
                code,
                ..diag(sig, span, format!("`{}`: {message}", sig.name))
            });
        }
    }
}
