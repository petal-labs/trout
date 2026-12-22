use super::*;

pub(super) fn visit_block(block: &Block, f: &mut impl FnMut(&Expr)) {
    for stmt in &block.stmts {
        match &stmt.kind {
            StmtKind::Let { value, .. } | StmtKind::Pool { value, .. } | StmtKind::Expr(value) => {
                visit(value, f)
            }
            StmtKind::Assign { target, value, .. } => {
                visit(target, f);
                visit(value, f);
            }
        }
    }
    if let Some(t) = &block.tail {
        visit(t, f);
    }
}

fn visit(e: &Expr, f: &mut impl FnMut(&Expr)) {
    f(e);
    match &e.kind {
        ExprKind::While { cond, body, .. } => {
            visit(cond, f);
            visit_block(body, f);
        }
        ExprKind::For { iter, body, .. } => {
            visit(iter, f);
            visit_block(body, f);
        }
        ExprKind::If {
            cond,
            then_branch,
            else_branch,
        } => {
            visit(cond, f);
            visit_block(then_branch, f);
            if let Some(b) = else_branch {
                visit(b, f);
            }
        }
        ExprKind::Block(b) => visit_block(b, f),
        ExprKind::Binary { lhs, rhs, .. } => {
            visit(lhs, f);
            visit(rhs, f);
        }
        ExprKind::Grouped(x)
        | ExprKind::Return(Some(x))
        | ExprKind::Unary { expr: x, .. }
        | ExprKind::Field { target: x, .. } => visit(x, f),
        ExprKind::Call { callee, args } => {
            // Brackets in the callee position specialize a function. Only the
            // receiver can contain executable indexing here.
            match &callee.kind {
                ExprKind::Bracket { target, .. } => visit(target, f),
                _ => visit(callee, f),
            }
            for a in args {
                visit(&a.expr, f);
            }
        }
        ExprKind::Bracket { target, items } => {
            visit(target, f);
            for it in items {
                if let BracketItem::Expr(x) = it {
                    visit(x, f);
                }
            }
        }
        _ => {}
    }
}

pub(super) fn applies(sig: &FnSig, decl: &FnDecl, callees: &BTreeMap<String, &FnDecl>) -> bool {
    let mut needs = false;
    let mut index = false;
    visit_block(&decl.body, &mut |e| match &e.kind {
        ExprKind::For { contracts, .. } | ExprKind::While { contracts, .. } => {
            needs |=
                !contracts.is_empty() || sig.contracts.iter().any(|c| c.kind == ContractKind::Ens)
        }
        ExprKind::Bracket { .. } => index = true,
        ExprKind::Call { callee, .. } => match &callee.kind {
            ExprKind::Bracket { target, .. } => {
                needs |= match &target.kind {
                    ExprKind::Ident(n) => callees
                        .get(n)
                        .is_some_and(|f| !f.sig.generics.is_empty() && !f.sig.contracts.is_empty()),
                    ExprKind::Field { name, .. } => callees.values().any(|f| {
                        f.sig.name == *name
                            && !f.sig.generics.is_empty()
                            && !f.sig.contracts.is_empty()
                    }),
                    _ => false,
                }
            }
            ExprKind::Ident(n) => {
                needs |= callees
                    .get(n)
                    .is_some_and(|f| !f.sig.generics.is_empty() && !f.sig.contracts.is_empty())
            }
            ExprKind::Field { name, .. } => {
                needs |= callees.values().any(|f| {
                    f.sig.name == *name && !f.sig.generics.is_empty() && !f.sig.contracts.is_empty()
                })
            }
            _ => {}
        },
        _ => {}
    });
    for c in &sig.contracts {
        visit(&c.expr, &mut |e| {
            if matches!(e.kind, ExprKind::Bracket { .. }) {
                index = true;
            }
        });
    }
    needs || sig.contracts.iter().any(|c|matches!(c.expr.kind,ExprKind::Quant{..}))
        || index && sig.params.iter().any(|p|matches!(p,Param::Named{ty:ParamType::Type(t),..} if matches!(&t.kind,TypeKind::Array{..}) || matches!(&t.kind,TypeKind::Named{path,..} if path.last_ident()=="Slice"||path.last_ident()=="MutSlice")))
}

impl Engine<'_> {
    pub(super) fn block(
        &mut self,
        b: &Block,
        mut paths: Vec<State>,
        returns: bool,
    ) -> Option<Vec<State>> {
        let mut locals = BTreeSet::new();
        for st in &b.stmts {
            let mut out = vec![];
            for mut s in paths {
                if !matches!(s.control, Control::Next) {
                    out.push(s);
                    continue;
                }
                match &st.kind {
                    StmtKind::Expr(e) => out.extend(self.step(s, e, false)?),
                    StmtKind::Let {
                        pattern, value, ty, ..
                    } => {
                        if let Pattern::Ident(n, _) | Pattern::MutIdent(n, _) = pattern {
                            // Shadowing needs a distinct lexical environment on this path.
                            if s.env.contains_key(n) {
                                return None;
                            }
                            let inferred = ty
                                .as_ref()
                                .and_then(|t| match &t.kind {
                                    TypeKind::Named { path, .. } => {
                                        Some(path.last_ident().to_owned())
                                    }
                                    _ => None,
                                })
                                .or_else(|| self.operand_type(&s, value));
                            let v = self.binding(&mut s, n, value)?;
                            if let Some(t) = inferred {
                                s.types.insert(n.clone(), t);
                            }
                            s.env.insert(n.clone(), v);
                            locals.insert(n.clone());
                        } else if matches!(pattern, Pattern::Wildcard(_)) {
                            self.linear(&mut s, value)?;
                        } else {
                            return None;
                        }
                        out.push(s);
                    }
                    StmtKind::Assign { target, op, value } => {
                        let rhs = self.eval(&mut s, value)?;
                        if let ExprKind::Bracket { target: array, .. } = &target.kind {
                            self.linear(&mut s, target)?;
                            let _ = expr_place_key(array)?;
                            self.havoc_arrays(&mut s);
                        } else {
                            let name = expr_place_key(target)?;
                            let v = match op {
                                AssignOp::Eq => rhs,
                                AssignOp::PlusEq => self.linear(&mut s, target)?.add(&rhs)?,
                                AssignOp::MinusEq => self.linear(&mut s, target)?.sub(&rhs)?,
                                AssignOp::StarEq => self.linear(&mut s, target)?.mul(&rhs)?,
                                _ => return None,
                            };
                            if *op != AssignOp::Eq && self.checked_arithmetic {
                                self.check_machine_range(&s, &v, target, value.span)?;
                            }
                            let prefix = format!("{name}__");
                            s.env.retain(|key, _| !key.starts_with(&prefix));
                            if s.arrays.contains_key(&name) {
                                return None;
                            }
                            s.env.insert(name, v);
                        }
                        out.push(s);
                    }
                    _ => return None,
                }
            }
            if out.len() > MAX_PATHS {
                return None;
            }
            paths = out;
        }
        if let Some(t) = &b.tail {
            let mut out = vec![];
            for s in paths {
                out.extend(self.step(s, t, returns)?);
            }
            paths = out;
        }
        for s in &mut paths {
            for n in &locals {
                s.env.remove(n);
                s.types.remove(n);
                s.arrays.remove(n);
                s.types.remove(&format!("{n}[]"));
                s.env.remove(&format!("{n}__len"));
            }
        }
        Some(paths)
    }

    fn binding(&mut self, s: &mut State, name: &str, value: &Expr) -> Option<LinExpr> {
        let inner = if let ExprKind::Try(e) = &value.kind {
            e.as_ref()
        } else {
            value
        };
        if let ExprKind::Closure { .. } = &inner.kind {
            s.types.insert(name.into(), "closure".into());
            return Some(self.fresh());
        }
        if let ExprKind::Call { callee, args } = &inner.kind {
            let target = match &callee.kind {
                ExprKind::Bracket { target, .. } => target.as_ref(),
                _ => callee,
            };
            if let ExprKind::Field { name: method, .. } = &target.kind
                && matches!(method.as_str(), "alloc_slice" | "try_alloc_slice")
            {
                let len = self.linear(s, &args.first()?.expr)?;
                self.linear(s, &args.get(1)?.expr)?;
                // The continuing arm of a fallible allocation owns precisely len elements.
                // An early Err must still establish any postcondition.
                if matches!(value.kind, ExprKind::Try(_)) && self.has_ens {
                    return None;
                }
                assume(s, &le(&LinExpr::from_const(0), &len)?)?;
                s.env.insert(format!("{name}__len"), len);
                self.serial += 1;
                s.arrays.insert(name.into(), self.serial);
                return Some(self.fresh());
            }
        }
        self.eval(s, value)
    }

    fn step(&mut self, mut s: State, e: &Expr, returns: bool) -> Option<Vec<State>> {
        if !matches!(s.control, Control::Next) {
            return Some(vec![s]);
        }
        match &e.kind {
            ExprKind::While {
                cond,
                contracts,
                body,
            } => self.induct(s, Some(cond), None, contracts, body, e.span),
            ExprKind::For {
                var,
                iter,
                contracts,
                body,
            } => {
                let (lo, hi) = self.range(&mut s, iter)?;
                s.env.insert(var.clone(), lo.clone());
                s.types.insert(var.clone(), "i64".into());
                let mut empty = s.clone();
                assume(&mut empty, &le(&hi, &lo)?)?;
                for inv in contracts.iter().filter(|c| c.kind == ContractKind::Inv) {
                    self.check_clause(&mut empty, &inv.expr, "loop_initiation")?;
                }
                assume(&mut s, &lt(&lo, &hi)?)?;
                let mut paths =
                    self.induct(s, None, Some((var, lo, hi)), contracts, body, e.span)?;
                paths.push(empty);
                for st in &mut paths {
                    st.env.remove(var);
                    st.types.remove(var);
                }
                Some(paths)
            }
            ExprKind::Block(b) => self.block(b, vec![s], returns),
            ExprKind::If {
                cond,
                then_branch,
                else_branch,
            } => {
                let f = self.formula(&mut s, cond)?;
                let mut yes = s.clone();
                assume(&mut yes, &f)?;
                let mut out = self.block(then_branch, vec![yes], returns)?;
                assume(&mut s, &negate(&f)?)?;
                if let Some(b) = else_branch {
                    out.extend(self.step(s, b, returns)?);
                } else {
                    out.push(s);
                }
                Some(out)
            }
            ExprKind::Return(v) => {
                s.control = Control::Return(if let Some(x) = v {
                    self.eval(&mut s, x)?
                } else {
                    LinExpr::from_const(0)
                });
                Some(vec![s])
            }
            ExprKind::Break => {
                s.control = Control::Break;
                Some(vec![s])
            }
            ExprKind::Continue => {
                s.control = Control::Continue;
                Some(vec![s])
            }
            _ => {
                let v = self.eval(&mut s, e)?;
                if returns {
                    s.control = Control::Return(v);
                }
                Some(vec![s])
            }
        }
    }

    fn havoc_arrays(&mut self, s: &mut State) {
        for version in s.arrays.values_mut() {
            self.serial += 1;
            *version = self.serial;
        }
    }

    fn induct(
        &mut self,
        mut s: State,
        cond: Option<&Expr>,
        interval: Option<(&String, LinExpr, LinExpr)>,
        contracts: &[ContractClause],
        body: &Block,
        span: Span,
    ) -> Option<Vec<State>> {
        let inv: Vec<_> = contracts
            .iter()
            .filter(|c| c.kind == ContractKind::Inv)
            .collect();
        let dec = contracts.iter().find(|c| c.kind == ContractKind::Dec);
        if contracts
            .iter()
            .filter(|c| c.kind == ContractKind::Dec)
            .count()
            > 1
        {
            return None;
        }
        for c in &inv {
            self.check_clause(&mut s, &c.expr, "loop_initiation")?;
        }
        let mut modified = BTreeSet::new();
        modifications(body, &mut modified)?;
        if modified.iter().any(|k| s.arrays.contains_key(k)) {
            self.havoc_arrays(&mut s);
        }
        for k in modified {
            let prefix = format!("{k}__");
            s.env.retain(|p, _| {
                !p.starts_with(&prefix) || (s.arrays.contains_key(&k) && p == &format!("{k}__len"))
            });
            let fresh = self.fresh();
            if let Some(r) = s.types.get(&k).and_then(|ty| integer_range(&fresh, ty)) {
                assume(&mut s, &r)?;
            }
            s.env.insert(k, fresh);
        }
        if let Some((var, lo, hi)) = &interval {
            let i = self.fresh();
            s.env.insert((*var).clone(), i.clone());
            assume(&mut s, &dnf_and(&le(lo, &i)?, &le(&i, hi)?)?)?;
        }
        for c in &inv {
            self.premise(&mut s, &c.expr)?;
        }
        let test = if let Some(e) = cond {
            self.formula(&mut s, e)?
        } else {
            let (v, _, hi) = interval.as_ref()?;
            lt(s.env.get(*v)?, hi)?
        };
        let mut exit = s.clone();
        assume(&mut exit, &negate(&test)?)?;
        assume(&mut s, &test)?;
        let before = self.metric(&mut s, dec, interval.as_ref())?;
        self.prove(
            &s,
            &le(&LinExpr::from_const(0), &before)?,
            "loop_nonnegative",
            span,
        )?;
        let mut exits = vec![exit];
        for mut path in self.block(body, vec![s], false)? {
            match path.control {
                Control::Return(_) => {
                    exits.push(path);
                    continue;
                }
                Control::Break => {
                    path.control = Control::Next;
                    exits.push(path);
                    continue;
                }
                Control::Next | Control::Continue => {}
            }
            if let Some((v, _, _)) = &interval {
                let next = path.env.get(*v)?.add(&LinExpr::from_const(1))?;
                path.env.insert((*v).clone(), next);
            }
            for c in &inv {
                self.check_clause(&mut path, &c.expr, "loop_preservation")?;
            }
            let after = self.metric(&mut path, dec, interval.as_ref())?;
            self.prove(&path, &lt(&after, &before)?, "loop_decrease", span)?;
        }
        Some(exits)
    }

    fn metric(
        &mut self,
        s: &mut State,
        dec: Option<&ContractClause>,
        interval: Option<&(&String, LinExpr, LinExpr)>,
    ) -> Option<LinExpr> {
        if let Some(d) = dec {
            self.linear(s, &d.expr)
        } else {
            let (v, _, hi) = interval?;
            hi.sub(s.env.get(*v)?)
        }
    }
}

fn modifications(b: &Block, keys: &mut BTreeSet<String>) -> Option<()> {
    fn walk(e: &Expr, keys: &mut BTreeSet<String>) -> Option<()> {
        match &e.kind {
            ExprKind::For { body, .. } | ExprKind::While { body, .. } | ExprKind::Block(body) => {
                modifications(body, keys)?
            }
            ExprKind::If {
                then_branch,
                else_branch,
                ..
            } => {
                modifications(then_branch, keys)?;
                if let Some(b) = else_branch {
                    walk(b, keys)?;
                }
            }
            _ => {}
        }
        Some(())
    }
    for st in &b.stmts {
        match &st.kind {
            StmtKind::Assign { target, value, .. } => {
                let base = match &target.kind {
                    ExprKind::Bracket { target, .. } => target.as_ref(),
                    _ => target,
                };
                keys.insert(expr_place_key(base)?);
                walk(value, keys)?;
            }
            StmtKind::Let { value, .. } | StmtKind::Expr(value) => walk(value, keys)?,
            _ => return None,
        }
    }
    if let Some(t) = &b.tail {
        walk(t, keys)?;
    }
    Some(())
}
