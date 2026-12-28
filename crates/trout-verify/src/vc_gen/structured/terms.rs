use super::*;

impl State {
    pub(super) fn call_name(&self, target: &Expr) -> Option<String> {
        let name = direct_call_name(target)?;
        Some(self.callbacks.get(&name).cloned().unwrap_or(name))
    }
}

impl Engine<'_> {
    pub(super) fn has_method(&self, s: &State, recv: &Expr, name: &str) -> bool {
        expr_place_key(recv)
            .and_then(|r| s.types.get(&r))
            .is_some_and(|ty| self.callees.methods.contains_key(&format!("{ty}::{name}")))
    }

    pub(super) fn check_machine_range(
        &mut self,
        s: &State,
        n: &LinExpr,
        operand: &Expr,
        span: Span,
    ) -> Option<()> {
        if !self.checked_arithmetic {
            return Some(());
        }
        let key = expr_place_key(operand);
        let ty = key
            .as_ref()
            .and_then(|k| s.types.get(k))
            .map_or("i64", String::as_str);
        let max_dnf = self.budget.max_dnf_clauses;
        self.prove(s, &integer_range(n, ty, max_dnf)?, "arithmetic_range", span)?;
        self.replay_arithmetic(ty, span)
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
        let max_dnf = self.budget.max_dnf_clauses;
        match &e.kind {
            ExprKind::Grouped(x) => self.formula(s, x),
            ExprKind::BoolLit(true) => Some(truth()),
            ExprKind::BoolLit(false) => Some(vec![]),
            ExprKind::Unary {
                op: UnaryOp::Not,
                expr,
            } => {
                let inner = self.formula(s, expr)?;
                let Some(n) = negate(&inner, max_dnf) else {
                    self.record_path_budget(e.span);
                    return None;
                };
                Some(n)
            }
            ExprKind::Binary {
                op: op @ (BinOp::And | BinOp::Or),
                lhs,
                rhs,
            } => {
                // The right operand is evaluated only on the continuing path.
                let left = self.formula(s, lhs)?;
                let before = s.guards.clone();
                let and = *op == BinOp::And;
                let guard = if and {
                    left.clone()
                } else {
                    let Some(n) = negate(&left, max_dnf) else {
                        self.record_path_budget(e.span);
                        return None;
                    };
                    n
                };
                self.assume_guarded(s, &guard, e.span)?;
                let right = self.formula(s, rhs)?;
                s.guards = before;
                let combined = if and {
                    dnf_and(&left, &right, max_dnf)
                } else {
                    either(left, right, max_dnf)
                };
                if combined.is_none() {
                    self.record_path_budget(e.span);
                }
                combined
            }
            ExprKind::Binary { op, lhs, rhs } => {
                let a = self.linear(s, lhs)?;
                let b = self.linear(s, rhs)?;
                let comparison = match op {
                    BinOp::Le => le(&a, &b),
                    BinOp::Lt => lt(&a, &b),
                    BinOp::Ge => le(&b, &a),
                    BinOp::Gt => lt(&b, &a),
                    BinOp::Eq => dnf_and(&le(&a, &b)?, &le(&b, &a)?, max_dnf),
                    BinOp::Ne => either(lt(&a, &b)?, lt(&b, &a)?, max_dnf),
                    _ => None,
                }?;
                if let ExprKind::Call { callee, .. } = &unwrap_grouped(rhs).kind
                    && let ExprKind::Bracket { target, items } = &callee.kind
                    && matches!(&target.kind, ExprKind::Ident(n) if n == "layout_of")
                {
                    return dnf_and(
                        &comparison,
                        &super::pool::valid_layout(items, &b, max_dnf)?,
                        max_dnf,
                    );
                }
                Some(comparison)
            }
            _ => None,
        }
    }

    pub(super) fn check_index_bounds(
        &mut self,
        s: &mut State,
        target: &Expr,
        index: &Expr,
        span: Span,
    ) -> Option<(String, usize, LinExpr)> {
        let max_dnf = self.budget.max_dnf_clauses;
        let name = expr_place_key(target)?;
        let id = *s.arrays.get(&name)?;
        if let Some(elem_ty) = s.types.get(&format!("{name}[]")).cloned()
            && matches!(elem_ty.as_str(), "f64" | "f32" | "real")
        {
            self.record_abort(
                UnknownReason::UnsupportedTheory,
                format!(
                    "floating-point slice `{name}` (`{elem_ty}`) is outside the Tier 0 integer verifier fragment; use fixed-point integer columns or isolate under `@unverified`"
                ),
                span,
            );
            return None;
        }
        let i = self.linear(s, index)?;
        if !self.checking_fact {
            let len = s.env.get(&format!("{name}.len"))?.clone();
            let bounds = range(&LinExpr::from_const(0), &i, &len, max_dnf)?;
            self.prove(s, &bounds, "index_bounds", span)?;
            if self.model.is_some()
                && s.concrete_path()
                && let (Some(index), Some(size)) = (i.as_const(), len.as_const())
                && index.den == 1
                && size.den == 1
                && size.num >= 0
                && !(I256::ZERO..size.num).contains(&index.num)
            {
                let ob = self.obligations.last_mut()?;
                ob.code = "V0101";
                ob.message = format!(
                    "Index {} is outside a sequence of length {}.",
                    index.num, size.num
                );
                ob.status = ProofStatus::Refuted {
                    counterexample: ValidatedCounterexample {
                        validated: true,
                        inputs: BTreeMap::from([(format!("{name}.len"), size.num.to_string())]),
                        observed: BTreeMap::from([("index".into(), index.num.to_string())]),
                        expected: BTreeMap::from([("index".into(), format!("0..{}", size.num))]),
                    },
                };
            }
            self.instantiate(s, &i, span)?;
        }
        Some((name, id, i))
    }

    pub(super) fn linear(&mut self, s: &mut State, e: &Expr) -> Option<LinExpr> {
        let max_dnf = self.budget.max_dnf_clauses;
        match &e.kind {
            ExprKind::BoolLit(b) => Some(LinExpr::from_const(i128::from(*b))),
            ExprKind::IntLit(n) => Some(LinExpr::from_i256(I256::parse_trout_int(n)?)),
            ExprKind::Path(p) => Some(LinExpr::from_i256(int_const_path(p)?)),
            ExprKind::Ident(_) | ExprKind::SelfRef | ExprKind::Field { .. } => {
                if let ExprKind::Field { target, .. } = &e.kind
                    && matches!(unwrap_grouped(target).kind, ExprKind::Bracket { .. })
                {
                    self.record_abort(
                        UnknownReason::UnsupportedTheory,
                        "struct-element slice field access (`slice[i].field`) is outside the Tier 0 integer verifier fragment; prefer Structure-of-Arrays integer slices (`Slice[i64]`/`Slice[i32]`)",
                        e.span,
                    );
                    return None;
                }
                let key = expr_place_key(e)?;
                Some(s.env.entry(key).or_insert_with(|| self.fresh()).clone())
            }
            ExprKind::Old(x) => s.env.get(&format!("old.{}", expr_place_key(x)?)).cloned(),
            ExprKind::Grouped(x) => self.linear(s, x),
            ExprKind::Tuple(values) if self.calls_only => {
                for value in values {
                    self.linear(s, value)?;
                }
                Some(self.fresh())
            }
            ExprKind::Try(x) if self.calls_only && self.depth == 0 => {
                self.linear(s, x)?;
                // Continuing requires success. An opaque Result cannot by
                // itself witness reachability of a failing call later on.
                let fresh = self.fresh();
                self.assume_guarded(s, &le(&LinExpr::from_const(1), &fresh)?, e.span)?;
                Some(self.fresh())
            }
            ExprKind::Unary {
                op: UnaryOp::Neg,
                expr,
            } => {
                let result = self.linear(s, expr)?.neg()?;
                if self.executable {
                    self.check_machine_range(s, &result, expr, e.span)?;
                }
                Some(result)
            }
            ExprKind::Unary {
                op: UnaryOp::BitNot,
                expr,
            } => {
                let v = self.linear(s, expr)?;
                let ty = self.operand_type(s, expr);
                let mask = match ty.as_deref() {
                    Some("u8") => Some(I256::from_i128(0xFF)),
                    Some("u16") => Some(I256::from_i128(0xFFFF)),
                    Some("u32") => Some(I256::from_i128(0xFFFF_FFFF)),
                    Some("u64" | "usize") => Some(I256::from_u128(u64::MAX.into())),
                    Some("u128") => Some(I256::from_u128(u128::MAX)),
                    _ => None,
                };
                if let Some(m) = mask {
                    if let Some(c) = v.as_const()
                        && c.den == 1
                        && !c.num.is_neg()
                        && c.num <= m
                    {
                        return Some(LinExpr::from_i256(m.checked_sub(c.num)?));
                    }
                    let res = self.fresh();
                    self.assume_guarded(s, &le(&LinExpr::from_const(0), &res)?, e.span)?;
                    self.assume_guarded(s, &le(&res, &LinExpr::from_i256(m))?, e.span)?;
                    return Some(res);
                }
                if matches!(
                    ty.as_deref(),
                    Some("i8" | "i16" | "i32" | "i64" | "i128" | "isize")
                ) && let Some(c) = v.as_const()
                    && c.den == 1
                    && let Ok(n) = i128::try_from(c.num)
                {
                    return Some(LinExpr::from_const(!n));
                }
                Some(self.fresh())
            }
            ExprKind::Binary { op, lhs, rhs } => {
                let a = self.linear(s, lhs)?;
                let b = self.linear(s, rhs)?;
                let result = match op {
                    BinOp::Add => a.add(&b),
                    BinOp::Sub => a.sub(&b),
                    BinOp::Mul => a.mul(&b),
                    BinOp::Div | BinOp::Rem if self.executable && b.as_const().is_some() => {
                        let divisor = b.as_const()?;
                        if divisor.den != 1 {
                            return None;
                        }
                        if divisor.is_zero() {
                            self.zero_divisor(s, e.span)?;
                            return Some(self.fresh());
                        }
                        self.divide(s, &a, divisor.num, *op, e.span)
                    }
                    BinOp::Rem if self.calls_only => Some(self.fresh()),
                    BinOp::BitAnd => {
                        if let (Some(ca), Some(cb)) = (a.as_const(), b.as_const())
                            && ca.den == 1
                            && cb.den == 1
                        {
                            if let (Ok(la), Ok(lb)) =
                                (i128::try_from(ca.num), i128::try_from(cb.num))
                            {
                                Some(LinExpr::from_const(la & lb))
                            } else if let (Ok(la), Ok(lb)) =
                                (u128::try_from(ca.num), u128::try_from(cb.num))
                            {
                                Some(LinExpr::from_i256(I256::from_u128(la & lb)))
                            } else {
                                Some(self.fresh())
                            }
                        } else {
                            let res = self.fresh();
                            let max_u128 = I256::from_u128(u128::MAX);
                            for c in [a.as_const(), b.as_const()].into_iter().flatten() {
                                if c.den == 1 && !c.num.is_neg() && c.num <= max_u128 {
                                    self.assume_guarded(
                                        s,
                                        &le(&LinExpr::from_const(0), &res)?,
                                        e.span,
                                    )?;
                                    self.assume_guarded(
                                        s,
                                        &le(&res, &LinExpr::from_i256(c.num))?,
                                        e.span,
                                    )?;
                                }
                            }
                            Some(res)
                        }
                    }
                    BinOp::BitOr | BinOp::BitXor => {
                        if let (Some(ca), Some(cb)) = (a.as_const(), b.as_const())
                            && ca.den == 1
                            && cb.den == 1
                        {
                            if let (Ok(la), Ok(lb)) =
                                (i128::try_from(ca.num), i128::try_from(cb.num))
                            {
                                let v = if *op == BinOp::BitOr {
                                    la | lb
                                } else {
                                    la ^ lb
                                };
                                Some(LinExpr::from_const(v))
                            } else if let (Ok(la), Ok(lb)) =
                                (u128::try_from(ca.num), u128::try_from(cb.num))
                            {
                                let v = if *op == BinOp::BitOr {
                                    la | lb
                                } else {
                                    la ^ lb
                                };
                                Some(LinExpr::from_i256(I256::from_u128(v)))
                            } else {
                                Some(self.fresh())
                            }
                        } else {
                            Some(self.fresh())
                        }
                    }
                    BinOp::Shl | BinOp::Shr => Some(self.fresh()),
                    BinOp::SubSat
                    | BinOp::AddSat
                    | BinOp::MulSat
                    | BinOp::AddWrap
                    | BinOp::SubWrap
                    | BinOp::MulWrap => Some(self.fresh()),
                    _ => None,
                }?;
                if self.executable
                    && matches!(op, BinOp::Add | BinOp::Sub | BinOp::Mul | BinOp::Div)
                {
                    self.check_machine_range(s, &result, lhs, e.span)?;
                }
                Some(result)
            }
            ExprKind::Bracket { target, items } => {
                let [BracketItem::Expr(index)] = items.as_slice() else {
                    return None;
                };
                let (name, id, i) = self.check_index_bounds(s, target, index, e.span)?;
                if let Some((_, _, v)) = self.selects.iter().find(|(a, k, _)| *a == id && k == &i) {
                    return Some(v.clone());
                }
                let v = self.fresh();
                if let Some(limits) = s
                    .types
                    .get(&format!("{name}[]"))
                    .and_then(|ty| integer_range(&v, ty, max_dnf))
                {
                    self.assume_guarded(s, &limits, e.span)?;
                }
                self.selects.push((id, i, v.clone()));
                Some(v)
            }
            ExprKind::Cast { expr, ty } => {
                let value = self.linear(s, expr)?;
                if let TypeKind::Named { path, .. } = &ty.kind
                    && let Some((lo, hi)) = integer_limits(path.last_ident())
                    && let Some(from) = self
                        .operand_type(s, expr)
                        .as_deref()
                        .and_then(integer_limits)
                    && ((lo <= from.0 && from.1 <= hi)
                        || value.as_const().is_some_and(|v| {
                            v.den == 1
                                && (lo..=hi).contains(&v.num)
                                && (from.0..=from.1).contains(&v.num)
                        }))
                {
                    return Some(value);
                }
                Some(self.fresh())
            }
            ExprKind::Call { callee, args } => self.call(s, callee, args, e.span, false),
            _ => None,
        }
    }

    /// Integer division truncates toward zero. For a positive divisor d,
    /// x = d*q + r and the remainder has the sign of x, with |r| < d.
    fn divide(
        &mut self,
        s: &mut State,
        x: &LinExpr,
        divisor: I256,
        op: BinOp,
        span: Span,
    ) -> Option<LinExpr> {
        let max_dnf = self.budget.max_dnf_clauses;
        if let Some(v) = x.as_const() {
            if v.den != 1 {
                return None;
            }
            let value = if op == BinOp::Div {
                v.num.checked_div(divisor)?
            } else {
                v.num.checked_rem(divisor)?
            };
            return Some(LinExpr::from_i256(value));
        }
        let d = divisor.abs();
        let q = self.fresh();
        let r = x.sub(&q.scale(Rat::from_i256(d))?)?;
        let zero = LinExpr::from_const(0);
        let bound = LinExpr::from_i256(d);
        let positive = dnf_and(&le(&zero, x)?, &range(&zero, &r, &bound, max_dnf)?, max_dnf)?;
        let negative = dnf_and(
            &lt(x, &zero)?,
            &range(&zero, &r.neg()?, &bound, max_dnf)?,
            max_dnf,
        )?;
        let Some(combined) = either(positive, negative, max_dnf) else {
            self.record_path_budget(span);
            return None;
        };
        self.assume_guarded(s, &combined, span)?;
        if op == BinOp::Rem {
            Some(r)
        } else if divisor.is_neg() {
            q.neg()
        } else {
            Some(q)
        }
    }

    fn instantiate(&mut self, s: &mut State, i: &LinExpr, span: Span) -> Option<()> {
        let max_dnf = self.budget.max_dnf_clauses;
        for f in s.facts.clone() {
            let inside = range(&f.lo, i, &f.hi, max_dnf)?;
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
            let Some(neg_inside) = negate(&inside, max_dnf) else {
                self.record_path_budget(span);
                return None;
            };
            let Some(imp) = either(neg_inside, body?, max_dnf) else {
                self.record_path_budget(span);
                return None;
            };
            self.assume_guarded(s, &imp, span)?;
        }
        Some(())
    }

    pub(super) fn discard(&mut self, s: &mut State, expr: &Expr) -> Option<()> {
        if let ExprKind::Call { callee, args } = &expr.kind {
            let was = std::mem::replace(&mut self.executable, true);
            self.call(s, callee, args, expr.span, true)?;
            self.executable = was;
        } else {
            self.eval(s, expr)?;
        }
        Some(())
    }

    fn call(
        &mut self,
        s: &mut State,
        callee: &Expr,
        args: &[CallArg],
        span: Span,
        discarded: bool,
    ) -> Option<LinExpr> {
        let (target, explicit) = super::specialize::call_target(callee);
        if let ExprKind::Ident(name) = &target.kind
            && !s.callbacks.contains_key(name)
        {
            if name == "layout_of" && self.callees.get(name).is_none() {
                let [arg] = args else { return None };
                let n = self.linear(s, &arg.expr)?;
                let ExprKind::Bracket { items, .. } = &callee.kind else {
                    return None;
                };
                return super::pool::layout(items, &n);
            }
            // Output is opaque, but evaluating its arguments can itself require proofs.
            if s.types.get(name).is_some_and(|t| t == "closure")
                || (matches!(name.as_str(), "Ok" | "Err")
                    && !self.has_ens
                    && self.callees.get(name).is_none())
                || (matches!(name.as_str(), "println" | "print")
                    && self.callees.get(name).is_none())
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
            && let Some(base) = expr_place_key(recv)
            && !self.has_method(s, recv, name)
        {
            if name == "remaining" {
                return s.pools.get(&base).cloned();
            }
            if name == "freeze" && s.arrays.contains_key(&base) {
                return Some(self.fresh());
            }
        }
        let (name, receiver) = match &target.kind {
            ExprKind::Field { target, name } => {
                let target = unwrap_grouped(target);
                let r = if matches!(target.kind, ExprKind::StructLit { .. }) {
                    self.serial += 1;
                    let key = format!("@receiver{}", self.serial);
                    self.binding(s, &key, target)?;
                    key
                } else {
                    expr_place_key(target)?
                };
                (format!("{}::{name}", s.types.get(&r)?), Some(r))
            }
            _ => (self.known_function(s, target)?, None),
        };
        let f = if receiver.is_some() {
            *self.callees.methods.get(&name)?
        } else {
            *self.callees.get(&name)?
        };
        let concrete = self.substitutions(s, f.sig, explicit, args)?;
        if self.depth >= 8 || self.checking_fact {
            return None;
        }
        let mut inner = State::default();
        let mut mutable_receiver = None;
        let mut actual = args.iter();
        for p in &f.sig.params {
            match p {
                Param::Receiver { mode, .. } if matches!(mode, ParamMode::In | ParamMode::Mut) => {
                    let r = receiver.as_ref()?;
                    for (key, v) in &s.env {
                        if let Some(rest) = key.strip_prefix(&format!("{r}.")) {
                            inner.env.insert(format!("self.{rest}"), v.clone());
                            if let Some(ty) = s.types.get(key) {
                                inner.types.insert(format!("self.{rest}"), ty.clone());
                            }
                        }
                    }
                    // Lazily materialize fields referenced for the first time inside this call.
                    for (key, v) in self.receiver_fields(f.body?, r, s) {
                        inner.env.insert(key, v);
                    }
                    if *mode == ParamMode::Mut {
                        // The callee sees the old fields. The caller cannot
                        // continue using those values after a mutable call.
                        mutable_receiver = Some(r);
                        let prefix = format!("{r}.");
                        s.env.retain(|k, _| k != r && !k.starts_with(&prefix));
                        self.havoc_arrays(s);
                    }
                }
                Param::Named {
                    name,
                    ty: ParamType::StackPool,
                    mode,
                    ..
                } => {
                    let pool = expr_place_key(&actual.next()?.expr)?;
                    inner
                        .pools
                        .insert(name.clone(), s.pools.get(&pool)?.clone());
                    if *mode == ParamMode::Mut {
                        // The callee may consume an unknown amount of space.
                        s.pools.insert(pool, self.fresh());
                    }
                }
                Param::Named {
                    name,
                    mode: ParamMode::In,
                    ty,
                    ..
                } => {
                    let arg = actual.next()?;
                    if matches!(
                        ty,
                        ParamType::Type(TypeExpr {
                            kind: TypeKind::Fn { .. },
                            ..
                        })
                    ) {
                        let callback = self.known_function(s, &arg.expr)?;
                        inner.callbacks.insert(name.clone(), callback);
                        continue;
                    }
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
                                format!("{name}.len"),
                                s.env.get(&format!("{real}.len"))?.clone(),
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
        for c in f.requirements() {
            self.check_clause(&mut inner, &c.expr, "call_precondition")?;
            let failure = self.model.as_ref().and_then(|_| {
                validate_call(&inner, f).or_else(|| {
                    self.replay_call(span, &name, &c.expr)
                        .map(|ce| (c.span, ce))
                })
            });
            let obligation = self.obligations.last_mut()?;
            obligation.span = span;
            obligation.contract_span = Some(c.span);
            if let Some((clause, counterexample)) = failure {
                obligation.contract_span = Some(clause);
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
        // In a calls-only pass a discarded result normally needs no body.
        // Propagate concrete receiver updates when a later call can use them.
        let concrete_update =
            mutable_receiver.is_some() && inner.env.values().all(|v| v.as_const().is_some());
        let opaque = !f.sig.effects.is_empty()
            || (self.calls_only && !concrete_update && (discarded || f.sig.ret_type.is_none()));
        if f.body.is_none() || (opaque && inner.callbacks.is_empty()) {
            self.executable = outer_exec;
            // A callback's contract must be checked at each invocation in the body.
            return (self.calls_only && inner.callbacks.is_empty()).then(|| self.fresh());
        }
        // The callee body executes with machine-typed parameters, including
        // when the caller supplied an otherwise unconstrained struct field.
        let max_dnf = self.budget.max_dnf_clauses;
        for (arg, ty) in &inner.types {
            if let Some(value) = inner.env.get(arg)
                && let Some(r) = integer_range(value, ty, max_dnf)
            {
                let Some(next_g) = dnf_and(&inner.guards, &r, max_dnf) else {
                    self.record_path_budget(span);
                    return None;
                };
                inner.guards = next_g;
            }
        }
        self.depth += 1;
        let paths = self.block(f.body?, vec![inner], true);
        self.depth -= 1;
        let paths = paths?;
        if opaque {
            self.executable = outer_exec;
            return self.calls_only.then(|| self.fresh());
        }
        // A unique exit carries the receiver's updated fields. Keep them
        // forgotten when the callee has multiple possible exit states.
        if let (Some(receiver), [path]) = (mutable_receiver, paths.as_slice()) {
            for (key, value) in &path.env {
                if let Some(field) = key.strip_prefix("self.") {
                    s.env.insert(format!("{receiver}.{field}"), value.clone());
                }
            }
            if discarded && matches!(path.control, Control::Next) {
                self.executable = outer_exec;
                return Some(self.fresh());
            }
        }
        let single_exit = paths.len() == 1;
        let result = self.fresh();
        let mut alternatives = vec![];
        for mut path in paths {
            let Control::Return(v) = path.control.clone() else {
                return None;
            };
            if !self.calls_only {
                path.env.insert("ret".into(), v.clone());
                for (k, v) in &old {
                    path.env.insert(format!("old.{k}"), v.clone());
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
            // Keep the actual result when there is no branch to merge.
            if single_exit {
                self.executable = outer_exec;
                s.guards = path.guards;
                return Some(v);
            }
            let eq_f = dnf_and(&le(&result, &v)?, &le(&v, &result)?, max_dnf)?;
            self.assume_guarded(&mut path, &eq_f, span)?;
            let Some(next_alt) = either(alternatives, path.guards, max_dnf) else {
                self.record_path_budget(span);
                return None;
            };
            alternatives = next_alt;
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
                && k.starts_with("self.")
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
fn validate_call(s: &State, f: Callee<'_>) -> Option<(Span, ValidatedCounterexample)> {
    let mut args: BTreeMap<_, _> = s
        .env
        .iter()
        .filter_map(|(name, expr)| {
            let v = expr.as_const()?;
            (v.den == 1).then(|| (name.clone(), v.num))
        })
        .collect();
    for (name, value) in &s.pools {
        if let Some(v) = value.as_const()
            && v.den == 1
        {
            args.insert(format!("{name}.remaining"), v.num);
        }
    }
    if !s.concrete_path() {
        // A bounded slice may have any length allowed by the caller. Try the
        // declared upper bound, but only if it satisfies a complete path.
        let limit = crate::extract_req_facts(&f.sig.contracts).max_len?;
        let (name, len) = s.slice_witness(limit)?;
        args.insert(name, I256::from_i128(len));
    }
    let failed = f
        .requirements()
        .find(|c| eval_bool_ast(&c.expr, &args, &args, None) == Some(false))?;
    Some((
        failed.span,
        ValidatedCounterexample {
            validated: true,
            inputs: args.into_iter().map(|(k, v)| (k, v.to_string())).collect(),
            observed: BTreeMap::from([("precondition".into(), "false".into())]),
            expected: BTreeMap::from([("precondition".into(), "true".into())]),
        },
    ))
}
