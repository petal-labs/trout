//! A mapped Bytes value is a read-only loan for the duration of one callback.
//! The ordinary Bytes type permits aliases and mutation, so it must never enter
//! a general first-class function. Check after standard-module name resolution.
use crate::checker::CheckDiagnostic;
use std::collections::BTreeSet;
use trout_syntax::{ast::*, visit};

const WITH_MAPPED_BYTES: &str = "std__fs__with_mapped_bytes";

fn is_reader_function(e: &Expr) -> bool {
    match &e.kind {
        ExprKind::Ident(name) => name == WITH_MAPPED_BYTES,
        ExprKind::Path(path) => path.display_str() == WITH_MAPPED_BYTES,
        _ => false,
    }
}

fn scalar_type(ty: &TypeExpr) -> bool {
    matches!(&ty.kind, TypeKind::Named {path,args,member:None,region:None} if args.is_empty() && matches!(path.display_str().as_str(),
        "i8" | "u8" | "i16" | "u16" | "i32" | "u32" | "i64" | "u64" | "bool" | "f64"))
}

struct Reader<'a> {
    param: &'a str,
}

impl Reader<'_> {
    fn bind(&self, pat: &Pattern, locals: &mut BTreeSet<String>) -> bool {
        match pat {
            Pattern::Ident(name, _) | Pattern::MutIdent(name, _) => {
                if name == self.param {
                    return false;
                }
                locals.insert(name.clone());
                true
            }
            Pattern::Wildcard(_) | Pattern::IntLit(..) | Pattern::BoolLit(..) => true,
            Pattern::Variant { path, args, .. }
                if matches!(path.display_str().as_str(), "Some" | "None") =>
            {
                args.iter().all(|p| self.bind(p, locals))
            }
            _ => false,
        }
    }

    fn is_bytes(&self, e: &Expr) -> bool {
        match &e.kind {
            ExprKind::Ident(n) => n == self.param,
            ExprKind::Grouped(inner) => self.is_bytes(inner),
            _ => false,
        }
    }

    // Every accepted expression derives solely from scalars, copied octets and
    // the view length. All names other than the parameter must be bound here.
    fn value(&self, e: &Expr, locals: &BTreeSet<String>) -> bool {
        match &e.kind {
            ExprKind::IntLit(_) | ExprKind::BoolLit(_) | ExprKind::FloatLit(_) => true,
            ExprKind::Ident(n) => locals.contains(n),
            ExprKind::Field { target, name } => name == "len" && self.is_bytes(target),
            ExprKind::Grouped(x) | ExprKind::Unary { expr: x, .. } => self.value(x, locals),
            ExprKind::Cast { expr, ty } => scalar_type(ty) && self.value(expr, locals),
            ExprKind::Binary { lhs, rhs, .. } => self.value(lhs, locals) && self.value(rhs, locals),
            ExprKind::Call { callee, args } => {
                matches!((&callee.kind,args.as_slice()), (ExprKind::Path(path),[bytes,index])
                if matches!(path.display_str().as_str(),"core::octet"|"core::get")
                    && bytes.mode==ParamMode::In && index.mode==ParamMode::In
                    && self.is_bytes(&bytes.expr) && self.value(&index.expr,locals))
            }
            ExprKind::Block(block) => self.block(block, locals),
            ExprKind::If {
                cond,
                then_branch,
                else_branch,
            } => {
                self.value(cond, locals)
                    && self.block(then_branch, locals)
                    && else_branch.as_ref().is_none_or(|e| self.value(e, locals))
            }
            ExprKind::Match { scrutinee, arms } => {
                self.value(scrutinee, locals)
                    && arms.iter().all(|a| {
                        let mut branch = locals.clone();
                        self.bind(&a.pattern, &mut branch) && self.value(&a.body, &branch)
                    })
            }
            ExprKind::For {
                var,
                iter,
                contracts,
                body,
            } if var != self.param && contracts.is_empty() => {
                let mut loop_locals = locals.clone();
                loop_locals.insert(var.clone());
                self.value(iter, locals) && self.block(body, &loop_locals)
            }
            ExprKind::While {
                cond,
                contracts,
                body,
            } => contracts.is_empty() && self.value(cond, locals) && self.block(body, locals),
            _ => false,
        }
    }

    fn block(&self, b: &Block, outer: &BTreeSet<String>) -> bool {
        let mut locals = outer.clone();
        for s in &b.stmts {
            let valid = match &s.kind {
                StmtKind::Let {
                    pattern, ty, value, ..
                } => {
                    ty.as_ref().is_none_or(scalar_type)
                        && self.value(value, &locals)
                        && self.bind(pattern, &mut locals)
                }
                StmtKind::Assign { target, value, .. } => {
                    matches!(&target.kind, ExprKind::Ident(n) if locals.contains(n))
                        && self.value(value, &locals)
                }
                StmtKind::Expr(e) => self.value(e, &locals),
                _ => false,
            };
            if !valid {
                return false;
            }
        }
        b.tail.as_ref().is_none_or(|e| self.value(e, &locals))
    }
}

fn callback(args: &[CallArg]) -> bool {
    let [map, reader] = args else {
        return false;
    };
    if map.mode != ParamMode::In || reader.mode != ParamMode::In {
        return false;
    }
    let ExprKind::Closure { params, body, .. } = &reader.expr.kind else {
        return false;
    };
    let [param] = params.as_slice() else {
        return false;
    };
    Reader { param }.value(body, &BTreeSet::new())
}

struct Placement<'a> {
    bundled_fs: bool,
    symbol: &'a str,
    // visit::expr visits a Call's callee immediately after the call itself.
    next_is_direct_callee: bool,
    diagnostics: &'a mut Vec<CheckDiagnostic>,
}

impl<'a> Placement<'a> {
    fn new(symbol: &'a str, bundled_fs: bool, diagnostics: &'a mut Vec<CheckDiagnostic>) -> Self {
        Self {
            symbol,
            bundled_fs,
            diagnostics,
            next_is_direct_callee: false,
        }
    }

    fn node(&mut self, e: &Expr) {
        let direct = std::mem::take(&mut self.next_is_direct_callee);
        let message = match &e.kind {
            ExprKind::Path(p)
                if !self.bundled_fs && p.display_str().starts_with("core::fs_mmap_") =>
            {
                "mapping intrinsics are private to std::fs"
            }
            ExprKind::Call { callee, args } if is_reader_function(callee) => {
                self.next_is_direct_callee = true;
                if callback(args) {
                    return;
                }
                "with_mapped_bytes requires an immediate capture-free callback reading only byte values or length"
            }
            _ if !direct && is_reader_function(e) => "with_mapped_bytes must be called directly",
            _ => return,
        };
        self.diagnostics.push(CheckDiagnostic {
            file: None,
            code: "E0320",
            severity: "error",
            symbol: self.symbol.into(),
            span: e.span,
            message: message.into(),
        });
    }

    fn contracts(&mut self, cs: &[ContractClause]) {
        for c in cs {
            visit::expr(&c.expr, &mut |e| self.node(e));
        }
    }
}

pub(super) fn check(file: &SourceFile, diagnostics: &mut Vec<CheckDiagnostic>) {
    let bundled_fs = file.bundled_std && file.std_module.as_deref() == Some("std::fs");
    for f in visit::functions(file) {
        let mut placement = Placement::new(&f.sig.name, bundled_fs, diagnostics);
        placement.contracts(&f.sig.contracts);
        visit::block(&f.body, &mut |e| placement.node(e));
    }
    let constant = |c: &ConstDecl, out: &mut Vec<CheckDiagnostic>| {
        let mut placement = Placement::new(&c.name, bundled_fs, out);
        visit::expr(&c.value, &mut |e| placement.node(e));
    };
    // Constants can hold function references and can be expanded into another
    // function later. Other expression-bearing declarations also precede MIR.
    for i in &file.items {
        match &i.kind {
            TopItemKind::Const(c) => constant(c, diagnostics),
            TopItemKind::Struct(d) => {
                Placement::new(&d.name, bundled_fs, diagnostics).contracts(&d.invariants)
            }
            TopItemKind::Impl(d) => {
                for m in &d.members {
                    if let ImplMemberKind::Const(c) = &m.kind {
                        constant(c, diagnostics);
                    }
                }
            }
            TopItemKind::Spec(d) => {
                for m in &d.members {
                    match &m.kind {
                        SpecMemberKind::Const(c) => constant(c, diagnostics),
                        SpecMemberKind::FnSig(sig) => {
                            Placement::new(&sig.name, bundled_fs, diagnostics)
                                .contracts(&sig.contracts)
                        }
                        SpecMemberKind::Struct(d) => {
                            Placement::new(&d.name, bundled_fs, diagnostics)
                                .contracts(&d.invariants)
                        }
                        _ => {}
                    }
                }
            }
            TopItemKind::ExternBlock(d) => {
                for sig in &d.fns {
                    Placement::new(&sig.name, bundled_fs, diagnostics).contracts(&sig.contracts);
                }
            }
            _ => {}
        }
    }
}
