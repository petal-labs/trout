//! Refuse duplicate definitions (`E0319`): two callables that share a key in either of the
//! indexes that pick a definition by name, test code included.
//!
//! - Lowering (`trout-mir`) keys a top-level function, a `trusted extern` function and a
//!   receiverless impl function by its bare name, and a method with a receiver on a struct
//!   as `Type__name`.
//! - The verifier's callee index keys a top-level function by its name and every impl
//!   member as `Type::name`, receiver or not.
//!
//! Each keeps one definition per key, so a duplicate would let callers be proven against
//! one definition's contract while the build runs another's body. Test code counts: a test
//! member shadowing a method would otherwise lend its (unverified) contract to callers of
//! the real one.
//!
//! The check runs on the linked workspace, where dependency names are package-qualified,
//! so names only collide within one package.

use crate::checker::CheckDiagnostic;
use crate::pkg::display_pkg_symbol;
use std::collections::BTreeSet;
use trout_syntax::ast::*;
use trout_syntax::span::Span;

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

/// The struct an impl block's receiver methods are lowered on, as lowering decides it.
fn lowered_struct<'a>(imp: &'a ImplDecl, structs: &BTreeSet<&str>) -> Option<&'a str> {
    match &imp.for_type {
        Some(TypeExpr {
            kind: TypeKind::Named { path, .. },
            ..
        }) => Some(path.last_ident()),
        Some(_) => None,
        None => {
            let last = imp.path.last_ident();
            structs.contains(last).then_some(last)
        }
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

/// Reports every callable whose lowering key or verifier key is already taken.
pub(crate) fn check(files: &[SourceFile], diagnostics: &mut Vec<CheckDiagnostic>) {
    let structs = struct_names(files);
    let mut lowered: BTreeSet<String> = BTreeSet::new();
    let mut verified: BTreeSet<String> = BTreeSet::new();
    // A key is shown as written: `name` for a bare lowering key, `Type::name` otherwise.
    let mut add = |lower: (String, String), verify: Option<String>, span: Span| {
        let (lower_key, lower_shown) = lower;
        if !lowered.insert(lower_key) {
            diagnostics.push(duplicate(&lower_shown, span));
        } else if let Some(key) = verify
            && !verified.insert(key.clone())
        {
            diagnostics.push(duplicate(&key, span));
        }
    };
    for file in files {
        for item in &file.items {
            match &item.kind {
                TopItemKind::Fn(d) => {
                    let name = &d.sig.name;
                    add((name.clone(), name.clone()), Some(name.clone()), d.sig.span);
                }
                TopItemKind::ExternBlock(ex) => {
                    for sig in &ex.fns {
                        add((sig.name.clone(), sig.name.clone()), None, sig.span);
                    }
                }
                TopItemKind::Impl(imp) => {
                    let ty = impl_type_name(imp);
                    let lowered_on = lowered_struct(imp, &structs);
                    for m in &imp.members {
                        let ImplMemberKind::Fn(d) = &m.kind else {
                            continue;
                        };
                        let name = &d.sig.name;
                        let has_receiver = d
                            .sig
                            .params
                            .first()
                            .is_some_and(|p| matches!(p, Param::Receiver { .. }));
                        let member = format!("{ty}::{name}");
                        let lower = match lowered_on {
                            Some(s) if has_receiver => (format!("{s}__{name}"), member.clone()),
                            _ => (name.clone(), name.clone()),
                        };
                        add(lower, Some(member), d.sig.span);
                    }
                }
                _ => {}
            }
        }
    }
}

fn duplicate(key: &str, span: Span) -> CheckDiagnostic {
    let shown = match key.split_once("::") {
        Some((ty, m)) => format!("{}::{m}", display_pkg_symbol(ty, None)),
        None => display_pkg_symbol(key, None),
    };
    CheckDiagnostic {
        code: "E0319",
        severity: "error",
        symbol: key.to_string(),
        message: format!(
            "duplicate definition of `{shown}`: a function, or a method of one type, may be \
             defined only once (test code included)"
        ),
        span,
    }
}
