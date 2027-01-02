//! Walk executable expressions and contracts without changing names or source spans.
use crate::ast::*;

pub fn block(b: &Block, f: &mut impl FnMut(&Expr)) {
    for s in &b.stmts {
        match &s.kind {
            StmtKind::Let { value, .. } | StmtKind::Pool { value, .. } | StmtKind::Expr(value) => {
                expr(value, f)
            }
            StmtKind::Assign { target, value, .. } => {
                expr(target, f);
                expr(value, f);
            }
        }
    }
    if let Some(e) = &b.tail {
        expr(e, f);
    }
}
pub fn expr(e: &Expr, f: &mut impl FnMut(&Expr)) {
    f(e);
    match &e.kind {
        ExprKind::Grouped(x)
        | ExprKind::Unary { expr: x, .. }
        | ExprKind::Cast { expr: x, .. }
        | ExprKind::Try(x)
        | ExprKind::Old(x)
        | ExprKind::Await(x)
        | ExprKind::Return(Some(x))
        | ExprKind::Closure { body: x, .. }
        | ExprKind::Field { target: x, .. } => expr(x, f),
        ExprKind::Call { callee, args } => {
            expr(callee, f);
            for a in args {
                expr(&a.expr, f);
            }
        }
        ExprKind::Block(b) => block(b, f),
        ExprKind::If {
            cond,
            then_branch,
            else_branch,
        } => {
            expr(cond, f);
            block(then_branch, f);
            if let Some(e) = else_branch {
                expr(e, f);
            }
        }
        ExprKind::Match { scrutinee, arms } => {
            expr(scrutinee, f);
            for a in arms {
                expr(&a.body, f);
            }
        }
        ExprKind::Bracket { target, items } => {
            expr(target, f);
            for i in items {
                if let BracketItem::Expr(e) = i {
                    expr(e, f);
                }
            }
        }
        ExprKind::For {
            iter,
            contracts,
            body,
            ..
        }
        | ExprKind::While {
            cond: iter,
            contracts,
            body,
        } => {
            expr(iter, f);
            for c in contracts {
                expr(&c.expr, f);
            }
            block(body, f);
        }
        ExprKind::Quant {
            domain: lhs,
            body: rhs,
            ..
        }
        | ExprKind::Binary { lhs, rhs, .. } => {
            expr(lhs, f);
            expr(rhs, f);
        }
        ExprKind::AsyncScope {
            pool_expr, body, ..
        } => {
            expr(&pool_expr.expr, f);
            block(body, f);
        }
        ExprKind::StructLit { fields, .. } => {
            for field in fields {
                expr(&field.value, f);
            }
        }
        ExprKind::Tuple(es) | ExprKind::ArrayLit(es) => {
            for x in es {
                expr(x, f);
            }
        }
        _ => {}
    }
}
pub fn functions(file: &SourceFile) -> Vec<&FnDecl> {
    let mut out = Vec::new();
    for i in &file.items {
        match &i.kind {
            TopItemKind::Fn(d) | TopItemKind::GhostFn(d) => out.push(d),
            TopItemKind::Impl(d) => {
                for m in &d.members {
                    if let ImplMemberKind::Fn(f) | ImplMemberKind::GhostFn(f) = &m.kind {
                        out.push(f);
                    }
                }
            }
            TopItemKind::Spec(d) => {
                for m in &d.members {
                    if let SpecMemberKind::GhostFn(f) = &m.kind {
                        out.push(f);
                    }
                }
            }
            _ => {}
        }
    }
    out
}

/// Traverse expression children, handing nested lexical blocks back to the visitor.
pub trait VisitMut {
    fn expr(&mut self, expr: &mut Expr);
    fn block(&mut self, block: &mut Block);
}

pub fn walk_expr_mut(e: &mut Expr, v: &mut impl VisitMut) {
    match &mut e.kind {
        ExprKind::Grouped(x)
        | ExprKind::Unary { expr: x, .. }
        | ExprKind::Cast { expr: x, .. }
        | ExprKind::Try(x)
        | ExprKind::Old(x)
        | ExprKind::Await(x)
        | ExprKind::Return(Some(x))
        | ExprKind::Closure { body: x, .. }
        | ExprKind::Field { target: x, .. } => v.expr(x),
        ExprKind::Call { callee, args } => {
            v.expr(callee);
            for a in args {
                v.expr(&mut a.expr);
            }
        }
        ExprKind::Block(b) => v.block(b),
        ExprKind::If {
            cond,
            then_branch,
            else_branch,
        } => {
            v.expr(cond);
            v.block(then_branch);
            if let Some(e) = else_branch {
                v.expr(e);
            }
        }
        ExprKind::Match { scrutinee, arms } => {
            v.expr(scrutinee);
            for arm in arms {
                v.expr(&mut arm.body);
            }
        }
        ExprKind::Bracket { target, items } => {
            v.expr(target);
            for item in items {
                if let BracketItem::Expr(e) = item {
                    v.expr(e);
                }
            }
        }
        ExprKind::For {
            iter,
            contracts,
            body,
            ..
        }
        | ExprKind::While {
            cond: iter,
            contracts,
            body,
        } => {
            v.expr(iter);
            for c in contracts {
                v.expr(&mut c.expr);
            }
            v.block(body);
        }
        ExprKind::Quant {
            domain: lhs,
            body: rhs,
            ..
        }
        | ExprKind::Binary { lhs, rhs, .. } => {
            v.expr(lhs);
            v.expr(rhs);
        }
        ExprKind::AsyncScope {
            pool_expr, body, ..
        } => {
            v.expr(&mut pool_expr.expr);
            v.block(body);
        }
        ExprKind::StructLit { fields, .. } => {
            for field in fields {
                v.expr(&mut field.value);
            }
        }
        ExprKind::Tuple(items) | ExprKind::ArrayLit(items) => {
            for item in items {
                v.expr(item);
            }
        }
        _ => {}
    }
}

/// Visits `b` and every block nested in it, including those in closures.
pub fn blocks(b: &Block, f: &mut impl FnMut(&Block)) {
    f(b);
    block(b, &mut |e| match &e.kind {
        ExprKind::Block(b)
        | ExprKind::If { then_branch: b, .. }
        | ExprKind::For { body: b, .. }
        | ExprKind::While { body: b, .. }
        | ExprKind::AsyncScope { body: b, .. } => f(b),
        _ => {}
    });
}
