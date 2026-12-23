use super::*;

impl Engine<'_> {
    pub(super) fn check_machine_range(
        &mut self,
        s: &State,
        n: &LinExpr,
        operand: &Expr,
        span: Span,
    ) -> Option<()> {
        let key = expr_place_key(operand);
        let ty = key
            .as_ref()
            .and_then(|k| s.types.get(k))
            .map_or("i64", String::as_str);
        self.prove(s, &integer_range(n, ty)?, "arithmetic_range", span)
    }

    pub(super) fn eval(&mut self, s: &mut State, e: &Expr) -> Option<LinExpr> {
        let was = std::mem::replace(&mut self.executable, true);
        let result = self.linear(s, e);
        self.executable = was;
        result
    }

    pub(super) fn range(&mut self, s: &mut State, e: &Expr) -> Option<(LinExpr, LinExpr)> {
        if let ExprKind::Binary {
            op: BinOp::Range,
            lhs,
            rhs,
        } = &e.kind
        {
            Some((self.linear(s, lhs)?, self.linear(s, rhs)?))
        } else {
            None
        }
    }

    pub(super) fn formula(&mut self, s: &mut State, e: &Expr) -> Option<Formula> {
        match &e.kind {
            ExprKind::Grouped(x) => self.formula(s, x),
            ExprKind::BoolLit(true) => Some(truth()),
            ExprKind::BoolLit(false) => Some(vec![]),
            ExprKind::Unary {
                op: UnaryOp::Not,
                expr,
            } => negate(&self.formula(s, expr)?),
            ExprKind::Binary {
                op: op @ (BinOp::And | BinOp::Or),
                lhs,
                rhs,
            } => {
                // The right operand is evaluated only on the continuing path.
                let left = self.formula(s, lhs)?;
                let before = s.guards.clone();
                let and = *op == BinOp::And;
                let guard = if and { left.clone() } else { negate(&left)? };
                assume(s, &guard)?;
                let right = self.formula(s, rhs)?;
                s.guards = before;
                if and {
                    dnf_and(&left, &right)
                } else {
                    either(left, right)
                }
            }
            ExprKind::Binary { op, lhs, rhs } => {
                let a = self.linear(s, lhs)?;
                let b = self.linear(s, rhs)?;
                match op {
                    BinOp::Le => le(&a, &b),
                    BinOp::Lt => lt(&a, &b),
                    BinOp::Ge => le(&b, &a),
                    BinOp::Gt => lt(&b, &a),
                    BinOp::Eq => dnf_and(&le(&a, &b)?, &le(&b, &a)?),
                    BinOp::Ne => either(lt(&a, &b)?, lt(&b, &a)?),
                    _ => None,
                }
            }
            _ => None,
        }
    }

    pub(super) fn linear(&mut self, s: &mut State, e: &Expr) -> Option<LinExpr> {
        match &e.kind {
            ExprKind::BoolLit(b) => Some(LinExpr::from_const(i128::from(*b))),
            ExprKind::IntLit(n) => Some(LinExpr::from_const(n.replace('_', "").parse().ok()?)),
            ExprKind::Ident(_) | ExprKind::SelfRef | ExprKind::Field { .. } => {
                let key = expr_place_key(e)?;
                Some(s.env.entry(key).or_insert_with(|| self.fresh()).clone())
            }
            ExprKind::Old(x) => s.env.get(&format!("old__{}", expr_place_key(x)?)).cloned(),
            ExprKind::Grouped(x) => self.linear(s, x),
            ExprKind::Try(x) if self.calls_only && self.depth == 0 => {
                self.linear(s, x)?;
                // Continuing requires success. An opaque Result cannot by
                // itself witness reachability of a failing call later on.
                assume(s, &le(&LinExpr::from_const(1), &self.fresh())?)?;
                Some(self.fresh())
            }
            ExprKind::Unary {
                op: UnaryOp::Neg,
                expr,
            } => self.linear(s, expr)?.neg(),
            ExprKind::Binary { op, lhs, rhs } => {
                let a = self.linear(s, lhs)?;
                let b = self.linear(s, rhs)?;
                let result = match op {
                    BinOp::Add => a.add(&b),
                    BinOp::Sub => a.sub(&b),
                    BinOp::Mul => a.mul(&b),
                    BinOp::Rem if self.calls_only => Some(self.fresh()),
                    BinOp::SubSat
                    | BinOp::AddSat
                    | BinOp::MulSat
                    | BinOp::AddWrap
                    | BinOp::SubWrap
                    | BinOp::MulWrap => Some(self.fresh()),
                    _ => None,
                }?;
                if self.executable
                    && self.checked_arithmetic
                    && matches!(op, BinOp::Add | BinOp::Sub | BinOp::Mul)
                {
                    self.check_machine_range(s, &result, lhs, e.span)?;
                }
                Some(result)
            }
            ExprKind::Bracket { target, items } => {
                let [BracketItem::Expr(index)] = items.as_slice() else {
                    return None;
                };
                let name = expr_place_key(target)?;
                let id = *s.arrays.get(&name)?;
                if s.types
                    .get(&format!("{name}[]"))
                    .is_some_and(|t| matches!(t.as_str(), "f64" | "f32" | "real"))
                {
                    return None;
                }
                let i = self.linear(s, index)?;
                if !self.checking_fact {
                    let len = s.env.get(&format!("{name}__len"))?.clone();
                    self.prove(
                        s,
                        &range(&LinExpr::from_const(0), &i, &len)?,
                        "index_bounds",
                        e.span,
                    )?;
                    self.instantiate(s, &i)?;
                }
                if let Some((_, _, v)) = self.selects.iter().find(|(a, k, _)| *a == id && k == &i) {
                    return Some(v.clone());
                }
                let v = self.fresh();
                if let Some(limits) = s
                    .types
                    .get(&format!("{name}[]"))
                    .and_then(|ty| integer_range(&v, ty))
                {
                    assume(s, &limits)?;
                }
                self.selects.push((id, i, v.clone()));
                Some(v)
            }
            ExprKind::Cast { expr, .. } => {
                self.linear(s, expr)?;
                Some(self.fresh())
            }
            ExprKind::Call { callee, args } => self.call(s, callee, args, e.span),
            _ => None,
        }
    }

    fn instantiate(&mut self, s: &mut State, i: &LinExpr) -> Option<()> {
        for f in s.facts.clone() {
            let inside = range(&f.lo, i, &f.hi)?;
            let mut snapshot = State {
                guards: truth(),
                env: f.env,
                arrays: f.arrays,
                types: f.types,
                ..State::default()
            };
            snapshot.env.insert(f.var, i.clone());
            self.checking_fact = true;
            let executing = std::mem::replace(&mut self.executable, false);
            let body = self.formula(&mut snapshot, &f.body);
            self.executable = executing;
            self.checking_fact = false;
            assume(s, &either(negate(&inside)?, body?)?)?;
        }
        Some(())
    }

    fn call(
        &mut self,
        s: &mut State,
        callee: &Expr,
        args: &[CallArg],
        span: Span,
    ) -> Option<LinExpr> {
        let (target, explicit) = super::specialize::call_target(callee);
        if let ExprKind::Ident(name) = &target.kind {
            if name == "layout_of" {
                let [arg] = args else { return None };
                let n = self.linear(s, &arg.expr)?;
                let ExprKind::Bracket { items, .. } = &callee.kind else {
                    return None;
                };
                let elem = match items.as_slice() {
                    [
                        BracketItem::Type(TypeExpr {
                            kind: TypeKind::Named { path, .. },
                            ..
                        }),
                    ] => path.last_ident(),
                    [
                        BracketItem::Expr(Expr {
                            kind: ExprKind::Ident(n),
                            ..
                        }),
                    ] => n,
                    _ => return None,
                };
                let base = trout_check::layout::layout_of_slice(elem, 0)?;
                let stride = trout_check::layout::layout_of_slice(elem, 1)?.checked_sub(base)?;
                return n
                    .scale(Rat::from_int(stride.into()))?
                    .add(&LinExpr::from_const(base.into()));
            }
            // Output is opaque, but evaluating its arguments can itself require proofs.
            if s.types.get(name).is_some_and(|t| t == "closure")
                || (matches!(name.as_str(), "Ok" | "Err")
                    && !self.has_ens
                    && !self.callees.contains_key(name))
                || (matches!(name.as_str(), "println" | "print")
                    && !self.callees.contains_key(name))
            {
                for arg in args {
                    if arg.mode != ParamMode::In {
                        return None;
                    }
                    self.linear(s, &arg.expr)?;
                }
                return Some(self.fresh());
            }
        }
        if let ExprKind::Field { target: recv, name } = &target.kind
            && args.is_empty()
        {
            let base = expr_place_key(recv)?;
            if name == "remaining" {
                return Some(
                    s.env
                        .entry(format!("{base}__remaining"))
                        .or_insert_with(|| self.fresh())
                        .clone(),
                );
            }
            if name == "freeze" && s.arrays.contains_key(&base) {
                return Some(self.fresh());
            }
        }
        let (name, receiver) = match &target.kind {
            ExprKind::Ident(n) => (n.clone(), None),
            ExprKind::Field { target, name } => {
                let r = expr_place_key(target)?;
                (format!("{}::{name}", s.types.get(&r)?), Some(r))
            }
            _ => return None,
        };
        let f = *self.callees.get(&name)?;
        let concrete = self.substitutions(s, &f.sig, explicit, args)?;
        if self.depth >= 8 || self.checking_fact {
            return None;
        }
        let mut inner = State::default();
        let mut actual = args.iter();
        for p in &f.sig.params {
            match p {
                Param::Receiver { mode, .. }
                    if *mode == ParamMode::In || (*mode == ParamMode::Mut && self.calls_only) =>
                {
                    let r = receiver.as_ref()?;
                    for (key, v) in &s.env {
                        if let Some(rest) = key.strip_prefix(&format!("{r}__")) {
                            inner.env.insert(format!("self__{rest}"), v.clone());
                        }
                    }
                    // Lazily materialize fields referenced for the first time inside this call.
                    for (key, v) in self.receiver_fields(&f.body, r, s) {
                        inner.env.insert(key, v);
                    }
                    if *mode == ParamMode::Mut {
                        // The callee sees the old fields. The caller cannot
                        // continue using those values after a mutable call.
                        let prefix = format!("{r}__");
                        s.env.retain(|k, _| k != r && !k.starts_with(&prefix));
                        self.havoc_arrays(s);
                    }
                }
                Param::Named {
                    name,
                    mode: ParamMode::In,
                    ty,
                    ..
                } => {
                    let arg = actual.next()?;
                    let v = self.linear(s, &arg.expr)?;
                    if let ParamType::Type(TypeExpr {
                        kind: TypeKind::Named { path, .. },
                        ..
                    }) = ty
                    {
                        let name_ty = path.last_ident();
                        inner.types.insert(
                            name.clone(),
                            concrete
                                .get(name_ty)
                                .cloned()
                                .unwrap_or_else(|| name_ty.into()),
                        );
                    }
                    inner.env.insert(name.clone(), v);
                    if let Some(real) = expr_place_key(&arg.expr) {
                        if let Some(id) = s.arrays.get(&real) {
                            if let Some(t) = s.types.get(&format!("{real}[]")) {
                                inner.types.insert(format!("{name}[]"), t.clone());
                            }
                            inner.arrays.insert(name.clone(), *id);
                            inner.env.insert(
                                format!("{name}__len"),
                                s.env.get(&format!("{real}__len"))?.clone(),
                            );
                        }
                        if let Some(t) = s.types.get(&real) {
                            inner.types.insert(name.clone(), t.clone());
                        }
                    }
                    if matches!(ty,ParamType::Type(TypeExpr{kind:TypeKind::Named{path,..},..}) if matches!(path.last_ident(),"f32"|"f64"|"real"))
                    {
                        return None;
                    }
                }
                _ => return None,
            }
        }
        if actual.next().is_some() {
            return None;
        }
        // Argument evaluation can add constraints, including a nested callee's result.
        inner.guards = s.guards.clone();
        inner.facts = s.facts.clone();
        let outer_exec = std::mem::replace(&mut self.executable, false);
        let old = inner.env.clone();
        for c in f
            .sig
            .contracts
            .iter()
            .filter(|c| c.kind == ContractKind::Req)
        {
            let obligation = self.check_clause(&mut inner, &c.expr, "call_precondition")?;
            obligation.span = span;
            obligation.contract_span = Some(c.span);
            if !obligation.status.is_proven()
                && let Some(counterexample) = validate_call(&inner, &c.expr)
            {
                obligation.status = ProofStatus::Refuted { counterexample };
            }
            if !matches!(obligation.status, ProofStatus::Unknown { .. }) {
                obligation.code = "V0101";
            }
            obligation.message = format!(
                "Precondition of `{name}` at call site: {}.",
                obligation.status.tag()
            );
            if !obligation.status.is_proven() {
                // Never assume a failed requirement to justify later calls.
                self.executable = outer_exec;
                return Some(self.fresh());
            }
            self.premise(&mut inner, &c.expr)?;
        }
        // A call may establish its entry conditions without needing a model
        // for an effectful result or a unit-returning body.
        if !f.sig.effects.is_empty() || (self.calls_only && f.sig.ret_type.is_none()) {
            self.executable = outer_exec;
            return self.calls_only.then(|| self.fresh());
        }
        self.depth += 1;
        let paths = self.block(&f.body, vec![inner], true);
        self.depth -= 1;
        let paths = paths?;
        // Preserve concrete results for nested calls instead of introducing a
        // new symbolic equality for a single deterministic return.
        if self.calls_only
            && let [
                State {
                    control: Control::Return(v),
                    guards,
                    ..
                },
            ] = paths.as_slice()
        {
            self.executable = outer_exec;
            s.guards.clone_from(guards);
            return Some(v.clone());
        }
        let result = self.fresh();
        let mut alternatives = vec![];
        for mut path in paths {
            let Control::Return(v) = path.control.clone() else {
                return None;
            };
            if !self.calls_only {
                path.env.insert("ret".into(), v.clone());
                for (k, v) in &old {
                    path.env.insert(format!("old__{k}"), v.clone());
                }
                for c in f
                    .sig
                    .contracts
                    .iter()
                    .filter(|c| c.kind == ContractKind::Ens)
                {
                    self.check_clause(&mut path, &c.expr, "specialized_contract")?;
                }
            }
            assume(&mut path, &dnf_and(&le(&result, &v)?, &le(&v, &result)?)?)?;
            alternatives = either(alternatives, path.guards)?;
        }
        self.executable = outer_exec;
        s.guards = alternatives;
        Some(result)
    }

    fn receiver_fields(
        &mut self,
        body: &Block,
        receiver: &str,
        s: &mut State,
    ) -> Vec<(String, LinExpr)> {
        let mut fields = BTreeSet::new();
        super::exec::visit_block(body, &mut |e| {
            if let Some(k) = expr_place_key(e)
                && k.starts_with("self__")
            {
                fields.insert(k);
            }
        });
        fields
            .into_iter()
            .map(|k| {
                let path = format!("{receiver}{}", &k[4..]);
                let v = s.env.entry(path).or_insert_with(|| self.fresh()).clone();
                (k, v)
            })
            .collect()
    }
}

/// Re-evaluate a concrete call with the independent AST interpreter. A symbolic
/// path could be unreachable, so leave it unknown unless a guard is plainly true.
fn validate_call(s: &State, requirement: &Expr) -> Option<ValidatedCounterexample> {
    if !s.guards.iter().any(|row| {
        row.iter().all(|a| {
            a.lhs
                .as_const()
                .is_some_and(|v| v.is_neg() || (!a.strict && v.is_zero()))
        })
    }) {
        return None;
    }
    let args: BTreeMap<_, _> = s
        .env
        .iter()
        .map(|(name, expr)| {
            let v = expr.as_const()?;
            (v.den == 1).then(|| (name.clone(), v.num))
        })
        .collect::<Option<_>>()?;
    if eval_bool_ast(requirement, &args, &args, None)? {
        return None;
    }
    Some(ValidatedCounterexample {
        validated: true,
        inputs: args.into_iter().map(|(k, v)| (k, v.to_string())).collect(),
        observed: BTreeMap::from([("precondition".into(), "false".into())]),
        expected: BTreeMap::from([("precondition".into(), "true".into())]),
    })
}
