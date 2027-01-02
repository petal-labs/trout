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
//! - A reference by bare name or partial path is resolved by one resolver the checker,
//!   lowering and the verifier share (`callable_keys::CallableNames`); a reference it
//!   finds ambiguous is refused here.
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
//! qualified, so an ambiguous bare name can span packages, as the resolution it guards
//! does. A diagnostic names the package it is in.

use crate::callable_keys;
use crate::checker::{CheckDiagnostic, set_file};
use crate::pkg::display_pkg_symbol;
use std::collections::{BTreeSet, HashSet};
use trout_syntax::ast::*;
use trout_syntax::span::Span;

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
    /// `trusted extern` function names per package; packages may bind one C symbol.
    externs: BTreeSet<(Option<String>, String)>,
    /// Call paths of receiverless impl functions (lowering's and the verifier's).
    statics: BTreeSet<String>,
    /// The verifier's method keys, `Type::name`.
    methods: BTreeSet<String>,
    /// Report symbols of impl members.
    symbols: BTreeSet<String>,
}

/// Reports every callable whose key in one of the indexes is already taken.
pub(crate) fn check(files: &[SourceFile], diagnostics: &mut Vec<CheckDiagnostic>) {
    check_definitions(files, diagnostics);
    ambiguous_references(files, diagnostics);
}

/// Check declaration collisions before any lowering index can discard a body.
pub fn check_definitions(files: &[SourceFile], diagnostics: &mut Vec<CheckDiagnostic>) {
    let structs = struct_names(files);
    let enums: BTreeSet<&str> = files
        .iter()
        .flat_map(|f| &f.items)
        .filter_map(|item| match &item.kind {
            TopItemKind::Enum(e) => Some(e.name.as_str()),
            _ => None,
        })
        .collect();
    let mut keys = Keys::default();
    let names = callable_keys::CallableNames::index(files);
    let mut constants = BTreeSet::new();
    for (file_idx, file) in files.iter().enumerate() {
        let found = diagnostics.len();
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
                        if !keys
                            .externs
                            .insert((pkg.map(str::to_owned), sig.name.clone()))
                        {
                            diagnostics.push(duplicate(&sig.name, pkg, sig.span));
                        }
                    }
                }
                TopItemKind::Spec(spec) => {
                    for member in &spec.members {
                        if let SpecMemberKind::Const(c) = &member.kind {
                            let key = format!("{}::{}", spec.path.owner_key(), c.name);
                            if !constants.insert(key.clone()) {
                                diagnostics.push(duplicate(&key, pkg, member.span));
                            }
                        }
                    }
                }
                TopItemKind::Impl(imp) => {
                    let ty = imp.receiver_key().unwrap_or_else(|| imp.path.owner_key());
                    let lowered_on = callable_keys::impl_struct(imp, |s| {
                        structs.contains(s)
                            || enums.contains(s)
                            || callable_keys::is_builtin_receiver_type(s)
                    });
                    for m in &imp.members {
                        if let ImplMemberKind::Const(c) = &m.kind {
                            let key = callable_keys::static_call_path(imp, &c.name);
                            if !constants.insert(key.clone()) {
                                diagnostics.push(duplicate(&key, pkg, m.span));
                            }
                        }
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
                            let path = names.static_path(imp, name);
                            if !keys.statics.insert(path.clone()) {
                                diagnostics.push(duplicate(&path, pkg, d.sig.span));
                            }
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
        set_file(&mut diagnostics[found..], file_idx);
    }
    // A free function and an extern cannot occupy the same module value slot.
    for (file_idx, file) in files.iter().enumerate() {
        let found = diagnostics.len();
        let pkg = file.package_id.as_deref();
        for item in &file.items {
            if let TopItemKind::ExternBlock(ex) = &item.kind {
                for sig in &ex.fns {
                    if keys.lowered.contains(&sig.name) {
                        diagnostics.push(duplicate(&sig.name, pkg, sig.span));
                    }
                }
            }
        }
        set_file(&mut diagnostics[found..], file_idx);
    }
}

/// Refuses a reference (a call, or a function passed as a value) that the shared resolver
/// finds ambiguous: a bare name several receiverless callables share and no top-level
/// function owns, or a path that names none, or several, of its name's candidates.
/// Lowering would refuse it and the verifier would give it no contract, so it is refused
/// here rather than checked against some definition. The binder identifies lexical references so local
/// parameters and variables can safely shadow an associated function.
fn ambiguous_references(files: &[SourceFile], diagnostics: &mut Vec<CheckDiagnostic>) {
    let names = callable_keys::CallableNames::index(files);
    for (file_idx, file) in files.iter().enumerate() {
        let found = diagnostics.len();
        let pkg = file.package_id.as_deref();
        let through_parameter = type_parameter_paths(file);
        crate::declaration_exprs::walk(file, |_| false, true, &mut |owner, target| {
            let reference = match &target.kind {
                // An identifier with `::` is a generic method call the checker rewrote.
                ExprKind::Ident(n)
                    if !n.contains("::")
                        && file
                            .unbound_values
                            .as_ref()
                            .is_none_or(|spans| spans.contains(&target.span.start)) =>
                {
                    n.clone()
                }
                ExprKind::Path(_) if through_parameter.contains(&target.span) => return,
                ExprKind::Path(p) => p.owner_key().into_owned(),
                _ => return,
            };
            let ambiguous = names.resolve(&reference) == callable_keys::Resolution::Ambiguous;
            if ambiguous || names.unknown_qualifier(&reference) {
                let place = pkg.map_or_else(String::new, |p| format!(" in package `{p}`"));
                diagnostics.push(CheckDiagnostic {
                    file: None,
                    code: "E0319",
                    severity: "error",
                    symbol: owner.to_owned(),
                    message: if !ambiguous
                        || reference
                            .rsplit_once("::")
                            .is_some_and(|(_, leaf)| names.is_free(leaf))
                    {
                        format!("unresolved qualified reference `{reference}`{place}")
                    } else {
                        format!(
                            "ambiguous reference to `{reference}`{place}: it names no single \
                             function (several receiverless functions or spec declarations \
                             share the name, or the path names none of them); name one by its \
                             own path, and rename any local of that name"
                        )
                    },
                    span: target.span,
                });
            }
        });
        set_file(&mut diagnostics[found..], file_idx);
    }
}

/// Paths such as `A::make`, where `A` is a type parameter of the enclosing function. The
/// checker resolves these through the bounds of `A`.
fn type_parameter_paths(file: &SourceFile) -> HashSet<Span> {
    let mut paths = HashSet::new();
    for f in trout_syntax::visit::functions(file) {
        let mut scan = |e: &Expr| {
            if let ExprKind::Path(p) = &e.kind
                && let [owner, _] = p.segments.as_slice()
                && (f.sig.generics.iter()).any(|g| !g.is_effect && g.name == owner.name)
            {
                paths.insert(e.span);
            }
        };
        for c in &f.sig.contracts {
            trout_syntax::visit::expr(&c.expr, &mut scan);
        }
        trout_syntax::visit::block(&f.body, &mut scan);
    }
    paths
}

/// `E0319` for `key`, defined (again) in package `pkg` (`None` outside any package).
fn duplicate(key: &str, pkg: Option<&str>, span: Span) -> CheckDiagnostic {
    let shown = match key.split_once("::") {
        Some((ty, m)) => format!("{}::{m}", display_pkg_symbol(ty, None)),
        None => display_pkg_symbol(key, None),
    };
    let place = pkg.map_or_else(String::new, |p| format!(" in package `{p}`"));
    CheckDiagnostic {
        file: None,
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
