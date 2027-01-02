//! Ownership and anti-aliasing enforcement for zero-copy `Bytes::into_str` / `Writer::into_str`.
//!
//! Freezing a mutable `Bytes` buffer into an immutable UTF-8 `Str` is sound only when
//! no other mutable alias to that buffer can exist and the moved binding is never used
//! again after freezing.
use crate::checker::{CallableSigs, CheckDiagnostic, ResolvedCalls};
use std::collections::{BTreeMap, BTreeSet};
use trout_syntax::{ast::*, span::Span};

#[derive(Clone, Copy, PartialEq, Eq)]
enum BufState {
    Unique,
    Aliased,
    Frozen,
}

type BufStates = BTreeMap<String, BufState>;

fn expr_var_name(expr: &Expr) -> Option<&str> {
    match &expr.kind {
        ExprKind::Ident(n) => Some(n.as_str()),
        ExprKind::SelfRef => Some("self"),
        _ => None,
    }
}

fn collect_pattern_names(pat: &Pattern, out: &mut BTreeSet<String>) {
    match pat {
        Pattern::Ident(n, _) | Pattern::MutIdent(n, _) => {
            out.insert(n.clone());
        }
        Pattern::Tuple(ps, _) | Pattern::Variant { args: ps, .. } => {
            for p in ps {
                collect_pattern_names(p, out);
            }
        }
        _ => {}
    }
}

pub(crate) fn is_buffer_name(name: &str) -> bool {
    matches!(
        name,
        "Bytes" | "Writer" | "std__fmt__Writer" | "std__json__JsonWriter"
    )
}

pub(crate) fn is_bytes_or_writer_type(t: &TypeExpr) -> bool {
    match &t.kind {
        TypeKind::Named { path, args, .. } => {
            is_buffer_name(path.last_ident())
                || args
                    .iter()
                    .any(|a| matches!(a, TypeArg::Type(inner) if is_bytes_or_writer_type(inner)))
        }
        TypeKind::Tuple(es) => es.iter().any(is_bytes_or_writer_type),
        _ => false,
    }
}

fn is_bytes_or_writer_direct(t: &TypeExpr) -> bool {
    matches!(
        &t.kind,
        TypeKind::Named { path, .. }
            if is_buffer_name(path.last_ident())
    )
}

fn join_state(a: BufState, b: BufState) -> BufState {
    match (a, b) {
        (BufState::Frozen, _) | (_, BufState::Frozen) => BufState::Frozen,
        (BufState::Aliased, _) | (_, BufState::Aliased) => BufState::Aliased,
        (BufState::Unique, BufState::Unique) => BufState::Unique,
    }
}

fn join_states(base: &mut BufStates, branch: &BufStates) {
    for (k, v) in base.iter_mut() {
        if let Some(&bv) = branch.get(k) {
            *v = join_state(*v, bv);
        }
    }
}

fn bind_buf(pat: &Pattern, state: Option<BufState>, env: &mut BufStates) {
    match pat {
        Pattern::Ident(n, _) | Pattern::MutIdent(n, _) => {
            if let Some(st) = state {
                env.insert(n.clone(), st);
            } else {
                env.remove(n);
            }
        }
        Pattern::Tuple(ps, _) | Pattern::Variant { args: ps, .. } => {
            for p in ps {
                bind_buf(p, state, env);
            }
        }
        _ => {}
    }
}

struct FreezeCheck<'a> {
    sigs: &'a CallableSigs,
    file_idx: usize,
    resolved_calls: &'a ResolvedCalls,
    symbol: &'a str,
    out: &'a mut Vec<CheckDiagnostic>,
}

pub(crate) fn check(
    d: &FnDecl,
    sigs: &CallableSigs,
    file_idx: usize,
    resolved_calls: &ResolvedCalls,
    out: &mut Vec<CheckDiagnostic>,
) {
    let mut env = BufStates::new();
    for p in &d.sig.params {
        match p {
            Param::Receiver { mode, .. } => {
                // `move self` on `Writer::into_str` owns its private buffer exclusively.
                env.insert(
                    "self".into(),
                    if *mode == ParamMode::Move {
                        BufState::Unique
                    } else {
                        BufState::Aliased
                    },
                );
            }
            Param::Named {
                name,
                mode,
                ty: ParamType::Type(t),
                ..
            } if is_bytes_or_writer_direct(t) => {
                env.insert(
                    name.clone(),
                    if *mode == ParamMode::Move {
                        BufState::Unique
                    } else {
                        BufState::Aliased
                    },
                );
            }
            _ => {}
        }
    }
    FreezeCheck {
        sigs,
        file_idx,
        resolved_calls,
        symbol: &d.sig.name,
        out,
    }
    .block(&d.body, &mut env);
}

fn callee_path_str(expr: &Expr) -> Option<String> {
    let base = match &expr.kind {
        ExprKind::Bracket { target, .. } => target.as_ref(),
        _ => expr,
    };
    match &base.kind {
        ExprKind::Path(p) => Some(p.display_str()),
        ExprKind::Ident(n) => Some(n.clone()),
        _ => None,
    }
}

fn is_fresh_buffer_producer(callee: &Expr) -> bool {
    let Some(name) = callee_path_str(callee) else {
        return false;
    };
    matches!(
        name.as_str(),
        "Bytes::try_alloc"
            | "Bytes::from_str"
            | "fmt::writer"
            | "std::fmt::writer"
            | "std__fmt__writer"
            | "std__json__writer"
            | "std__json__writer_pretty"
            | "writer"
    )
}

fn is_bytes_into_str(callee: &Expr) -> bool {
    let Some(name) = callee_path_str(callee) else {
        return false;
    };
    matches!(name.as_str(), "Bytes::into_str" | "Bytes::into_str_prefix")
}

fn is_writer_into_str_free(callee: &Expr) -> bool {
    let Some(name) = callee_path_str(callee) else {
        return false;
    };
    matches!(
        name.as_str(),
        "fmt::into_str" | "std::fmt::into_str" | "std__fmt__into_str" | "into_str"
    )
}

fn is_aliasing_builtin(callee: &Expr) -> bool {
    let base = match &callee.kind {
        ExprKind::Bracket { target, .. } => target.as_ref(),
        _ => callee,
    };
    match &base.kind {
        ExprKind::Path(p) => matches!(
            p.display_str().as_str(),
            "core::view" | "fmt::finish_view" | "std::fmt::finish_view" | "std__fmt__finish_view"
        ),
        ExprKind::Ident(n) => matches!(n.as_str(), "finish_view"),
        ExprKind::Field { name, .. } => matches!(name.as_str(), "finish_view"),
        _ => false,
    }
}

impl FreezeCheck<'_> {
    fn fail(&mut self, span: Span, msg: &str) {
        self.out.push(CheckDiagnostic {
            file: None,
            code: "E0320",
            severity: "error",
            symbol: self.symbol.into(),
            message: msg.into(),
            span,
        });
    }

    fn freeze_ident(&mut self, name: &str, span: Span, env: &mut BufStates, kind: &str) {
        match env.get(name).copied() {
            Some(BufState::Frozen) => {
                self.fail(
                    span,
                    &format!("use after move of a frozen {kind}: `{name}`"),
                );
            }
            Some(BufState::Unique) => {
                env.insert(name.to_owned(), BufState::Frozen);
            }
            Some(BufState::Aliased) | None => {
                self.fail(
                    span,
                    &format!("cannot freeze aliased or borrowed {kind} with into_str: `{name}`"),
                );
            }
        }
    }

    fn mark_aliased_if_ident(&mut self, expr: &Expr, env: &mut BufStates) {
        if let Some(n) = expr_var_name(expr) {
            if let Some(st) = env.get_mut(n) {
                if *st == BufState::Frozen {
                    self.fail(
                        expr.span,
                        &format!("use after move of a frozen Bytes buffer: `{n}`"),
                    );
                } else {
                    *st = BufState::Aliased;
                }
            }
            return;
        }
        match &expr.kind {
            ExprKind::Grouped(inner) | ExprKind::Field { target: inner, .. } => {
                self.mark_aliased_if_ident(inner, env);
            }
            _ => {}
        }
    }

    fn check_not_frozen(&mut self, name: &str, span: Span, env: &BufStates) {
        if env.get(name) == Some(&BufState::Frozen) {
            self.fail(
                span,
                &format!("use after move of a frozen Bytes buffer: `{name}`"),
            );
        }
    }

    /// Evaluates `expr` as the final escaping value of a scope that owns `locals`.
    /// Returning a scope-local `Unique` variable transfers ownership without aliasing
    /// because the local dies immediately when the scope exits.
    fn eval_scope_result(
        &mut self,
        expr: &Expr,
        env: &mut BufStates,
        locals: &BTreeSet<String>,
        escapes: bool,
    ) -> Option<BufState> {
        if escapes
            && let Some(n) = expr_var_name(expr)
            && locals.contains(n)
        {
            self.check_not_frozen(n, expr.span, env);
            return env.get(n).copied();
        }
        self.expr(expr, env, escapes)
    }

    fn block(&mut self, b: &Block, env: &mut BufStates) -> Option<BufState> {
        let mut inner = env.clone();
        let mut locals = BTreeSet::new();
        for s in &b.stmts {
            match &s.kind {
                StmtKind::Let {
                    pattern, ty, value, ..
                } => {
                    let produces = self.expr(value, &mut inner, true);
                    let bound_state = match produces {
                        Some(st) => Some(st),
                        None if ty.as_ref().is_some_and(is_bytes_or_writer_direct) => {
                            Some(BufState::Aliased)
                        }
                        None => None,
                    };
                    collect_pattern_names(pattern, &mut locals);
                    bind_buf(pattern, bound_state, &mut inner);
                }
                StmtKind::Assign { target, value, .. } => {
                    // Indexing `b[i] = x` mutates in place without aliasing `b`;
                    // direct reassignment `b = expr` checks `value` and rebinds `b`.
                    if let ExprKind::Ident(n) = &target.kind {
                        let st = self.expr(value, &mut inner, true);
                        if let Some(st) = st {
                            inner.insert(n.clone(), st);
                        } else if inner.contains_key(n) {
                            inner.insert(n.clone(), BufState::Aliased);
                        }
                    } else {
                        self.expr(target, &mut inner, false);
                        self.expr(value, &mut inner, true);
                    }
                }
                StmtKind::Pool { value, .. } | StmtKind::Expr(value) => {
                    self.expr(value, &mut inner, false);
                }
            }
        }
        let res = b
            .tail
            .as_ref()
            .and_then(|e| self.eval_scope_result(e, &mut inner, &locals, true));
        // Only propagate state changes back to outer bindings not shadowed in this block.
        for (k, v) in env.iter_mut() {
            if !locals.contains(k)
                && let Some(&bv) = inner.get(k)
            {
                *v = join_state(*v, bv);
            }
        }
        res
    }

    /// Walks an expression and returns `Some(BufState)` if the expression evaluates to a
    /// `Bytes`/`Writer` (or `Option`/`Result` wrapping one) whose uniqueness is known.
    /// `escapes` is true when the value is bound, returned, or stored in an aggregate.
    fn expr(&mut self, e: &Expr, env: &mut BufStates, escapes: bool) -> Option<BufState> {
        match &e.kind {
            ExprKind::Ident(n) => {
                self.check_not_frozen(n, e.span, env);
                if escapes && let Some(st) = env.get_mut(n) {
                    if *st == BufState::Unique {
                        *st = BufState::Aliased;
                    }
                    return Some(BufState::Aliased);
                }
                None
            }
            ExprKind::SelfRef => {
                self.check_not_frozen("self", e.span, env);
                if escapes && let Some(st) = env.get_mut("self") {
                    if *st == BufState::Unique {
                        *st = BufState::Aliased;
                    }
                    return Some(BufState::Aliased);
                }
                None
            }
            ExprKind::Field { target, name } => {
                if let Some(n) = expr_var_name(target) {
                    self.check_not_frozen(n, target.span, env);
                    // Reading `self.buffer` or `w.buffer` on a `move` `Writer` transfers ownership
                    // to a fresh local inside `Writer::into_str` / `fmt::into_str`, marking the
                    // writer aliased so its buffer can only be extracted once.
                    if name == "buffer" && env.get(n) == Some(&BufState::Unique) && escapes {
                        env.insert(n.to_owned(), BufState::Aliased);
                        return Some(BufState::Unique);
                    }
                }
                self.expr(target, env, false);
                None
            }
            ExprKind::Call { callee, args } => {
                if is_bytes_into_str(callee) {
                    if let Some(first) = args.first() {
                        if first.mode != ParamMode::Move {
                            self.fail(
                                first.span,
                                "Bytes::into_str requires moving its Bytes buffer with `move`",
                            );
                        }
                        if let Some(n) = expr_var_name(&first.expr) {
                            self.freeze_ident(n, first.span, env, "Bytes buffer");
                        } else {
                            self.fail(
                                first.span,
                                "Bytes::into_str requires a local Bytes variable",
                            );
                            self.expr(&first.expr, env, false);
                        }
                    }
                    for rest in args.iter().skip(1) {
                        self.expr(&rest.expr, env, false);
                    }
                    return None;
                }
                if is_writer_into_str_free(callee) {
                    if let Some(first) = args.first() {
                        if first.mode != ParamMode::Move {
                            self.fail(
                                first.span,
                                "fmt::into_str requires moving its Writer with `move`",
                            );
                        }
                        if let Some(n) = expr_var_name(&first.expr) {
                            self.freeze_ident(n, first.span, env, "Writer");
                        } else {
                            self.expr(&first.expr, env, false);
                        }
                    }
                    return None;
                }
                let base = match &callee.kind {
                    ExprKind::Bracket { target, .. } => target.as_ref(),
                    _ => callee,
                };
                if let ExprKind::Field { target, name } = &base.kind
                    && name == "into_str"
                {
                    if let Some(n) = expr_var_name(target) {
                        self.freeze_ident(n, target.span, env, "Writer");
                    } else {
                        self.expr(target, env, false);
                    }
                    for a in args {
                        self.expr(&a.expr, env, false);
                    }
                    return None;
                }

                let returns_buf = is_aliasing_builtin(callee)
                    || self
                        .resolved_calls
                        .get(&(self.file_idx, e.span))
                        .and_then(|r| r.method.as_ref())
                        .map(|m| m.returns_buffer)
                        .unwrap_or_else(|| {
                            self.sigs
                                .callee(base)
                                .and_then(|s| s.ret_type.as_ref())
                                .is_some_and(is_bytes_or_writer_type)
                        });

                if let ExprKind::Field { target, .. } = &base.kind {
                    if let Some(n) = expr_var_name(target) {
                        self.check_not_frozen(n, target.span, env);
                        if returns_buf {
                            self.mark_aliased_if_ident(target, env);
                        }
                    } else {
                        self.expr(target, env, returns_buf);
                    }
                }

                let is_constructor = callee_path_str(callee)
                    .is_some_and(|n| matches!(n.as_str(), "Ok" | "Err" | "Some"));
                let mut constructor_state = None;
                for a in args {
                    if is_constructor {
                        let st = self.expr(&a.expr, env, escapes);
                        if st.is_some() {
                            constructor_state = st;
                        }
                    } else if returns_buf {
                        self.mark_aliased_if_ident(&a.expr, env);
                        self.expr(&a.expr, env, true);
                    } else {
                        // A callee that returns no Bytes/Writer cannot return an alias to `a`.
                        if let Some(n) = expr_var_name(&a.expr) {
                            self.check_not_frozen(n, a.expr.span, env);
                        } else {
                            self.expr(&a.expr, env, false);
                        }
                    }
                }
                if is_fresh_buffer_producer(callee) {
                    return Some(BufState::Unique);
                }
                if is_constructor {
                    return constructor_state;
                }
                if returns_buf {
                    return Some(BufState::Aliased);
                }
                None
            }
            ExprKind::Try(inner) | ExprKind::Grouped(inner) | ExprKind::Await(inner) => {
                self.expr(inner, env, escapes)
            }
            ExprKind::Block(b) => self.block(b, env),
            ExprKind::Match { scrutinee, arms } => {
                let scr_state = self.expr(scrutinee, env, true);
                let mut result_state: Option<BufState> = None;
                let mut end = env.clone();
                for a in arms {
                    let mut arm = env.clone();
                    let mut pat_locals = BTreeSet::new();
                    collect_pattern_names(&a.pattern, &mut pat_locals);
                    let arm_bind = if matches!(&a.pattern, Pattern::Variant { path, .. } if path.last_ident() == "Err")
                    {
                        None
                    } else {
                        scr_state
                    };
                    bind_buf(&a.pattern, arm_bind, &mut arm);
                    let arm_res = self.eval_scope_result(&a.body, &mut arm, &pat_locals, escapes);
                    result_state = match (result_state, arm_res) {
                        (None, r) => r,
                        (r, None) => r,
                        (Some(x), Some(y)) => Some(join_state(x, y)),
                    };
                    for (k, v) in end.iter_mut() {
                        if !pat_locals.contains(k)
                            && let Some(&bv) = arm.get(k)
                        {
                            *v = join_state(*v, bv);
                        }
                    }
                }
                *env = end;
                result_state
            }
            ExprKind::If {
                cond,
                then_branch,
                else_branch,
            } => {
                self.expr(cond, env, false);
                let mut a = env.clone();
                let r1 = self.block(then_branch, &mut a);
                let r2 = else_branch
                    .as_ref()
                    .and_then(|x| self.expr(x, env, escapes));
                join_states(env, &a);
                match (r1, r2) {
                    (None, r) => r,
                    (r, None) => r,
                    (Some(x), Some(y)) => Some(join_state(x, y)),
                }
            }
            ExprKind::For { iter, body, .. }
            | ExprKind::While {
                cond: iter, body, ..
            } => {
                self.expr(iter, env, false);
                let before = env.clone();
                self.block(body, env);
                for (k, &after_st) in env.iter() {
                    if after_st == BufState::Frozen && before.get(k) != Some(&BufState::Frozen) {
                        self.fail(
                            e.span,
                            &format!("a loop may freeze a Bytes buffer more than once: `{k}`"),
                        );
                    }
                }
                None
            }
            ExprKind::Return(Some(x)) => {
                self.expr(x, env, true);
                None
            }
            ExprKind::StructLit { fields, .. } => {
                for f in fields {
                    self.mark_aliased_if_ident(&f.value, env);
                    self.expr(&f.value, env, true);
                }
                None
            }
            ExprKind::Tuple(es) | ExprKind::ArrayLit(es) => {
                for x in es {
                    self.mark_aliased_if_ident(x, env);
                    self.expr(x, env, true);
                }
                None
            }
            ExprKind::Binary { lhs, rhs, .. } => {
                self.expr(lhs, env, false);
                self.expr(rhs, env, false);
                None
            }
            ExprKind::Unary { expr: x, .. } | ExprKind::Cast { expr: x, .. } | ExprKind::Old(x) => {
                self.expr(x, env, false);
                None
            }
            ExprKind::Closure { body, .. } => {
                let mut closed = env.clone();
                self.expr(body, &mut closed, false);
                for (k, &after_st) in closed.iter() {
                    if after_st == BufState::Frozen && env.get(k) != Some(&BufState::Frozen) {
                        self.fail(
                            e.span,
                            &format!("callback cannot freeze a captured Bytes buffer: `{k}`"),
                        );
                    }
                }
                None
            }
            ExprKind::AsyncScope { body, .. } => self.block(body, env),
            ExprKind::Bracket { target, items } => {
                self.expr(target, env, false);
                for i in items {
                    if let BracketItem::Expr(x) = i {
                        self.expr(x, env, false);
                    }
                }
                None
            }
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use crate::{CheckOptions, check_workspace};
    use trout_syntax::parse_source;

    fn e0320_messages(src: &str) -> Vec<String> {
        let f = parse_source(src).expect("parse");
        let out = check_workspace(&[f], &[], CheckOptions::default());
        out.diagnostics
            .into_iter()
            .filter(|d| d.code == "E0320")
            .map(|d| d.message)
            .collect()
    }

    #[test]
    fn allows_unique_bytes_freeze_and_prefix_across_match_blocks_and_helpers() {
        let src = r#"
            fn fill_one(mut b: Bytes) -> bool {
                b[0] = 65 as u8
                true
            }
            fn ok_try(mut p: @stack) -> Result[Str, Utf8Error] @p ! Alloc(p) {
                let mut b = match Bytes::try_alloc(mut p, 4, 65) {
                    Ok(v) => v,
                    Err(_) => return Err(Utf8Error),
                }
                let _ = fill_one(mut b)
                b[1] = 66 as u8
                Bytes::into_str_prefix(move b, 2)
            }
            fn ok_if(mut p: @stack, flag: bool) -> Result[Str, Utf8Error] @p ! Alloc(p) {
                let b = if flag {
                    let t = match Bytes::try_alloc(mut p, 2, 65) {
                        Ok(v) => v,
                        Err(_) => return Err(Utf8Error),
                    }
                    t
                } else {
                    let u = match Bytes::from_str(mut p, "hi") {
                        Ok(v) => v,
                        Err(_) => return Err(Utf8Error),
                    }
                    u
                }
                Bytes::into_str(move b)
            }
            fn ok_move_param(move b: Bytes) -> Result[Str, Utf8Error] {
                Bytes::into_str(move b)
            }
        "#;
        let errs = e0320_messages(src);
        assert!(errs.is_empty(), "unexpected E0320: {errs:?}");
    }

    #[test]
    fn rejects_missing_move_non_local_and_use_after_move() {
        let missing_move = r#"
            fn f(mut p: @stack) -> Result[Str, Utf8Error] @p ! Alloc(p) {
                let b = match Bytes::try_alloc(mut p, 2, 65) {
                    Ok(v) => v,
                    Err(_) => return Err(Utf8Error),
                }
                Bytes::into_str(b)
            }
        "#;
        assert!(
            e0320_messages(missing_move)
                .iter()
                .any(|m| m.contains("requires moving")),
            "expected missing-move error"
        );

        let non_local = r#"
            fn f(mut p: @stack) -> Result[Str, Utf8Error] @p ! Alloc(p) {
                Bytes::into_str(move (match Bytes::try_alloc(mut p, 2, 65) {
                    Ok(v) => v,
                    Err(_) => return Err(Utf8Error),
                }))
            }
        "#;
        assert!(
            e0320_messages(non_local)
                .iter()
                .any(|m| m.contains("local Bytes variable")),
            "expected non-local error"
        );

        let use_after = r#"
            fn f(mut p: @stack) -> Result[Str, Utf8Error] @p ! Alloc(p) {
                let mut b = match Bytes::try_alloc(mut p, 2, 65) {
                    Ok(v) => v,
                    Err(_) => return Err(Utf8Error),
                }
                let s = Bytes::into_str(move b)?
                b[0] = 66 as u8
                let _n = b.len
                let _s2 = Bytes::into_str(move b)
                Ok(s)
            }
        "#;
        let errs = e0320_messages(use_after);
        assert!(
            errs.len() >= 3 && errs.iter().all(|m| m.contains("use after move")),
            "expected use-after-move errors, got {errs:?}"
        );
    }

    #[test]
    fn rejects_borrowed_aliased_loop_and_closure_freezes() {
        let borrowed = r#"
            fn f(mut b: Bytes) -> Result[Str, Utf8Error] {
                Bytes::into_str(move b)
            }
        "#;
        assert!(!e0320_messages(borrowed).is_empty());

        let aliased_let = r#"
            fn f(mut p: @stack) -> Result[Str, Utf8Error] @p ! Alloc(p) {
                let b = match Bytes::try_alloc(mut p, 2, 65) {
                    Ok(v) => v,
                    Err(_) => return Err(Utf8Error),
                }
                let _alias = b
                Bytes::into_str(move b)
            }
        "#;
        assert!(!e0320_messages(aliased_let).is_empty());

        let aliased_view = r#"
            fn f(mut p: @stack) -> Result[Str, Utf8Error] @p ! Alloc(p) {
                let b = match Bytes::try_alloc(mut p, 4, 65) {
                    Ok(v) => v,
                    Err(_) => return Err(Utf8Error),
                }
                let _v = core::view(b, 0, 2)
                Bytes::into_str(move b)
            }
        "#;
        assert!(!e0320_messages(aliased_view).is_empty());

        let aliased_aggregate = r#"
            struct Wrap { buf: Bytes }
            fn identity(b: Bytes) -> Bytes { b }
            fn f(mut p: @stack) -> Result[Str, Utf8Error] @p ! Alloc(p) {
                let mut b1 = match Bytes::try_alloc(mut p, 2, 65) {
                    Ok(v) => v,
                    Err(_) => return Err(Utf8Error),
                }
                let _w = Wrap { buf: b1 }
                let _r1 = Bytes::into_str(move b1)

                let b2 = match Bytes::try_alloc(mut p, 2, 65) {
                    Ok(v) => v,
                    Err(_) => return Err(Utf8Error),
                }
                let _t = (b2, 1)
                let _r2 = Bytes::into_str(move b2)

                let mut b3 = match Bytes::try_alloc(mut p, 2, 65) {
                    Ok(v) => v,
                    Err(_) => return Err(Utf8Error),
                }
                b3 = identity(b3)
                Bytes::into_str(move b3)
            }
        "#;
        assert_eq!(e0320_messages(aliased_aggregate).len(), 3);

        let loop_freeze = r#"
            fn f(mut p: @stack) -> i64 ! Alloc(p) {
                let b = match Bytes::try_alloc(mut p, 2, 65) {
                    Ok(v) => v,
                    Err(_) => return 1,
                }
                for _i in 0..2 {
                    let _ = Bytes::into_str(move b)
                }
                0
            }
        "#;
        assert!(
            e0320_messages(loop_freeze)
                .iter()
                .any(|m| m.contains("loop may freeze")),
            "expected loop freeze error"
        );

        let closure_freeze = r#"
            fn run(cb: fn(i64) -> i64) -> i64 { cb(0) }
            fn f(mut p: @stack) -> i64 ! Alloc(p) {
                let b = match Bytes::try_alloc(mut p, 2, 65) {
                    Ok(v) => v,
                    Err(_) => return 1,
                }
                run(|_x| {
                    let _ = Bytes::into_str(move b)
                    0
                })
            }
        "#;
        assert!(
            e0320_messages(closure_freeze)
                .iter()
                .any(|m| m.contains("callback cannot freeze")),
            "expected closure freeze error"
        );
    }

    #[test]
    fn method_aliases_follow_the_receiver_and_instantiated_return_type() {
        let src = r#"
            struct Cursor { data: Bytes }
            struct Writer { buffer: Bytes, used: i64 }
            impl Cursor {
                fn written(self) -> Bytes { self.data }
                fn view(self) -> i64 { self.data.len }
            }
            impl Writer {
                fn written(self) -> i64 { self.used }
                fn view(self) -> Bytes { self.buffer }
                fn select[T](self, value: T) -> T { value }
                fn into_str(move self) -> Result[Str, Utf8Error] {
                    let b = self.buffer
                    Bytes::into_str_prefix(move b, self.used)
                }
            }
            fn after_count(move w: Writer) -> Result[Str, Utf8Error] {
                let _n = w.written()
                w.into_str()
            }
            fn after_view(move w: Writer) -> Result[Str, Utf8Error] {
                let _view = w.view()
                w.into_str()
            }
            fn after_generic_alias(w: Writer, move b: Bytes) -> Result[Str, Utf8Error] {
                let _view = w.select(b)
                Bytes::into_str(move b)
            }
        "#;
        let file = parse_source(src).expect("parse");
        let out = check_workspace(&[file], &[], CheckOptions::default());
        let rejected: Vec<_> = out
            .diagnostics
            .iter()
            .map(|d| (d.code, d.symbol.as_str()))
            .collect();
        assert_eq!(
            rejected,
            [("E0320", "after_view"), ("E0320", "after_generic_alias")]
        );
    }

    #[test]
    fn enforces_writer_into_str_ownership_and_finish_view_aliasing() {
        let src = r#"
            struct Writer { buffer: Bytes, used: i64 }
            fn writer(mut p: @stack, cap: i64) -> Result[Writer, PoolFull] ! Alloc(p) {
                let b = Bytes::try_alloc(mut p, cap, 65)?
                Ok(Writer { buffer: b, used: 0 })
            }
            fn finish_view(w: Writer) -> Bytes { w.buffer }
            impl Writer {
                fn finish_view(self) -> Bytes { self.buffer }
                fn into_str(move self) -> Result[Str, Utf8Error] {
                    let b = self.buffer
                    Bytes::into_str_prefix(move b, self.used)
                }
            }
            fn into_str(move w: Writer) -> Result[Str, Utf8Error] {
                let b = w.buffer
                Bytes::into_str_prefix(move b, w.used)
            }
            fn ok_writer(mut p: @stack) -> Result[Str, Utf8Error] ! Alloc(p) {
                let w = match writer(mut p, 4) {
                    Ok(v) => v,
                    Err(_) => return Err(Utf8Error),
                }
                w.into_str()
            }
            fn bad_after_view(mut p: @stack) -> Result[Str, Utf8Error] ! Alloc(p) {
                let w = match writer(mut p, 4) {
                    Ok(v) => v,
                    Err(_) => return Err(Utf8Error),
                }
                let _v = w.finish_view()
                w.into_str()
            }
            fn bad_free_missing_move(mut p: @stack) -> Result[Str, Utf8Error] ! Alloc(p) {
                let w = match writer(mut p, 4) {
                    Ok(v) => v,
                    Err(_) => return Err(Utf8Error),
                }
                let _v = finish_view(w)
                into_str(w)
            }
        "#;
        let errs = e0320_messages(src);
        assert!(
            errs.len() == 3,
            "expected 3 errors (bad_after_view + missing move + aliased free), got {errs:?}"
        );
    }
}
