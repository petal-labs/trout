//! Function types are for parameters only (`E0327`): a call through one is compiled for the
//! function it gets, so there is no runtime value to store.
use crate::checker::{CheckDiagnostic, set_file};
use trout_syntax::{Span, ast::*, visit};

pub const STORED_FUNCTION: &str = "a function can be passed as an argument but not stored; store a `Box[dyn Spec]` whose method does the work instead";

/// The function type in `ty` that would be stored, if any.
fn stored(ty: &TypeExpr) -> Option<Span> {
    match &ty.kind {
        TypeKind::Fn { .. } => Some(ty.span),
        TypeKind::Tuple(items) => items.iter().find_map(stored),
        TypeKind::Array { elem, .. } => stored(elem),
        TypeKind::Named { args, .. } => args.iter().find_map(|a| match a {
            TypeArg::Type(t) => stored(t),
            TypeArg::Effect(_) => None,
        }),
        TypeKind::Dyn(_) => None,
    }
}

/// A function type that is the whole type of a parameter or closure is fine.
fn inside(ty: &TypeExpr) -> Option<Span> {
    match &ty.kind {
        TypeKind::Fn { params, ret, .. } => params.iter().chain(ret.as_deref()).find_map(stored),
        _ => stored(ty),
    }
}

fn signature(sig: &FnSig) -> Option<Span> {
    let params = sig.params.iter().find_map(|p| match p {
        Param::Named {
            ty: ParamType::Type(t),
            ..
        } => inside(t),
        _ => None,
    });
    params.or_else(|| sig.ret_type.as_ref().and_then(stored))
}

fn annotations(block: &Block) -> Option<Span> {
    let mut found = None;
    let mut statements = |b: &Block| {
        for st in &b.stmts {
            if let StmtKind::Let { ty: Some(t), .. } = &st.kind {
                found = found.or_else(|| inside(t));
            }
        }
    };
    statements(block);
    visit::block(block, &mut |e| match &e.kind {
        ExprKind::Block(b) | ExprKind::AsyncScope { body: b, .. } => statements(b),
        ExprKind::If { then_branch: b, .. }
        | ExprKind::For { body: b, .. }
        | ExprKind::While { body: b, .. } => statements(b),
        _ => {}
    });
    found
}

pub(crate) fn check(files: &[SourceFile], diagnostics: &mut Vec<CheckDiagnostic>) {
    for (file_idx, file) in files.iter().enumerate() {
        let found = diagnostics.len();
        let mut report = |symbol: &str, span: Option<Span>| {
            if let Some(span) = span {
                diagnostics.push(CheckDiagnostic {
                    file: None,
                    code: "E0327",
                    severity: "error",
                    symbol: symbol.into(),
                    message: STORED_FUNCTION.into(),
                    span,
                });
            }
        };
        for item in &file.items {
            match &item.kind {
                TopItemKind::Struct(s) => {
                    report(&s.name, s.fields.iter().find_map(|f| stored(&f.ty)))
                }
                TopItemKind::Enum(e) => {
                    let mut payloads = e.variants.iter().flat_map(|v| &v.fields);
                    report(&e.name, payloads.find_map(stored));
                }
                TopItemKind::TypeAlias(a) => report(&a.name, a.target.as_ref().and_then(stored)),
                TopItemKind::Const(c) => report(&c.name, stored(&c.ty)),
                TopItemKind::Spec(s) => {
                    for m in &s.members {
                        if let SpecMemberKind::FnSig(sig) = &m.kind {
                            report(&sig.name, signature(sig));
                        }
                    }
                }
                _ => {}
            }
        }
        for f in visit::functions(file) {
            report(
                &f.sig.name,
                signature(&f.sig).or_else(|| annotations(&f.body)),
            );
        }
        set_file(&mut diagnostics[found..], file_idx);
    }
}
