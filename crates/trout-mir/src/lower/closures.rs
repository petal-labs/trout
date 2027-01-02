//! Closures (sync and effect-polymorphic async) use zero-allocation monomorphization
//! with hidden capture parameters. All captures of the same scalar share one caller-owned
//! slot, so callbacks observe preceding writes in order.
use super::*;

const CAPTURED_ARGUMENT: &str = "a callback cannot capture an explicitly mutable or moved argument";

/// Deepest `captured_closures` chain one function-typed binding may carry. Only a callback
/// re-wrapped at every recursive call grows past it; no finite specialization exists then.
const MAX_CLOSURE_NESTING: usize = 64;
/// Distinct callback specializations one callee may have per type-argument list.
pub(super) const MAX_CLOSURE_INSTANCES: usize = 64;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Closure {
    pub(super) params: Vec<String>,
    pub(super) modes: Vec<ParamMode>,
    /// The parameter and result types of the callback parameter that this closure is bound to.
    pub(super) declared: Option<(Vec<ResolvedTy>, ResolvedTy)>,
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

/// Whether the body can leave early with `return` or `?`.
pub(super) fn returns_early(body: &Expr) -> bool {
    let mut inner = Vec::new();
    let mut found = Vec::new();
    trout_syntax::visit::expr(body, &mut |e| match &e.kind {
        ExprKind::Closure { .. } => inner.push(e.span),
        ExprKind::Return(_) | ExprKind::Try(_) => found.push(e.span),
        _ => {}
    });
    // A nested closure leaves only itself.
    found
        .iter()
        .any(|f| !inner.iter().any(|c| c.start <= f.start && f.end <= c.end))
}

/// An argument of a callback, ready to be bound to its parameter.
pub(super) enum Passed {
    Value(LoweredVal),
    /// The caller's own variable, for a `mut` parameter.
    Place(VarBinding),
}

pub(super) fn check_mode(
    callee: &str,
    position: usize,
    declared: ParamMode,
    given: ParamMode,
) -> Result<(), LowerError> {
    let position = position + 1;
    match (declared == ParamMode::Mut, given == ParamMode::Mut) {
        (true, false) => Err(err(format!(
            "argument {position} of `{callee}` must be passed as `mut`"
        ))),
        (false, true) => Err(err(format!(
            "argument {position} of `{callee}` isn't `mut`"
        ))),
        _ => Ok(()),
    }
}

/// A callback takes each argument the way its parameter's type says.
pub(super) fn check_modes(
    params: &[Param],
    bindings: &BTreeMap<String, Closure>,
) -> Result<(), LowerError> {
    for p in params {
        let Param::Named {
            name,
            ty:
                ParamType::Type(TypeExpr {
                    kind: TypeKind::Fn { modes, .. },
                    ..
                }),
            ..
        } = p
        else {
            continue;
        };
        let Some(closure) = bindings.get(name) else {
            continue;
        };
        if modes.len() != closure.modes.len() {
            return Err(err(format!(
                "`{name}` takes a function with {} parameters, got one with {}",
                modes.len(),
                closure.modes.len()
            ))
            .code(LowerError::TYPE));
        }
        for (i, (want, got)) in modes.iter().zip(&closure.modes).enumerate() {
            if (*want == ParamMode::Mut) != (*got == ParamMode::Mut) {
                let expected = if *want == ParamMode::Mut {
                    "has to be `mut`"
                } else {
                    "can't be `mut`"
                };
                return Err(err(format!(
                    "parameter {} of the function passed as `{name}` {expected}",
                    i + 1
                ))
                .code(LowerError::TYPE));
            }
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
    /// The variable behind a `mut` argument of a callback. The callback works on it directly,
    /// so it must not reach the same variable another way.
    pub(super) fn mut_argument(
        &self,
        arg: &CallArg,
        closure: &Closure,
        ty: Option<&ResolvedTy>,
    ) -> Result<VarBinding, LowerError> {
        let ExprKind::Ident(name) = &arg.expr.kind else {
            return Err(err("`mut` argument must be a variable identifier"));
        };
        let binding = self
            .vars
            .get(name)
            .ok_or_else(|| err(format!("unknown mut arg `{name}`")))?;
        let mut shared = false;
        closure.visit_captures(&mut |c| shared |= c.mir_name == binding.mir_name);
        if shared {
            return Err(err(CAPTURED_ARGUMENT));
        }
        if let Some(ty) = ty {
            Self::validate_type(ty, &binding.ty)?;
        }
        Ok(binding.clone())
    }

    /// Binds the type parameters that only a callback's result determines.
    pub(super) fn infer_from_callbacks(
        &mut self,
        params: &[Param],
        generics: &[GenericParam],
        closures: &BTreeMap<String, Closure>,
        bindings: &mut BTreeMap<String, ResolvedTy>,
    ) -> Result<(), LowerError> {
        for p in params {
            if let Param::Named {
                name,
                ty:
                    ParamType::Type(TypeExpr {
                        kind:
                            TypeKind::Fn {
                                params,
                                ret: Some(ret),
                                ..
                            },
                        ..
                    }),
                ..
            } = p
                && let Some(closure) = closures.get(name)
                && self.index.resolve_type(ret, bindings).is_err()
                && !returns_early(&closure.body)
                && let Ok(params) = params
                    .iter()
                    .map(|t| self.index.resolve_type(t, bindings))
                    .collect::<Result<Vec<_>, _>>()
            {
                let result = self.callback_result(closure, &params)?;
                infer_type_arguments(ret, &result, generics, bindings, ResolvedTy::type_arguments)
                    .map_err(err)?;
            }
        }
        Ok(())
    }

    /// Gives each callback the types that its parameter declares. A call then has to match
    /// them, as `trout check` assumes when it looks up methods in the callback's body.
    pub(super) fn declare_types(
        &self,
        params: &[Param],
        bindings: &BTreeMap<String, ResolvedTy>,
        closures: &mut BTreeMap<String, Closure>,
    ) -> Result<(), LowerError> {
        for p in params {
            let Param::Named {
                name,
                ty:
                    ParamType::Type(TypeExpr {
                        kind: TypeKind::Fn { params, ret, .. },
                        ..
                    }),
                ..
            } = p
            else {
                continue;
            };
            let Some(closure) = closures.get_mut(name) else {
                continue;
            };
            let types = params
                .iter()
                .map(|t| self.index.resolve_type(t, bindings))
                .collect::<Result<_, _>>()?;
            let ret = match ret {
                Some(t) => self.index.resolve_type(t, bindings)?,
                None => ResolvedTy::Unit,
            };
            let declared = (types, ret);
            if let Some(before) = &closure.declared
                && *before != declared
            {
                return Err(err(format!(
                    "the function passed as `{name}` was declared with other types"
                ))
                .code(LowerError::TYPE));
            }
            closure.declared = Some(declared);
        }
        Ok(())
    }

    /// Checks a value against a declared type, and wraps it where that type is `dyn`.
    pub(super) fn convert(
        &mut self,
        value: LoweredVal,
        ty: &ResolvedTy,
    ) -> Result<LoweredVal, LowerError> {
        let value = match value {
            LoweredVal::StrConst(s) => self.materialize_str_const(&s)?,
            v => v,
        };
        match ty {
            ResolvedTy::DynSpec(spec) if !matches!(value.ty(), ResolvedTy::DynSpec(_)) => {
                self.coerce_to_dyn(value, spec, false)
            }
            _ => {
                Self::validate_type(ty, &value.ty())?;
                Ok(value)
            }
        }
    }

    /// Lowers the body of a called closure, whose variables are already in place.
    pub(super) fn closure_body(
        &mut self,
        body: &Expr,
        ret: Option<ResolvedTy>,
        expected: Option<&ResolvedTy>,
    ) -> Result<LoweredVal, LowerError> {
        let loops = std::mem::take(&mut self.loop_stack);
        let result = if returns_early(body) {
            let ret = ret.or_else(|| expected.cloned()).ok_or_else(|| {
                err("`return` and `?` need a closure whose result type is declared; write a function instead")
            })?;
            let (dst, scalar, label) = self.frame_return("a closure", &ret)?;
            let outer_ret = std::mem::replace(&mut self.ret_ty, ret.clone());
            let outer_dst = std::mem::replace(&mut self.ret_out_ptr, dst.clone());
            let value = self.lower_expr(body, Some(&ret))?;
            if !self.terminated {
                self.emit_return_val(value)?;
            }
            self.inline.pop();
            self.ret_ty = outer_ret;
            self.ret_out_ptr = outer_dst;
            self.start_block(label);
            match (dst, scalar) {
                (Some(ptr_local), _) => LoweredVal::AggregatePtr { ptr_local, ty: ret },
                (_, Some(n)) => LoweredVal::Scalar {
                    op: MirOperand::Local(n),
                    ty: ret,
                },
                _ => LoweredVal::Unit,
            }
        } else {
            let value = self.lower_expr(body, ret.as_ref().or(expected))?;
            match &ret {
                // A callback without a declared result can end in any value.
                Some(ResolvedTy::Unit) => LoweredVal::Unit,
                Some(ret) if !self.terminated => self.convert(value, ret)?,
                _ => value,
            }
        };
        self.loop_stack = loops;
        Ok(result)
    }

    /// The type of a callback's result. Lowers the body once and drops everything it made.
    fn callback_result(
        &mut self,
        closure: &Closure,
        params: &[ResolvedTy],
    ) -> Result<ResolvedTy, LowerError> {
        let queued = self.index.mono_queue.len();
        let first_tag = self.index.next_closure_tag;
        let tapes = self.index.tapes.len();
        let helpers: BTreeSet<_> = self.index.helper_fns.keys().cloned().collect();
        let externs: BTreeSet<_> = self.index.runtime_fns.keys().cloned().collect();

        let mut probe = FnLowerer {
            index: self.index,
            channel_library: self.channel_library,
            std_code: closure.std_code,
            variant_heads: self.variant_heads.clone(),
            capture_context: self.capture_context.clone(),
            subst: self.subst.clone(),
            task: None,
            inline: Vec::new(),
            group_scope: None,
            ret_ty: self.ret_ty.clone(),
            ret_out_ptr: self.ret_out_ptr.clone(),
            locals: self.locals.clone(),
            vars: closure.captures.clone(),
            closures: closure.captured_closures.clone(),
            blocks: Vec::new(),
            cur_label: "entry".into(),
            cur_stmts: Vec::new(),
            terminated: false,
            tmp_id: self.tmp_id,
            bb_id: self.bb_id,
            regions: Regions::default(),
            loop_stack: Vec::new(),
            ens_guards: Vec::new(),
        };
        probe.regions.at = self.regions.at;
        probe.regions.file = self.regions.file;
        probe.regions.scopes.push(None);
        probe.regions.file_owners.push(Vec::new());
        for (name, ty) in closure.params.iter().zip(params) {
            let mir_name = probe.fresh_local("probe", ty.scalar_mir_type());
            probe.vars.insert(
                name.clone(),
                VarBinding {
                    mir_name,
                    ty: ty.clone(),
                    is_ptr_to_scalar: false,
                },
            );
        }
        let result = probe.lower_expr(&closure.body, None).map(|v| match v.ty() {
            ResolvedTy::StrLit => ResolvedTy::Str,
            ty => ty,
        });
        let at = probe.regions.at;

        let index = &mut *self.index;
        for key in index.mono_queue.drain(queued..) {
            index.mono_seen.remove(&key.export_name());
        }
        index.closure_instances.retain(|_, instances| {
            instances.entries.retain(|(_, tag)| *tag < first_tag);
            let kept = instances.entries.len();
            instances.recursive.retain(|i| *i < kept);
            kept > 0
        });
        index.tag_chains.retain(|tag, _| *tag < first_tag);
        index.next_closure_tag = first_tag;
        index.tapes.truncate(tapes);
        index.helper_fns.retain(|name, _| helpers.contains(name));
        index.runtime_fns.retain(|name, _| externs.contains(name));
        if result.is_err() {
            self.regions.at = at;
        }
        result
    }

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

    pub(super) fn capture(&self, params: &[String], modes: &[ParamMode], body: &Expr) -> Closure {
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
            modes: modes.to_vec(),
            declared: None,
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
        callee: &Expr,
    ) -> Result<Closure, LowerError> {
        let span = callee.span;
        let tmpl = self
            .index
            .fns
            .get(fn_name)
            .ok_or_else(|| err(format!("unknown callback function `{fn_name}`")))?;
        let mut params = Vec::new();
        let mut modes = Vec::new();
        let mut call_args = Vec::new();
        for (i, p) in tmpl.decl.sig.params.iter().enumerate() {
            if let Param::Named { mode, .. } = p {
                let pname = format!("__fnref_{i}");
                params.push(pname.clone());
                modes.push(*mode);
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
                callee: Box::new(callee.clone()),
                args: call_args,
            },
            span,
        };
        Ok(Closure {
            params,
            modes,
            declared: None,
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
        flow: &mut Vec<regions::Arg>,
        writebacks: &mut Vec<(VarBinding, String)>,
    ) -> Result<(), LowerError> {
        let mut slots = BTreeMap::new();
        let mut idx = 0usize;
        let mut err_out: Option<LowerError> = None;
        for c in closures.values_mut() {
            c.visit_captures_mut(&mut |capture| {
                if err_out.is_some() || capture.ty == ResolvedTy::Unit {
                    return;
                }
                if args.iter().any(|a| {
                    a.mode != ParamMode::In
                        && matches!(&a.expr.kind, ExprKind::Ident(n) if self.vars.get(n).is_some_and(|v| v.mir_name == capture.mir_name))
                }) {
                    err_out = Some(err(CAPTURED_ARGUMENT));
                    return;
                }
                flow.push(self.flow_arg(&capture.mir_name, &capture.ty, true, None));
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
        Ok(())
    }
}
