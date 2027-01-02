//! Code the engine has no model for, in a function that promises nothing.
//!
//! Every index has a runtime check, so the function needs no proof. Skipping an expression
//! only has to keep the remaining facts true: forget what it can change, and account for the
//! indexes in it.
use super::*;

/// Visits every statement in `b`, including those in nested expressions and closures.
pub(super) fn statements<'a>(b: &'a Block, f: &mut impl FnMut(&'a Stmt)) {
    let mut pending = vec![b];
    while let Some(b) = pending.pop() {
        for st in &b.stmts {
            f(st);
            match &st.kind {
                StmtKind::Assign { target, value, .. } => {
                    nested_blocks(target, &mut pending);
                    nested_blocks(value, &mut pending);
                }
                StmtKind::Let { value, .. }
                | StmtKind::Pool { value, .. }
                | StmtKind::Expr(value) => nested_blocks(value, &mut pending),
            }
        }
        if let Some(tail) = &b.tail {
            nested_blocks(tail, &mut pending);
        }
    }
}

fn nested_blocks<'a>(e: &'a Expr, out: &mut Vec<&'a Block>) {
    match &e.kind {
        ExprKind::Block(b) => out.push(b),
        ExprKind::If {
            cond,
            then_branch,
            else_branch,
        } => {
            nested_blocks(cond, out);
            out.push(then_branch);
            if let Some(e) = else_branch {
                nested_blocks(e, out);
            }
        }
        ExprKind::For { iter, body, .. }
        | ExprKind::While {
            cond: iter, body, ..
        } => {
            nested_blocks(iter, out);
            out.push(body);
        }
        ExprKind::AsyncScope {
            pool_expr, body, ..
        } => {
            nested_blocks(&pool_expr.expr, out);
            out.push(body);
        }
        ExprKind::Match { scrutinee, arms } => {
            nested_blocks(scrutinee, out);
            arms.iter().for_each(|a| nested_blocks(&a.body, out));
        }
        ExprKind::Grouped(x)
        | ExprKind::Unary { expr: x, .. }
        | ExprKind::Cast { expr: x, .. }
        | ExprKind::Try(x)
        | ExprKind::Old(x)
        | ExprKind::Await(x)
        | ExprKind::Return(Some(x))
        | ExprKind::Closure { body: x, .. }
        | ExprKind::Field { target: x, .. } => nested_blocks(x, out),
        ExprKind::Call { callee, args } => {
            nested_blocks(callee, out);
            args.iter().for_each(|a| nested_blocks(&a.expr, out));
        }
        ExprKind::Bracket { target, items } => {
            nested_blocks(target, out);
            for item in items {
                if let BracketItem::Expr(x) = item {
                    nested_blocks(x, out);
                }
            }
        }
        ExprKind::Quant {
            domain: a, body: b, ..
        }
        | ExprKind::Binary { lhs: a, rhs: b, .. } => {
            nested_blocks(a, out);
            nested_blocks(b, out);
        }
        ExprKind::StructLit { fields, .. } => {
            fields.iter().for_each(|f| nested_blocks(&f.value, out));
        }
        ExprKind::Tuple(xs) | ExprKind::ArrayLit(xs) => {
            xs.iter().for_each(|x| nested_blocks(x, out));
        }
        ExprKind::IntLit(_)
        | ExprKind::FloatLit(_)
        | ExprKind::StringLit(_)
        | ExprKind::BoolLit(_)
        | ExprKind::Ident(_)
        | ExprKind::Path(_)
        | ExprKind::SelfRef
        | ExprKind::Return(None)
        | ExprKind::Break
        | ExprKind::Continue => {}
    }
}

pub(super) fn pattern_names(p: &Pattern, names: &mut BTreeSet<String>) {
    match p {
        Pattern::Ident(n, _) | Pattern::MutIdent(n, _) => {
            names.insert(n.clone());
        }
        Pattern::Tuple(args, _) | Pattern::Variant { args, .. } => {
            args.iter().for_each(|p| pattern_names(p, names));
        }
        Pattern::Wildcard(_) | Pattern::IntLit(..) | Pattern::BoolLit(..) => {}
    }
}

/// What skipped code declares, changes and indexes.
#[derive(Default)]
pub(super) struct Scan {
    bound: BTreeSet<String>,
    changed: BTreeSet<String>,
    indexes: Vec<Expr>,
    /// It can leave an enclosing loop.
    jumps: bool,
}

impl Scan {
    pub(super) fn expr(e: &Expr) -> Self {
        let mut scan = Scan::default();
        let mut blocks = Vec::new();
        nested_blocks(e, &mut blocks);
        blocks.iter().for_each(|b| scan.declarations(b));
        scan.visit(|f| trout_syntax::visit::expr(e, &mut |x| f(x)));
        scan
    }

    pub(super) fn block(b: &Block) -> Self {
        let mut scan = Scan::default();
        scan.declarations(b);
        scan.visit(|f| trout_syntax::visit::block(b, &mut |x| f(x)));
        scan
    }

    pub(super) fn statement(st: &Stmt) -> Self {
        Scan::block(&Block {
            stmts: vec![st.clone()],
            tail: None,
            span: st.span,
        })
    }

    /// A closure that changes a variable it did not declare.
    pub(super) fn changes_outside(&self) -> bool {
        !self.changed.is_subset(&self.bound)
    }

    fn change(&mut self, place: &Expr) {
        let place = match &unwrap_grouped(place).kind {
            ExprKind::Bracket { target, .. } => target,
            _ => place,
        };
        if let Some(key) = expr_place_key(unwrap_grouped(place)) {
            let root = key.split('.').next().unwrap_or(&key);
            self.changed.insert(root.into());
        }
    }

    fn declarations(&mut self, b: &Block) {
        statements(b, &mut |st| match &st.kind {
            StmtKind::Let { pattern, .. } => pattern_names(pattern, &mut self.bound),
            StmtKind::Pool { name, .. } => {
                self.bound.insert(name.clone());
            }
            StmtKind::Assign { target, .. } => self.change(target),
            StmtKind::Expr(_) => {}
        });
    }

    fn visit(&mut self, walk: impl FnOnce(&mut dyn FnMut(&Expr))) {
        // `f[i64](x)` names a specialization and indexes nothing.
        let mut callees = BTreeSet::new();
        walk(&mut |e| match &e.kind {
            ExprKind::Call { callee, args } => {
                let mut target = unwrap_grouped(callee);
                while let ExprKind::Bracket { target: inner, .. } = &target.kind {
                    callees.insert((target.span.start, target.span.end));
                    target = unwrap_grouped(inner);
                }
                if let ExprKind::Field { target, .. } = &target.kind {
                    self.change(target);
                }
                for arg in args.iter().filter(|a| a.mode != ParamMode::In) {
                    self.change(&arg.expr);
                }
            }
            ExprKind::Match { arms, .. } => {
                arms.iter()
                    .for_each(|a| pattern_names(&a.pattern, &mut self.bound));
            }
            ExprKind::For { var: name, .. }
            | ExprKind::AsyncScope {
                scope_var: name, ..
            }
            | ExprKind::Quant { var: name, .. } => {
                self.bound.insert(name.clone());
            }
            ExprKind::Closure { params, .. } => self.bound.extend(params.iter().cloned()),
            ExprKind::Break | ExprKind::Continue => self.jumps = true,
            ExprKind::Bracket { items, .. }
                if matches!(items.as_slice(), [BracketItem::Expr(_)])
                    && !callees.contains(&(e.span.start, e.span.end)) =>
            {
                self.indexes.push(e.clone());
            }
            _ => {}
        });
    }
}

/// Drops every fact about `names`. A later use of one of them is a new unknown value.
pub(super) fn forget(s: &mut State, names: &BTreeSet<String>) {
    let gone = |key: &str| {
        let root = key.split(['.', '[']).next().unwrap_or(key);
        names.contains(root)
    };
    s.env.retain(|k, _| !gone(k));
    s.types.retain(|k, _| !gone(k));
    s.arrays.retain(|k, _| !gone(k));
    s.pools.retain(|k, _| !gone(k));
    s.callbacks.retain(|k, _| !gone(k));
}

/// Where to go back to when a piece of code turns out to have no model.
pub(super) struct Attempt {
    state: State,
    obligations: usize,
}

impl Engine<'_> {
    /// Only the function's own code is ever skipped. A callee body or a contract is not.
    pub(super) fn is_lenient(&self) -> bool {
        self.lenient && !self.abandoned && self.depth == 0 && self.spec == 0 && !self.checking_fact
    }

    pub(super) fn attempt(&self, s: &State) -> Option<Attempt> {
        self.is_lenient().then(|| Attempt {
            state: s.clone(),
            obligations: self.obligations.len(),
        })
    }

    /// Goes back to `attempt` and continues after the code described by `scan`.
    pub(super) fn skip(&mut self, attempt: Option<Attempt>, scan: Scan) -> Option<Vec<State>> {
        let mut s = self.resume(attempt)?;
        self.pass_over(&mut s, &scan);
        let mut out = vec![s];
        if scan.jumps {
            for control in [Control::Break, Control::Continue] {
                let mut s = out[0].clone();
                s.control = control;
                out.push(s);
            }
        }
        Some(out)
    }

    /// The same for an expression whose value is then unknown.
    pub(super) fn skip_value(
        &mut self,
        attempt: Option<Attempt>,
        s: &mut State,
        e: &Expr,
    ) -> Option<LinExpr> {
        let before = self.resume(attempt)?;
        let scan = Scan::expr(e);
        if scan.jumps {
            return None;
        }
        *s = before;
        self.pass_over(s, &scan);
        Some(self.fresh())
    }

    fn resume(&mut self, attempt: Option<Attempt>) -> Option<State> {
        let attempt = attempt?;
        if self.abandoned {
            return None;
        }
        self.obligations.truncate(attempt.obligations);
        self.executable = true;
        self.blocked = None;
        Some(attempt.state)
    }

    fn pass_over(&mut self, s: &mut State, scan: &Scan) {
        forget(s, &scan.bound);
        forget(s, &scan.changed);
        self.havoc_arrays(s);
        let mut done: Vec<Span> = Vec::new();
        for index in &scan.indexes {
            if done
                .iter()
                .any(|d| d.start <= index.span.start && index.span.end <= d.end)
            {
                continue;
            }
            let before = self.obligations.len();
            // Nothing learned inside the skipped code is known to hold after it.
            if self.linear_model(&mut s.clone(), index).is_some() {
                done.push(index.span);
                continue;
            }
            self.obligations.truncate(before);
            self.blocked = None;
            self.obligations.push(ObligationResult {
                code: "V0104",
                kind: crate::RUNTIME_CHECKED_KIND,
                message: format!("{}: index bounds checked at runtime (trap 105)", self.qname),
                span: index.span,
                contract_span: None,
                status: ProofStatus::proven_without_certificate(),
            });
        }
    }

    /// The last resort: account for the indexes with nothing but what holds on entry.
    pub(super) fn without_model(mut self, sig: &FnSig) -> Vec<ObligationResult> {
        self.obligations.clear();
        self.abandoned = false;
        let mut s = self.entry_state(sig).unwrap_or_else(|| State {
            guards: truth(),
            ..State::default()
        });
        self.obligations.clear();
        let scan = Scan::block(&self.decl.body);
        self.pass_over(&mut s, &scan);
        self.obligations
    }
}
