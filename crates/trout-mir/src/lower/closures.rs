//! Closures (sync and effect-polymorphic async) use zero-allocation monomorphization
//! with hidden capture parameters. All captures of the same scalar share one caller-owned
//! slot, so callbacks observe preceding writes in order.
use super::*;
use trout_syntax::span::Span;

/// Deepest `captured_closures` chain one function-typed binding may carry. Only a callback
/// re-wrapped at every recursive call grows past it; no finite specialization exists then.
const MAX_CLOSURE_NESTING: usize = 64;
/// Distinct callback specializations one callee may have per type-argument list.
pub(super) const MAX_CLOSURE_INSTANCES: usize = 64;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Closure {
    pub(super) params: Vec<String>,
    pub(super) body: Expr,
    pub(super) captures: BTreeMap<String, VarBinding>,
    pub(super) captured_closures: BTreeMap<String, Closure>,
    // Original pool identities survive capture-parameter renaming during specialization.
    pool_accesses: BTreeMap<(String, String), bool>,
    pub(super) suspends: bool,
    /// Whether the creating code is std. The body resolves bare variants as its author
    /// wrote it, even when a std callee inlines it.
    pub(super) std_code: bool,
}

impl Closure {
    pub(super) fn visit_captures<'a>(&'a self, f: &mut impl FnMut(&'a VarBinding)) {
        for v in self.captures.values() {
            f(v);
        }
        for inner in self.captured_closures.values() {
            inner.visit_captures(f);
        }
    }

    pub(super) fn visit_captures_mut(&mut self, f: &mut impl FnMut(&mut VarBinding)) {
        for v in self.captures.values_mut() {
            f(v);
        }
        for inner in self.captured_closures.values_mut() {
            inner.visit_captures_mut(f);
        }
    }
}

impl Closure {
    /// Depth of the `captured_closures` chain, counting this closure, capped at `limit + 1`.
    fn nesting_depth(&self, limit: usize) -> usize {
        if limit == 0 {
            return 1;
        }
        1 + self
            .captured_closures
            .values()
            .map(|c| c.nesting_depth(limit - 1))
            .max()
            .unwrap_or(0)
    }
}

/// Rejects a binding whose closure nesting shows `callee` re-wrapping a function parameter at
/// each recursive call, which would otherwise specialize (or inline) without bound.
pub(super) fn check_closure_growth(
    callee: &str,
    bindings: &BTreeMap<String, Closure>,
) -> Result<(), LowerError> {
    for (param, closure) in bindings {
        if closure.nesting_depth(MAX_CLOSURE_NESTING) > MAX_CLOSURE_NESTING {
            return Err(err(format!(
                "recursive function `{callee}` wraps its function parameter `{param}` in a new closure at each call; pass `{param}` through unchanged or use a `dyn` spec"
            )));
        }
    }
    Ok(())
}

pub(super) fn decl_has_direct_async(decl: &FnDecl) -> bool {
    decl.sig.effects.iter().any(|e| {
        e.name == "Async"
            || decl.sig.generics.iter().any(|g| {
                g.is_effect
                    && g.name == e.name
                    && g.bounds.iter().any(|b| b.last_ident() == "Async")
            })
    })
}

impl FnLowerer<'_> {
    pub(super) fn expr_may_suspend(&self, expr: &Expr) -> bool {
        let mut found = false;
        trout_syntax::visit::expr(expr, &mut |e| {
            if found {
                return;
            }
            match &e.kind {
                ExprKind::Await(_) | ExprKind::AsyncScope { .. } => found = true,
                ExprKind::Call { callee, args } => {
                    if let ExprKind::Bracket { items, .. } = &callee.kind
                        && items
                            .iter()
                            .any(|it| matches!(it, BracketItem::Effect(ef) if ef.name == "Async"))
                    {
                        found = true;
                        return;
                    }
                    let cname = match &callee.kind {
                        ExprKind::Ident(n) => Some(n.as_str()),
                        ExprKind::Path(p) => Some(p.last_ident()),
                        ExprKind::Bracket { target, .. } => match &target.kind {
                            ExprKind::Ident(n) => Some(n.as_str()),
                            ExprKind::Path(p) => Some(p.last_ident()),
                            _ => None,
                        },
                        _ => None,
                    };
                    if let Some(n) = cname {
                        if matches!(n, "clock_sleep" | "clock_sleep_ns" | "signal_wait")
                            || self.closures.get(n).is_some_and(|c| c.suspends)
                            || self
                                .index
                                .fns
                                .get(n)
                                .is_some_and(|t| decl_has_direct_async(&t.decl))
                        {
                            found = true;
                            return;
                        }
                        if self
                            .index
                            .fns
                            .get(n)
                            .is_some_and(|t| t.decl.sig.generics.iter().any(|g| g.is_effect))
                            && args.iter().any(|a| self.arg_may_suspend(&a.expr))
                        {
                            found = true;
                        }
                    }
                }
                _ => {}
            }
        });
        found
    }

    fn arg_may_suspend(&self, expr: &Expr) -> bool {
        match &expr.kind {
            ExprKind::Closure { body, .. } => self.expr_may_suspend(body),
            ExprKind::Ident(n) => {
                self.closures.get(n).is_some_and(|c| c.suspends)
                    || self
                        .index
                        .fns
                        .get(n)
                        .is_some_and(|t| decl_has_direct_async(&t.decl))
            }
            ExprKind::Path(p) => self
                .index
                .fns
                .get(p.last_ident())
                .is_some_and(|t| decl_has_direct_async(&t.decl)),
            _ => false,
        }
    }

    pub(super) fn call_may_suspend(
        &self,
        decl: &FnDecl,
        explicit_effects: &[String],
        closures: &BTreeMap<String, Closure>,
    ) -> bool {
        decl_has_direct_async(decl)
            || explicit_effects.iter().any(|e| e == "Async")
            || closures.values().any(|c| c.suspends)
    }

    fn pool_accesses(&self, body: &Expr, params: &[String]) -> BTreeMap<(String, String), bool> {
        let mut uses = BTreeMap::new();
        let pool = |n: &str| {
            self.vars
                .get(n)
                .filter(|v| v.ty == ResolvedTy::StackPool && !params.iter().any(|p| p == n))
        };
        trout_check::checker::visit_branch_accesses(
            body,
            |n| pool(n).is_some(),
            |root, mode, _| {
                if let Some(binding) = pool(&root) {
                    let key = (self.capture_context.clone(), binding.mir_name.clone());
                    *uses.entry(key).or_default() |= mode != ParamMode::In;
                }
            },
        );
        trout_syntax::visit::expr(body, &mut |e| {
            if let ExprKind::Ident(n) = &e.kind
                && !params.contains(n)
                && let Some(c) = self.closures.get(n)
            {
                for (pool, write) in &c.pool_accesses {
                    *uses.entry(pool.clone()).or_default() |= write;
                }
            }
        });
        uses
    }

    pub(super) fn check_sibling_captures(&self, children: &[&Expr]) -> Result<(), LowerError> {
        let mut siblings = BTreeMap::new();
        for child in children {
            for (pool, write) in self.pool_accesses(child, &[]) {
                if siblings
                    .insert(pool, write)
                    .is_some_and(|prior| prior || write)
                {
                    return Err(err(
                        "E0305: concurrent callbacks require disjoint mutable pool captures",
                    ));
                }
            }
        }
        Ok(())
    }

    pub(super) fn capture(&self, params: &[String], body: &Expr) -> Closure {
        let mut captures = BTreeMap::new();
        let mut captured_closures = BTreeMap::new();
        trout_syntax::visit::expr(body, &mut |e| {
            if let ExprKind::Ident(n) = &e.kind
                && !params.contains(n)
            {
                if let Some(b) = self.vars.get(n) {
                    captures.insert(n.clone(), b.clone());
                } else if let Some(c) = self.closures.get(n) {
                    captured_closures.insert(n.clone(), c.clone());
                }
            }
        });
        let suspends = self.expr_may_suspend(body);
        Closure {
            params: params.to_vec(),
            body: body.clone(),
            captures,
            captured_closures,
            pool_accesses: self.pool_accesses(body, params),
            suspends,
            std_code: self.std_code,
        }
    }

    pub(super) fn closure_from_fn_ref(
        &self,
        fn_name: &str,
        span: Span,
    ) -> Result<Closure, LowerError> {
        let tmpl = self
            .index
            .fns
            .get(fn_name)
            .ok_or_else(|| err(format!("unknown callback function `{fn_name}`")))?;
        let mut params = Vec::new();
        let mut call_args = Vec::new();
        for (i, p) in tmpl.decl.sig.params.iter().enumerate() {
            if let Param::Named { mode, .. } = p {
                let pname = format!("__fnref_{i}");
                params.push(pname.clone());
                call_args.push(CallArg {
                    mode: *mode,
                    expr: Expr {
                        kind: ExprKind::Ident(pname),
                        span,
                    },
                    span,
                });
            }
        }
        let body = Expr {
            kind: ExprKind::Call {
                callee: Box::new(Expr {
                    kind: ExprKind::Ident(fn_name.to_string()),
                    span,
                }),
                args: call_args,
            },
            span,
        };
        Ok(Closure {
            params,
            body,
            captures: BTreeMap::new(),
            captured_closures: BTreeMap::new(),
            pool_accesses: BTreeMap::new(),
            suspends: decl_has_direct_async(&tmpl.decl),
            std_code: self.std_code,
        })
    }

    pub(super) fn pass_captures(
        &mut self,
        closures: &mut BTreeMap<String, Closure>,
        args: &[CallArg],
        params: &mut Vec<(MirOperand, MirType)>,
        writebacks: &mut Vec<(VarBinding, String)>,
    ) -> Result<usize, LowerError> {
        let mut slots = BTreeMap::new();
        let mut depth = 0;
        let mut idx = 0usize;
        let mut err_out: Option<LowerError> = None;
        for c in closures.values_mut() {
            c.visit_captures_mut(&mut |capture| {
                if err_out.is_some() {
                    return;
                }
                if args.iter().any(|a| {
                    a.mode != ParamMode::In
                        && matches!(&a.expr.kind, ExprKind::Ident(n) if self.vars.get(n).is_some_and(|v| v.mir_name == capture.mir_name))
                }) {
                    err_out = Some(err(
                        "a callback cannot capture an explicitly mutable or moved argument",
                    ));
                    return;
                }
                depth = depth.max(self.regions.origin(&capture.mir_name));
                let param = if capture.ty.is_aggregate()
                    || capture.is_ptr_to_scalar
                    || capture.ty == ResolvedTy::StackPool
                {
                    capture.mir_name.clone()
                } else if let Some(slot) = slots.get(&capture.mir_name) {
                    String::clone(slot)
                } else {
                    let slot = self.fresh_local("capture_slot", MirType::PtrI64);
                    self.emit(MirStmt::StackAllocWords {
                        dst: slot.clone(),
                        words: 1,
                    });
                    let value = self.read_var(capture);
                    if let Err(e) = self.store_val_into_words(&value, &slot, 0) {
                        err_out = Some(e);
                        return;
                    }
                    writebacks.push((capture.clone(), slot.clone()));
                    slots.insert(capture.mir_name.clone(), slot.clone());
                    slot
                };
                capture.is_ptr_to_scalar =
                    !capture.ty.is_aggregate() && capture.ty != ResolvedTy::StackPool;
                capture.mir_name = format!("capture.{idx}");
                idx += 1;
                params.push((MirOperand::Local(param), MirType::PtrI64));
            });
            if let Some(e) = err_out {
                return Err(e);
            }
        }
        Ok(depth)
    }
}
