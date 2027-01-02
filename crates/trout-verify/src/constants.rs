//! Replaces named constants with their values before any obligation is built.
//!
//! Every later stage (verification conditions, counterexample search and concrete replay)
//! then sees the literal. Left as a name, a constant looks like an unconstrained input, and
//! a counterexample may give it a value it can never have.
use std::collections::BTreeMap;
use trout_syntax::ast::*;
use trout_syntax::visit::{VisitMut, walk_expr_mut};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Value {
    Int(i128),
    Bool(bool),
}

/// The name of an integer or Boolean type.
fn scalar(ty: &TypeExpr) -> Option<&str> {
    match &ty.kind {
        TypeKind::Named { path, args, .. } if args.is_empty() => {
            let name = path.last_ident();
            (name == "bool" || range(name).is_some()).then_some(name)
        }
        _ => None,
    }
}

fn range(ty: &str) -> Option<(i128, i128)> {
    Some(match ty {
        "i8" => (i8::MIN.into(), i8::MAX.into()),
        "i16" => (i16::MIN.into(), i16::MAX.into()),
        "i32" => (i32::MIN.into(), i32::MAX.into()),
        "i64" | "isize" => (i64::MIN.into(), i64::MAX.into()),
        "u8" => (0, u8::MAX.into()),
        "u16" => (0, u16::MAX.into()),
        "u32" => (0, u32::MAX.into()),
        "u64" | "usize" => (0, u64::MAX.into()),
        _ => return None,
    })
}

struct Constants<'a> {
    decls: BTreeMap<String, &'a ConstDecl>,
}

impl<'a> Constants<'a> {
    fn index(files: &'a [SourceFile]) -> Self {
        let mut decls = BTreeMap::new();
        for item in files.iter().flat_map(|f| &f.items) {
            match &item.kind {
                TopItemKind::Const(c) => {
                    decls.insert(c.name.clone(), c);
                }
                TopItemKind::Spec(spec) => {
                    let owner = spec.path.owner_key();
                    for m in &spec.members {
                        if let SpecMemberKind::Const(c) = &m.kind {
                            decls.insert(format!("{owner}::{}", c.name), c);
                        }
                    }
                }
                TopItemKind::Impl(imp) => {
                    for m in &imp.members {
                        if let ImplMemberKind::Const(c) = &m.kind {
                            let path = trout_check::callable_keys::static_call_path(imp, &c.name);
                            decls.insert(path, c);
                        }
                    }
                }
                _ => {}
            }
        }
        decls.retain(|_, c| scalar(&c.ty).is_some());
        Self { decls }
    }

    fn value(&self, name: &str, depth: usize) -> Option<Value> {
        let decl = self.decls.get(name)?;
        // A cycle never resolves.
        let depth = depth.checked_sub(1)?;
        let value = self.eval(&decl.value, depth)?;
        match (value, scalar(&decl.ty)?) {
            (Value::Bool(_), "bool") => Some(value),
            (Value::Int(n), ty) => {
                let (lo, hi) = range(ty)?;
                (lo..=hi).contains(&n).then_some(value)
            }
            _ => None,
        }
    }

    /// Evaluates the forms whose result does not depend on an operand's width. Anything else
    /// is left unresolved rather than guessed.
    fn eval(&self, e: &Expr, depth: usize) -> Option<Value> {
        let int = |e: &Expr| match self.eval(e, depth)? {
            Value::Int(n) => Some(n),
            Value::Bool(_) => None,
        };
        match &e.kind {
            ExprKind::IntLit(raw) => {
                let raw = raw.replace('_', "");
                let n = match raw.get(..2) {
                    Some("0x" | "0X") => i128::from_str_radix(&raw[2..], 16),
                    Some("0b" | "0B") => i128::from_str_radix(&raw[2..], 2),
                    Some("0o" | "0O") => i128::from_str_radix(&raw[2..], 8),
                    _ => raw.parse(),
                };
                n.ok().map(Value::Int)
            }
            ExprKind::BoolLit(b) => Some(Value::Bool(*b)),
            ExprKind::Grouped(x) => self.eval(x, depth),
            ExprKind::Ident(name) => self.value(name, depth),
            ExprKind::Path(path) => {
                if let [ty, limit] = path.segments.as_slice()
                    && let Some((lo, hi)) = range(&ty.name)
                {
                    return match limit.name.as_str() {
                        "MIN" => Some(Value::Int(lo)),
                        "MAX" => Some(Value::Int(hi)),
                        _ => None,
                    };
                }
                self.value(&path.owner_key(), depth)
            }
            ExprKind::Unary {
                op: UnaryOp::Neg,
                expr,
            } => Some(Value::Int(int(expr)?.checked_neg()?)),
            ExprKind::Binary { op, lhs, rhs } => {
                let (l, r) = (int(lhs)?, int(rhs)?);
                let n = match op {
                    BinOp::Add => l.checked_add(r),
                    BinOp::Sub => l.checked_sub(r),
                    BinOp::Mul => l.checked_mul(r),
                    BinOp::Div => l.checked_div(r),
                    _ => None,
                };
                // An intermediate result may not overflow any type a constant can have.
                n.filter(|n| (i128::from(i64::MIN)..=i128::from(u64::MAX)).contains(n))
                    .map(Value::Int)
            }
            _ => None,
        }
    }

    fn replacement(&self, name: &str, e: &Expr) -> Option<Expr> {
        let decl = self.decls.get(name)?;
        let make = |kind| Expr { kind, span: e.span };
        let literal = match self.value(name, self.decls.len() + 1) {
            Some(Value::Bool(b)) => make(ExprKind::BoolLit(b)),
            Some(Value::Int(n)) => {
                let digits = make(ExprKind::IntLit(n.unsigned_abs().to_string()));
                if n < 0 {
                    make(ExprKind::Unary {
                        op: UnaryOp::Neg,
                        expr: Box::new(digits),
                    })
                } else {
                    digits
                }
            }
            // No stage gives this path a meaning, so the result is `unknown`.
            None => {
                let segment = |name: &str, sep| PathSegment {
                    name: name.into(),
                    sep,
                };
                return Some(make(ExprKind::Path(Path {
                    segments: vec![
                        segment("const", PathSep::None),
                        segment(name, PathSep::ColonColon),
                    ],
                    span: e.span,
                })));
            }
        };
        // An unsuffixed literal is an i64. Keep any other declared width.
        let literal = match scalar(&decl.ty) {
            Some("i64" | "bool") | None => literal,
            Some(_) => make(ExprKind::Cast {
                expr: Box::new(literal),
                ty: decl.ty.clone(),
            }),
        };
        Some(make(ExprKind::Grouped(Box::new(literal))))
    }
}

/// Tracks local names, which hide constants.
struct Inline<'a> {
    constants: &'a Constants<'a>,
    locals: Vec<String>,
}

impl Inline<'_> {
    fn bind(&mut self, p: &Pattern) {
        match p {
            Pattern::Ident(n, _) | Pattern::MutIdent(n, _) => self.locals.push(n.clone()),
            Pattern::Tuple(ps, _) | Pattern::Variant { args: ps, .. } => {
                ps.iter().for_each(|p| self.bind(p));
            }
            _ => {}
        }
    }

    fn scoped(&mut self, f: impl FnOnce(&mut Self)) {
        let depth = self.locals.len();
        f(self);
        self.locals.truncate(depth);
    }

    fn function(&mut self, sig: &mut FnSig, body: Option<&mut Block>) {
        self.scoped(|this| {
            for p in &sig.params {
                if let Param::Named { name, .. } = p {
                    this.locals.push(name.clone());
                }
            }
            for c in &mut sig.contracts {
                this.expr(&mut c.expr);
            }
            if let Some(body) = body {
                this.block(body);
            }
        });
    }
}

impl VisitMut for Inline<'_> {
    fn expr(&mut self, e: &mut Expr) {
        let name = match &e.kind {
            ExprKind::Ident(n) if !self.locals.contains(n) => Some(n.clone()),
            ExprKind::Path(p) => Some(p.owner_key().into_owned()),
            _ => None,
        };
        if let Some(name) = name {
            if let Some(literal) = self.constants.replacement(&name, e) {
                *e = literal;
            }
            return;
        }
        match &mut e.kind {
            ExprKind::Match { scrutinee, arms } => {
                self.expr(scrutinee);
                for arm in arms {
                    self.scoped(|this| {
                        this.bind(&arm.pattern);
                        this.expr(&mut arm.body);
                    });
                }
            }
            ExprKind::Closure { params, body, .. } => self.scoped(|this| {
                this.locals.extend(params.iter().cloned());
                this.expr(body);
            }),
            ExprKind::For {
                var,
                iter,
                contracts,
                body,
            } => {
                self.expr(iter);
                self.scoped(|this| {
                    this.locals.push(var.clone());
                    contracts.iter_mut().for_each(|c| this.expr(&mut c.expr));
                    this.block(body);
                });
            }
            ExprKind::Quant {
                var, domain, body, ..
            } => {
                self.expr(domain);
                self.scoped(|this| {
                    this.locals.push(var.clone());
                    this.expr(body);
                });
            }
            _ => walk_expr_mut(e, self),
        }
    }

    fn block(&mut self, b: &mut Block) {
        self.scoped(|this| {
            for s in &mut b.stmts {
                match &mut s.kind {
                    StmtKind::Let { pattern, value, .. } => {
                        this.expr(value);
                        this.bind(pattern);
                    }
                    StmtKind::Pool { name, value } => {
                        this.expr(value);
                        this.locals.push(name.clone());
                    }
                    StmtKind::Assign { target, value, .. } => {
                        this.expr(target);
                        this.expr(value);
                    }
                    StmtKind::Expr(x) => this.expr(x),
                }
            }
            if let Some(tail) = &mut b.tail {
                this.expr(tail);
            }
        });
    }
}

/// The workspace with every integer and Boolean constant replaced by its value, or `None`
/// if it declares none.
pub(crate) fn inline(files: &[SourceFile]) -> Option<Vec<SourceFile>> {
    let constants = Constants::index(files);
    if constants.decls.is_empty() {
        return None;
    }
    let mut out = files.to_vec();
    let mut inline = Inline {
        constants: &constants,
        locals: Vec::new(),
    };
    for item in out.iter_mut().flat_map(|f| &mut f.items) {
        match &mut item.kind {
            TopItemKind::Fn(d) | TopItemKind::GhostFn(d) => {
                inline.function(&mut d.sig, Some(&mut d.body));
            }
            TopItemKind::Impl(imp) => {
                for m in &mut imp.members {
                    if let ImplMemberKind::Fn(d) | ImplMemberKind::GhostFn(d) = &mut m.kind {
                        inline.function(&mut d.sig, Some(&mut d.body));
                    }
                }
            }
            TopItemKind::Spec(spec) => {
                for m in &mut spec.members {
                    match &mut m.kind {
                        SpecMemberKind::FnSig(sig) => inline.function(sig, None),
                        SpecMemberKind::GhostFn(d) => {
                            inline.function(&mut d.sig, Some(&mut d.body));
                        }
                        _ => {}
                    }
                }
            }
            TopItemKind::ExternBlock(ex) => {
                ex.fns.iter_mut().for_each(|sig| inline.function(sig, None));
            }
            _ => {}
        }
    }
    Some(out)
}
