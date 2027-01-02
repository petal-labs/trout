//! A method that takes `self`, not `mut self`, works on a copy. A change to that copy would be
//! lost without a word, so it is an error (`E0328`).
use crate::checker::{CheckDiagnostic, ResolvedCalls, set_file};
use std::collections::BTreeMap;
use trout_syntax::{SourceFile, Span, ast::*, visit};

/// A field of `self`, reached without going through an index: storage in the copy itself.
fn own_field(e: &Expr) -> Option<String> {
    match &e.kind {
        ExprKind::SelfRef => Some("self".into()),
        ExprKind::Grouped(inner) => own_field(inner),
        ExprKind::Field { target, name } => Some(format!("{}.{name}", own_field(target)?)),
        _ => None,
    }
}

fn receiver(sig: &FnSig) -> Option<(ParamMode, Span)> {
    match sig.params.first() {
        Some(Param::Receiver { mode, span }) => Some((*mode, *span)),
        _ => None,
    }
}

pub(crate) fn check(
    files: &[SourceFile],
    calls: &ResolvedCalls,
    diagnostics: &mut Vec<CheckDiagnostic>,
) {
    let mut specs = BTreeMap::new();
    for item in files.iter().flat_map(|f| &f.items) {
        if let TopItemKind::Spec(s) = &item.kind {
            for m in &s.members {
                if let SpecMemberKind::FnSig(sig) = &m.kind {
                    specs.insert((s.path.display_str(), sig.name.as_str()), sig);
                }
            }
        }
    }
    for (file, source) in files.iter().enumerate() {
        let before = diagnostics.len();
        for item in &source.items {
            let TopItemKind::Impl(imp) = &item.kind else {
                continue;
            };
            for m in &imp.members {
                let ImplMemberKind::Fn(f) = &m.kind else {
                    continue;
                };
                let Some((mode, span)) = receiver(&f.sig) else {
                    continue;
                };
                let symbol = crate::callable_keys::member_symbol(imp, &f.sig.name);
                let mut report = |span, message| {
                    diagnostics.push(CheckDiagnostic {
                        code: "E0328",
                        severity: "error",
                        symbol: symbol.clone(),
                        message,
                        file: None,
                        span,
                    });
                };
                if mode == ParamMode::Mut
                    && let Some(sig) = specs.get(&(imp.path.display_str(), f.sig.name.as_str()))
                    && receiver(sig).is_some_and(|(m, _)| m == ParamMode::In)
                {
                    report(
                        span,
                        format!(
                            "`{}` takes `self` in `{}`, so an implementation can't take `mut self`; a caller wouldn't see the changes",
                            f.sig.name,
                            crate::checker::source_name(&imp.path.display_str())
                        ),
                    );
                }
                if mode == ParamMode::In {
                    changes(&f.body, file, calls, &mut report);
                }
            }
        }
        set_file(&mut diagnostics[before..], file);
    }
}

fn changes(
    body: &Block,
    file: usize,
    calls: &ResolvedCalls,
    report: &mut impl FnMut(Span, String),
) {
    let mut assignments = |b: &Block| {
        for st in &b.stmts {
            if let StmtKind::Assign { target, .. } = &st.kind
                && let Some(place) = own_field(target)
            {
                report(
                    target.span,
                    format!(
                        "can't change `{place}`: this method takes `self`, not `mut self`, so the change would be lost"
                    ),
                );
            }
        }
    };
    assignments(body);
    visit::block(body, &mut |e| match &e.kind {
        ExprKind::Block(b)
        | ExprKind::If { then_branch: b, .. }
        | ExprKind::For { body: b, .. }
        | ExprKind::While { body: b, .. }
        | ExprKind::AsyncScope { body: b, .. } => assignments(b),
        _ => {}
    });
    visit::block(body, &mut |e| {
        if let ExprKind::Call { callee, .. } = &e.kind
            && let Some(method) = calls.get(&(file, e.span)).and_then(|c| c.method.as_ref())
            && receiver(&method.signature).is_some_and(|(m, _)| m == ParamMode::Mut)
            && let ExprKind::Field { target, name } = &callee_target(callee).kind
            && let Some(place) = own_field(target)
        {
            report(
                e.span,
                format!(
                    "`{name}` can't change `{place}`: this method takes `self`, not `mut self`, so the change would be lost"
                ),
            );
        }
    });
}

fn callee_target(callee: &Expr) -> &Expr {
    match &callee.kind {
        ExprKind::Grouped(inner) | ExprKind::Bracket { target: inner, .. } => callee_target(inner),
        _ => callee,
    }
}
