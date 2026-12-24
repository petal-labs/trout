//! Refuse duplicate definitions (`E0319`): two top-level functions with one (resolved) name,
//! or two methods with one `(type, method)` pair across impl blocks, test code included.
//!
//! The verifier, the checker and lowering each index functions by name and methods by
//! `(type, method)`, keeping one definition per key. A duplicate would let callers be
//! proven against one definition's contract while the build runs the other's body. Test
//! code counts: a test member shadowing a method would otherwise lend its (unverified)
//! contract to callers of the real one.
//!
//! The check runs on the linked workspace, where dependency names are package-qualified,
//! so names only collide within one package.

use crate::checker::CheckDiagnostic;
use crate::pkg::display_pkg_symbol;
use std::collections::BTreeSet;
use trout_syntax::ast::*;

/// The type an impl block adds methods to, as the verifier's callee index keys it.
pub(crate) fn impl_type_name(imp: &ImplDecl) -> &str {
    match &imp.for_type {
        Some(TypeExpr {
            kind: TypeKind::Named { path, .. },
            ..
        }) => path.last_ident(),
        _ => imp.path.last_ident(),
    }
}

/// Reports every function or method defined more than once.
pub(crate) fn check(files: &[SourceFile], diagnostics: &mut Vec<CheckDiagnostic>) {
    let mut seen: BTreeSet<String> = BTreeSet::new();
    for file in files {
        for item in &file.items {
            match &item.kind {
                TopItemKind::Fn(d) => {
                    if !seen.insert(d.sig.name.clone()) {
                        diagnostics.push(duplicate(&d.sig.name, d.sig.span));
                    }
                }
                TopItemKind::Impl(imp) => {
                    let ty = impl_type_name(imp);
                    for m in &imp.members {
                        if let ImplMemberKind::Fn(d) = &m.kind {
                            let key = format!("{ty}::{}", d.sig.name);
                            if !seen.insert(key.clone()) {
                                diagnostics.push(duplicate(&key, d.sig.span));
                            }
                        }
                    }
                }
                _ => {}
            }
        }
    }
}

fn duplicate(key: &str, span: trout_syntax::span::Span) -> CheckDiagnostic {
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
