//! Visit named declarations' constants, contracts, invariants and optional executable bodies.
use trout_syntax::{ast::*, visit};

pub(super) fn walk(
    file: &SourceFile,
    skip: fn(&[Attr]) -> bool,
    bodies: bool,
    scan: &mut impl FnMut(&str, &Expr),
) {
    for item in &file.items {
        if skip(&item.attrs) {
            continue;
        }
        match &item.kind {
            TopItemKind::Fn(d) | TopItemKind::GhostFn(d) => fn_decl(d, &d.sig.name, bodies, scan),
            TopItemKind::Impl(imp) => {
                let path = imp.path.display_str();
                for m in &imp.members {
                    if skip(&m.attrs) {
                        continue;
                    }
                    match &m.kind {
                        ImplMemberKind::Fn(d) | ImplMemberKind::GhostFn(d) => {
                            fn_decl(d, &format!("{path}::{}", d.sig.name), bodies, scan)
                        }
                        ImplMemberKind::Const(c) => {
                            value(&c.value, &format!("{path}::{}", c.name), scan)
                        }
                        ImplMemberKind::Import(_) => {}
                    }
                }
            }
            TopItemKind::Const(c) => value(&c.value, &c.name, scan),
            TopItemKind::Struct(s) => struct_decl(s, scan),
            TopItemKind::Spec(sp) => {
                let path = sp.path.display_str();
                for m in &sp.members {
                    match &m.kind {
                        SpecMemberKind::FnSig(sig) => {
                            contracts(&sig.contracts, &format!("{path}::{}", sig.name), scan)
                        }
                        SpecMemberKind::GhostFn(d) => {
                            fn_decl(d, &format!("{path}::{}", d.sig.name), bodies, scan)
                        }
                        SpecMemberKind::Struct(s) => struct_decl(s, scan),
                        SpecMemberKind::Const(c) => {
                            value(&c.value, &format!("{path}::{}", c.name), scan)
                        }
                        _ => {}
                    }
                }
            }
            TopItemKind::ExternBlock(ex) => {
                for sig in &ex.fns {
                    contracts(&sig.contracts, &sig.name, scan);
                }
            }
            TopItemKind::Enum(_) | TopItemKind::TypeAlias(_) => {}
        }
    }
}

fn fn_decl(d: &FnDecl, owner: &str, bodies: bool, scan: &mut impl FnMut(&str, &Expr)) {
    contracts(&d.sig.contracts, owner, scan);
    if bodies {
        visit::block(&d.body, &mut |e| scan(owner, e));
    }
}

fn value(e: &Expr, owner: &str, scan: &mut impl FnMut(&str, &Expr)) {
    visit::expr(e, &mut |x| scan(owner, x));
}

fn struct_decl(s: &StructDecl, scan: &mut impl FnMut(&str, &Expr)) {
    contracts(&s.invariants, &s.name, scan);
}

fn contracts(cs: &[ContractClause], owner: &str, scan: &mut impl FnMut(&str, &Expr)) {
    for c in cs {
        visit::expr(&c.expr, &mut |e| scan(owner, e));
    }
}
