//! Refuse duplicate definitions (`E0319`): two callables that share a key in one of the
//! indexes that pick exactly one definition by name, test code included.
//!
//! - Lowering (`trout-mir`) keys a top-level function by its bare name and a method with a
//!   receiver as `Struct__name` (the bare name when its type is not a struct); a
//!   `trusted extern` function's name takes priority over both. A receiverless impl
//!   function gets a key of its own and is called by its path, `<impl path>::name`.
//! - The verifier's callee index keys a top-level function by its name, a receiverless
//!   impl function by the same `<impl path>::name`, and a method as `Type::name`.
//!
//! - Both resolve a call path they do not know (`S::new` for a receiverless function of
//!   `impl Spec for S`, whose path is `Spec::new`) by its last segment alone.
//! - Verdicts and cached proofs are keyed by the report symbol: a top-level function's
//!   name, or `callable_keys::member_symbol` for an impl member.
//!
//! Each keeps one definition per key, so a duplicate would let callers be proven against
//! one definition's contract while the build runs another's body, or let one function's
//! verdict answer for another. Receiverless functions of one name on different types
//! (`S::new`, `T::new` in `impl S` and `impl T`) or next to a top-level function of that
//! name have distinct keys and are accepted. Test code counts: a test member shadowing a
//! method would otherwise lend its (unverified) contract to callers of the real one.
//!
//! The check runs on the linked workspace, where dependency functions and types are
//! package-qualified, so most keys only collide within one package. Member names are not
//! qualified, so the bare-name rule for spec impls' receiverless functions spans packages,
//! as the bare-name resolution it guards does. A diagnostic names the package it is in.

use crate::callable_keys;
use crate::checker::CheckDiagnostic;
use crate::pkg::display_pkg_symbol;
use std::collections::BTreeSet;
use trout_syntax::ast::*;
use trout_syntax::span::Span;
use trout_syntax::visit;

/// The type an impl block adds methods to, as the verifier's callee index keys it.
fn impl_type_name(imp: &ImplDecl) -> &str {
    match &imp.for_type {
        Some(TypeExpr {
            kind: TypeKind::Named { path, .. },
            ..
        }) => path.last_ident(),
        _ => imp.path.last_ident(),
    }
}

fn struct_names(files: &[SourceFile]) -> BTreeSet<&str> {
    let mut names = BTreeSet::new();
    for item in files.iter().flat_map(|f| &f.items) {
        match &item.kind {
            TopItemKind::Struct(s) => {
                names.insert(s.name.as_str());
            }
            TopItemKind::Spec(sp) => {
                for m in &sp.members {
                    if let SpecMemberKind::Struct(s) = &m.kind {
                        names.insert(s.name.as_str());
                    }
                }
            }
            _ => {}
        }
    }
    names
}

/// The keys already taken, one set per index.
#[derive(Default)]
struct Keys {
    /// Lowering's function keys: top-level functions and receiver methods.
    lowered: BTreeSet<String>,
    /// `trusted extern` function names.
    externs: BTreeSet<String>,
    /// Call paths of receiverless impl functions (lowering's and the verifier's).
    statics: BTreeSet<String>,
    /// The verifier's method keys, `Type::name`.
    methods: BTreeSet<String>,
    /// Report symbols of impl members.
    symbols: BTreeSet<String>,
}

/// Reports every callable whose key in one of the indexes is already taken.
pub(crate) fn check(files: &[SourceFile], diagnostics: &mut Vec<CheckDiagnostic>) {
    let structs = struct_names(files);
    let mut keys = Keys::default();
    // (name, whether in an impl of a spec for a type, package, span) of receiverless impl
    // functions.
    let mut statics: Vec<(String, bool, Option<&str>, Span)> = Vec::new();
    for file in files {
        let pkg = file.package_id.as_deref();
        for item in &file.items {
            match &item.kind {
                TopItemKind::Fn(d) => {
                    if !keys.lowered.insert(d.sig.name.clone()) {
                        diagnostics.push(duplicate(&d.sig.name, pkg, d.sig.span));
                    }
                }
                TopItemKind::ExternBlock(ex) => {
                    for sig in &ex.fns {
                        if !keys.externs.insert(sig.name.clone()) {
                            diagnostics.push(duplicate(&sig.name, pkg, sig.span));
                        }
                    }
                }
                TopItemKind::Impl(imp) => {
                    let ty = impl_type_name(imp);
                    let lowered_on = callable_keys::impl_struct(imp, |s| structs.contains(s));
                    for m in &imp.members {
                        let ImplMemberKind::Fn(d) = &m.kind else {
                            continue;
                        };
                        let name = &d.sig.name;
                        let symbol = callable_keys::member_symbol(imp, name);
                        if !keys.symbols.insert(symbol.clone()) {
                            diagnostics.push(duplicate(&symbol, pkg, d.sig.span));
                            continue;
                        }
                        if !callable_keys::has_receiver(&d.sig) {
                            let path = callable_keys::static_call_path(imp, name);
                            if !keys.statics.insert(path.clone()) {
                                diagnostics.push(duplicate(&path, pkg, d.sig.span));
                            }
                            statics.push((name.clone(), imp.for_type.is_some(), pkg, d.sig.span));
                            continue;
                        }
                        let member = format!("{ty}::{name}");
                        let key = callable_keys::member_key(lowered_on.as_deref(), &d.sig);
                        if !keys.lowered.insert(key.clone()) {
                            let shown = if key == *name { key } else { member };
                            diagnostics.push(duplicate(&shown, pkg, d.sig.span));
                        } else if !keys.methods.insert(member.clone()) {
                            diagnostics.push(duplicate(&member, pkg, d.sig.span));
                        }
                    }
                }
                _ => {}
            }
        }
    }
    // A call by a bare name or by a path lowering does not know resolves to an extern of
    // that name first, so an extern may share its name with no function at all.
    for file in files {
        let pkg = file.package_id.as_deref();
        for item in &file.items {
            if let TopItemKind::ExternBlock(ex) = &item.kind {
                for sig in &ex.fns {
                    let named = keys.lowered.contains(&sig.name)
                        || statics.iter().any(|(n, ..)| *n == sig.name);
                    if named {
                        diagnostics.push(duplicate(&sig.name, pkg, sig.span));
                    }
                }
            }
        }
    }
    // A receiverless function of `impl Spec for T`, called as `T::name`, resolves by its
    // bare name, so that name must belong to it alone.
    for (i, (name, in_spec_impl, pkg, span)) in statics.iter().enumerate() {
        let shared = keys.lowered.contains(name)
            || statics
                .iter()
                .enumerate()
                .any(|(j, (other, ..))| j != i && other == name);
        if *in_spec_impl && shared {
            diagnostics.push(duplicate(name, *pkg, *span));
        }
    }
    ambiguous_calls(files, &keys, &statics, diagnostics);
}

/// Refuses a reference that names a receiverless impl function only by a name several of
/// them share: a bare `new` (called or passed as a value), or a path that is no function's
/// own (`U::new`). Lowering, the checker's signature index and the verifier would each
/// pick some definition by that name, so the reference is refused rather than checked
/// against the wrong one. An identifier is refused even when it could be a local of that
/// name: telling the two apart needs scopes, and failing closed only asks for a rename.
fn ambiguous_calls(
    files: &[SourceFile],
    keys: &Keys,
    statics: &[(String, bool, Option<&str>, Span)],
    diagnostics: &mut Vec<CheckDiagnostic>,
) {
    let mut counts: std::collections::BTreeMap<&str, usize> = Default::default();
    for (name, ..) in statics {
        *counts.entry(name.as_str()).or_default() += 1;
    }
    let ambiguous: BTreeSet<&str> = counts
        .into_iter()
        .filter(|(name, n)| *n > 1 && !keys.lowered.contains(*name))
        .map(|(name, _)| name)
        .collect();
    if ambiguous.is_empty() {
        return;
    }
    // Paths that name one function exactly: call paths, and `Type::name` for spec impls.
    let mut exact: BTreeSet<String> = keys.statics.clone();
    for imp in files
        .iter()
        .flat_map(|f| &f.items)
        .filter_map(|i| match &i.kind {
            TopItemKind::Impl(imp) => Some(imp),
            _ => None,
        })
    {
        if let Some(TypeExpr {
            kind: TypeKind::Named { path, .. },
            ..
        }) = &imp.for_type
        {
            for m in &imp.members {
                // As the checker's signature index: only receiverless functions.
                if let ImplMemberKind::Fn(d) = &m.kind
                    && !callable_keys::has_receiver(&d.sig)
                {
                    exact.insert(format!(
                        "{}::{}",
                        path.display_str().replace('.', "::"),
                        d.sig.name
                    ));
                }
            }
        }
    }
    for file in files {
        let pkg = file.package_id.as_deref();
        for decl in visit::functions(file) {
            let mut scan = |target: &Expr| {
                let name = match &target.kind {
                    ExprKind::Ident(n) if !n.contains("::") => n.clone(),
                    ExprKind::Path(p) => {
                        let path = p.display_str().replace('.', "::");
                        if exact.contains(&path) {
                            return;
                        }
                        p.last_ident().to_string()
                    }
                    _ => return,
                };
                if ambiguous.contains(name.as_str()) {
                    let place = pkg.map_or_else(String::new, |p| format!(" in package `{p}`"));
                    diagnostics.push(CheckDiagnostic {
                        code: "E0319",
                        severity: "error",
                        symbol: decl.sig.name.clone(),
                        message: format!(
                            "ambiguous reference to `{name}`{place}: several receiverless impl \
                             functions are named `{name}`; name one by its path \
                             (`Type::{name}`), and rename any local of that name"
                        ),
                        span: target.span,
                    });
                }
            };
            for c in &decl.sig.contracts {
                visit::expr(&c.expr, &mut scan);
            }
            visit::block(&decl.body, &mut scan);
        }
    }
}

/// `E0319` for `key`, defined (again) in package `pkg` (`None` outside any package).
fn duplicate(key: &str, pkg: Option<&str>, span: Span) -> CheckDiagnostic {
    let shown = match key.split_once("::") {
        Some((ty, m)) => format!("{}::{m}", display_pkg_symbol(ty, None)),
        None => display_pkg_symbol(key, None),
    };
    let place = pkg.map_or_else(String::new, |p| format!(" in package `{p}`"));
    CheckDiagnostic {
        code: "E0319",
        severity: "error",
        symbol: key.to_string(),
        message: format!(
            "duplicate definition of `{shown}`{place}: a function, or a method of one type, \
             may be defined only once where a call or a verdict picks it by name (test code \
             included)"
        ),
        span,
    }
}
