use super::opaque::{Scan, forget};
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

/// A function without `req`/`ens` on its spec or implementation signature and without
/// `inv`/`dec` on any loop promises nothing beyond running its code, whose plain index
/// accesses carry a runtime bounds check.
pub(super) fn contract_free(sig: &FnSig, decl: &FnDecl, impl_sig: Option<&FnSig>) -> bool {
    // `visit` does not enter match arms, so loops there are found here.
    fn loop_contract(e: &Expr) -> bool {
        match &e.kind {
            ExprKind::For { contracts, .. } | ExprKind::While { contracts, .. } => {
                !contracts.is_empty()
            }
            ExprKind::Match { scrutinee, arms } => {
                let mut found = false;
                visit(scrutinee, &mut |x| found |= loop_contract(x));
                for arm in arms {
                    visit(&arm.body, &mut |x| found |= loop_contract(x));
                }
                found
            }
            _ => false,
        }
    }
    if !sig.contracts.is_empty() || impl_sig.is_some_and(|s| !s.contracts.is_empty()) {
        return false;
    }
    let mut found = false;
    visit_block(&decl.body, &mut |e| found |= loop_contract(e));
    !found
}

fn matches_callee(
    callee: &Expr,
    callees: &Callees<'_>,
    check: impl Fn(&Callee<'_>) -> bool,
) -> bool {
    let (target, _) = super::specialize::call_target(callee);
    match &target.kind {
        ExprKind::Field { name, target } => {
            callees.methods_named(name).any(&check)
                || direct_call_name(target)
                    .and_then(|base| callees.direct(&format!("{base}::{name}")))
                    .is_some_and(&check)
        }
        _ => direct_call_name(target).is_some_and(|name| {
            match callees.get(&name).or_else(|| callees.method(&name)) {
                Some(f) => check(f),
                // `A::make`, where `A` is a type parameter.
                None => name
                    .rsplit_once("::")
                    .is_some_and(|(_, member)| callees.spec_statics(member).any(check)),
            }
        }),
    }
}

pub(super) fn applies(sig: &FnSig, decl: &FnDecl, callees: &Callees<'_>) -> bool {
    let mut needs = false;
    let mut index = false;
    let has_ens = sig.contracts.iter().any(|c| c.kind == ContractKind::Ens);
    visit_block(&decl.body, &mut |e| match &e.kind {
        ExprKind::For { contracts, .. } | ExprKind::While { contracts, .. } => {
            needs |= !contracts.is_empty() || has_ens;
        }
        ExprKind::Match { .. }
        | ExprKind::Cast { .. }
        | ExprKind::Binary {
            op: BinOp::Div | BinOp::Rem,
            ..
        } => {
            // Leave effectful postconditions to their dedicated proof paths.
            needs |= sig.effects.is_empty() && has_ens;
        }
        ExprKind::Bracket { .. } => index = true,
        ExprKind::Call { callee, .. } => {
            needs |= matches_callee(callee, callees, |f| {
                !f.sig.generics.is_empty() && (!f.sig.contracts.is_empty() || !f.inline.is_empty())
            });
        }
        _ => {}
    });
    for c in &sig.contracts {
        visit(&c.expr, &mut |e| {
            if matches!(e.kind, ExprKind::Bracket { .. }) {
                index = true;
            }
        });
    }
    let has_int128_param = sig.effects.is_empty()
        && has_ens
        && sig.params.iter().any(|p| {
            matches!(
                p,
                Param::Named { ty: ParamType::Type(t), .. }
                    if matches!(&t.kind, TypeKind::Named { path, .. } if matches!(path.last_ident(), "i128" | "u128"))
            )
        });
    needs
        || has_int128_param
        || sig.contracts.iter().any(|c|matches!(c.expr.kind,ExprKind::Quant{..}))
        || index && sig.params.iter().any(|p|matches!(p,Param::Named{ty:ParamType::Type(t),..} if matches!(&t.kind,TypeKind::Array{..}) || matches!(&t.kind,TypeKind::Named{path,..} if path.last_ident()=="Slice"||path.last_ident()=="MutSlice")))
}

// A first-class function can introduce a precondition without being called
// here. A concrete value parameter at the same spelling cannot introduce one.
// Keep the conservative lookup if an inner binding could shadow that parameter.
fn value_parameters<'a>(decl: &'a FnDecl, callees: &Callees<'_>) -> BTreeSet<&'a str> {
    let mut values: BTreeSet<_> = decl
        .sig
        .params
        .iter()
        .filter_map(|p| {
            let Param::Named { name, ty, .. } = p else {
                return None;
            };
            let data = match ty {
                ParamType::StackPool => true,
                ParamType::Type(t) => match &t.kind {
                    TypeKind::Named {
                        path, member: None, ..
                    } => {
                        let owner = path.owner_key();
                        let ty = owner.as_ref();
                        !decl.sig.generics.iter().any(|g| g.name == ty)
                            && (trout_syntax::is_primitive_type(ty)
                                || trout_check::callable_keys::is_builtin_receiver_type(ty)
                                || callees.record(ty).is_some())
                    }
                    TypeKind::Tuple(_) | TypeKind::Array { .. } => true,
                    _ => false,
                },
            };
            (data && callees.get(name).is_some_and(has_precondition)).then_some(name.as_str())
        })
        .collect();
    if values.is_empty() {
        return values;
    }
    fn pattern(p: &Pattern, values: &mut BTreeSet<&str>) {
        match p {
            Pattern::Ident(n, _) | Pattern::MutIdent(n, _) => {
                values.remove(n.as_str());
            }
            Pattern::Tuple(args, _) | Pattern::Variant { args, .. } => {
                for arg in args {
                    pattern(arg, values);
                }
            }
            _ => {}
        }
    }
    fn bindings(b: &Block, values: &mut BTreeSet<&str>) {
        for st in &b.stmts {
            match &st.kind {
                StmtKind::Let { pattern: p, .. } => pattern(p, values),
                StmtKind::Pool { name, .. } => {
                    values.remove(name.as_str());
                }
                _ => {}
            }
        }
    }
    bindings(&decl.body, &mut values);
    trout_syntax::visit::block(&decl.body, &mut |e| match &e.kind {
        ExprKind::Block(b)
        | ExprKind::If { then_branch: b, .. }
        | ExprKind::While { body: b, .. } => bindings(b, &mut values),
        ExprKind::For { var, body, .. }
        | ExprKind::AsyncScope {
            scope_var: var,
            body,
            ..
        } => {
            values.remove(var.as_str());
            bindings(body, &mut values);
        }
        ExprKind::Quant { var, .. } => {
            values.remove(var.as_str());
        }
        ExprKind::Closure { params, .. } => {
            for name in params {
                values.remove(name.as_str());
            }
        }
        ExprKind::Match { arms, .. } => {
            for arm in arms {
                pattern(&arm.pattern, &mut values);
            }
        }
        _ => {}
    });
    values
}

/// Find the last top-level statement with a precondition to check. A caller
/// with no other obligations need not model unrelated code after that point.
pub(crate) fn call_prefix<'a>(
    decl: &'a FnDecl,
    callees: &Callees<'_>,
) -> Option<(&'a [Stmt], Option<&'a Expr>)> {
    let body = &decl.body;
    let values = value_parameters(decl, callees);
    let needs = |e: &Expr| contains_required_call(e, callees, &values);
    // A local alias may be invoked anywhere after the binding.
    if binds_function(body, callees, &values) || body.tail.as_deref().is_some_and(needs) {
        return Some((&body.stmts, body.tail.as_deref()));
    }
    body.stmts
        .iter()
        .rposition(|st| match &st.kind {
            StmtKind::Assign { target, value, .. } => needs(target) || needs(value),
            StmtKind::Expr(value) | StmtKind::Let { value, .. } | StmtKind::Pool { value, .. } => {
                needs(value)
            }
        })
        .map(|i| (&body.stmts[..=i], None))
}

fn has_precondition(f: &Callee<'_>) -> bool {
    f.requirements().next().is_some()
}

fn contracted_function(expr: &Expr, callees: &Callees<'_>, values: &BTreeSet<&str>) -> bool {
    // A computed function value may carry a requirement even when the
    // invocation itself only names a local. Keep unresolved targets unknown.
    let check = |e: &Expr| contracted_function(e, callees, values);
    match &unwrap_grouped(expr).kind {
        ExprKind::Ident(name) if values.contains(name.as_str()) => false,
        ExprKind::Block(b) => b.tail.as_deref().is_some_and(check),
        ExprKind::If {
            then_branch,
            else_branch,
            ..
        } => {
            then_branch.tail.as_deref().is_some_and(check)
                || else_branch.as_deref().is_some_and(check)
        }
        ExprKind::Match { arms, .. } => arms.iter().any(|a| check(&a.body)),
        ExprKind::Call { callee, .. } => matches_callee(callee, callees, |f| {
            matches!(
                f.sig.ret_type.as_ref().map(|t| &t.kind),
                Some(TypeKind::Fn { .. })
            )
        }),
        _ => direct_call_name(expr)
            .and_then(|name| callees.get(&name))
            .is_some_and(has_precondition),
    }
}

fn binds_function(body: &Block, callees: &Callees<'_>, values: &BTreeSet<&str>) -> bool {
    body.stmts.iter().any(|st| match &st.kind {
        StmtKind::Let { value, .. } | StmtKind::Assign { value, .. } => {
            contracted_function(value, callees, values)
                || matches!(&unwrap_grouped(value).kind, ExprKind::Closure { body, .. } if contains_required_call(body, callees, values))
        }
        _ => false,
    })
}

fn contains_required_call(expr: &Expr, callees: &Callees<'_>, values: &BTreeSet<&str>) -> bool {
    let mut found = false;
    // Use the full syntax walker: an ordinary call can be nested in a cast,
    // an output argument, a match arm, or any other executable expression.
    trout_syntax::visit::expr(expr, &mut |e| {
        let ExprKind::Call { callee, args } = &e.kind else {
            if let ExprKind::Block(b)
            | ExprKind::If { then_branch: b, .. }
            | ExprKind::While { body: b, .. }
            | ExprKind::For { body: b, .. } = &e.kind
            {
                found |= binds_function(b, callees, values);
            }
            return;
        };
        let (target, _) = super::specialize::call_target(callee);
        found |= matches!(&target.kind, ExprKind::Field { name, .. } if name == "alloc_slice" || name == "alloc")
            || matches_callee(callee, callees, has_precondition)
            || contracted_function(target, callees, values)
            || args
                .iter()
                .any(|arg| contracted_function(&arg.expr, callees, values));
    });
    found
}

impl Engine<'_> {
    pub(super) fn block(
        &mut self,
        b: &Block,
        paths: Vec<State>,
        returns: bool,
    ) -> Option<Vec<State>> {
        self.execute(&b.stmts, b.tail.as_deref(), paths, returns)
    }

    pub(super) fn execute(
        &mut self,
        stmts: &[Stmt],
        tail: Option<&Expr>,
        mut paths: Vec<State>,
        returns: bool,
    ) -> Option<Vec<State>> {
        let mut locals = BTreeSet::new();
        for st in stmts {
            let mut out = vec![];
            for s in paths {
                if !matches!(s.control, Control::Next) {
                    out.push(s);
                    continue;
                }
                let attempt = self.attempt(&s);
                match self.statement(s, st, &mut locals) {
                    Some(next) => out.extend(next),
                    None => out.extend(self.skip(attempt, Scan::statement(st))?),
                }
            }
            if out.len() > MAX_PATHS {
                self.note(st.span, || "too many paths".into());
                return None;
            }
            paths = out;
        }
        if let Some(t) = tail {
            let mut out = vec![];
            for s in paths {
                let attempt = self.attempt(&s);
                match self.step(s, t, returns) {
                    Some(next) => out.extend(next),
                    None => out.extend(self.skip(attempt, Scan::expr(t))?),
                }
            }
            paths = out;
        }
        for s in &mut paths {
            for n in &locals {
                s.env.remove(n);
                s.types.remove(n);
                s.callbacks.remove(n);
                s.pools.remove(n);
                s.arrays.remove(n);
                s.types.remove(&format!("{n}[]"));
                let prefix = format!("{n}.");
                s.env.retain(|k, _| !k.starts_with(&prefix));
            }
        }
        Some(paths)
    }

    fn statement(
        &mut self,
        mut s: State,
        st: &Stmt,
        locals: &mut BTreeSet<String>,
    ) -> Option<Vec<State>> {
        let mut out = vec![];
        match &st.kind {
            StmtKind::Expr(e) => out.extend(self.step(s, e, false)?),
            StmtKind::Pool { name, value } => {
                let ExprKind::Call { callee, args } = &value.kind else {
                    return None;
                };
                if !matches!(&callee.kind, ExprKind::Path(p) if matches!(p.display_str().as_str(), "StackPool::fixed" | "StackPool::virtual"))
                {
                    return None;
                }
                let [cap] = args.as_slice() else {
                    return None;
                };
                let available = self.eval(&mut s, &cap.expr)?;
                if s.pools.insert(name.clone(), available).is_some() {
                    return None;
                }
                locals.insert(name.clone());
                out.push(s);
            }
            StmtKind::Let {
                pattern, value, ty, ..
            } => {
                if let Pattern::Ident(n, _) | Pattern::MutIdent(n, _) = pattern {
                    // Shadowing needs a distinct lexical environment on this path.
                    if s.env.contains_key(n) {
                        self.note(st.span, || format!("shadowed name {n}"));
                        return None;
                    }
                    let inferred = ty
                        .as_ref()
                        .and_then(|t| match &t.kind {
                            TypeKind::Named { path, .. } => Some(path.owner_key().into_owned()),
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
                    self.discard(&mut s, value)?;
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
                    if *op != AssignOp::Eq {
                        self.check_machine_range(&s, &v, target, target.span)?;
                    }
                    let prefix = format!("{name}.");
                    s.env.retain(|key, _| !key.starts_with(&prefix));
                    if s.arrays.contains_key(&name) || s.callbacks.contains_key(&name) {
                        return None;
                    }
                    s.env.insert(name, v);
                }
                out.push(s);
            }
        }
        Some(out)
    }

    pub(super) fn binding(&mut self, s: &mut State, name: &str, value: &Expr) -> Option<LinExpr> {
        if let Some(target) = self.known_function(s, value) {
            s.callbacks.insert(name.into(), target);
            return Some(self.fresh());
        }
        if let ExprKind::ArrayLit(values) = &value.kind {
            self.serial += 1;
            let id = self.serial;
            for (i, value) in values.iter().enumerate() {
                let v = self.eval(s, value)?;
                self.selects.push((id, LinExpr::from_const(i as i128), v));
            }
            s.arrays.insert(name.into(), id);
            s.env.insert(
                format!("{name}.len"),
                LinExpr::from_const(values.len() as i128),
            );
            return Some(self.fresh());
        }
        if let ExprKind::StructLit { path, fields } = &value.kind {
            s.types.insert(name.into(), path.owner_key().into_owned());
            for field in fields {
                let v = self.eval(s, &field.value)?;
                s.env.insert(format!("{name}.{}", field.name), v);
            }
            return Some(self.fresh());
        }
        let inner = if let ExprKind::Try(e) = &value.kind {
            e.as_ref()
        } else {
            value
        };
        if let ExprKind::Closure { body, .. } = &inner.kind {
            // The closure's invocation environment is not modeled here, so a call must not
            // change anything outside it.
            if contains_required_call(body, self.callees, &BTreeSet::new())
                || Scan::expr(inner).changes_outside()
                || (self.has_ens || self.measure.is_some())
                    && self.callees.expr_leads_back(&self.decl.body, inner)
            {
                self.note(inner.span, || super::terms::spelled(inner));
                self.abandoned = true;
                return None;
            }
            s.types.insert(name.into(), "closure".into());
            return Some(self.fresh());
        }
        if let ExprKind::Call { callee, args } = &inner.kind {
            let (target, items) = super::specialize::call_target(callee);
            if let ExprKind::Field {
                name: method,
                target: recv,
            } = &target.kind
                && matches!(method.as_str(), "alloc_slice" | "try_alloc_slice")
                && !self.has_method(s, recv, method)
            {
                let [count, init] = args.as_slice() else {
                    return None;
                };
                let len = self.eval(s, &count.expr)?;
                self.eval(s, &init.expr)?;
                let pool = expr_place_key(recv)?;
                if method == "alloc_slice" {
                    self.allocate(s, &pool, items, &len, inner.span)?;
                } else if s.pools.contains_key(&pool) {
                    s.pools.insert(pool, self.fresh());
                }
                // The continuing arm of a fallible allocation owns precisely len elements.
                // An early Err must still establish any postcondition.
                if matches!(value.kind, ExprKind::Try(_)) && self.has_ens {
                    return None;
                }
                assume(s, &le(&LinExpr::from_const(0), &len)?)?;
                s.env.insert(format!("{name}.len"), len);
                self.serial += 1;
                s.arrays.insert(name.into(), self.serial);
                return Some(self.fresh());
            }
        }
        self.eval(s, value)
    }

    // Conditions run on the machine. Invariants and other specification
    // expressions use mathematical integers and must not inherit this flag.
    fn condition(&mut self, s: &mut State, e: &Expr) -> Option<Formula> {
        let was = std::mem::replace(&mut self.executable, true);
        let result = self.formula(s, e);
        self.executable = was;
        result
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
                let was = std::mem::replace(&mut self.executable, true);
                let (lo, hi) = self.range(&mut s, iter)?;
                self.executable = was;
                if s.env.contains_key(var) {
                    return None;
                }
                // For small literal ranges, keep the exact state between iterations.
                // Annotated loops still need induction over their declared invariants.
                if contracts.is_empty()
                    && self.checked_arithmetic
                    && let (Some(a), Some(b)) = (lo.as_const(), hi.as_const())
                    && a.den == 1
                    && b.den == 1
                    && let (Ok(a_i), Ok(b_i)) = (i128::try_from(a.num), i128::try_from(b.num))
                    && let Ok(count) = usize::try_from(b_i.checked_sub(a_i)?.max(0))
                    && count <= self.iterations_left
                {
                    self.iterations_left -= count;
                    return self.fixed_range(s, var, a_i..b_i, body);
                }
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
            ExprKind::Match { scrutinee, arms } => {
                let value = self.eval(&mut s, scrutinee)?;
                let mut out = Vec::new();
                let mut opaque_arm = false;
                for arm in arms {
                    let n = match &arm.pattern {
                        Pattern::IntLit(n, _) => n.replace('_', "").parse::<i128>().ok()?,
                        Pattern::BoolLit(b, _) => i128::from(*b),
                        pattern if self.is_lenient() => {
                            opaque_arm = true;
                            let mut names = BTreeSet::new();
                            super::opaque::pattern_names(pattern, &mut names);
                            let mut taken = s.clone();
                            forget(&mut taken, &names);
                            let mut next = self.step(taken, &arm.body, returns)?;
                            next.iter_mut().for_each(|s| forget(s, &names));
                            out.extend(next);
                            if out.len() > MAX_PATHS {
                                return None;
                            }
                            continue;
                        }
                        Pattern::Wildcard(_) => {
                            out.extend(self.step(s, &arm.body, returns)?);
                            return (out.len() <= MAX_PATHS).then_some(out);
                        }
                        _ => return None,
                    };
                    let lit = LinExpr::from_const(n);
                    let mut hit = s.clone();
                    assume(&mut hit, &dnf_and(&le(&value, &lit)?, &le(&lit, &value)?)?)?;
                    out.extend(self.step(hit, &arm.body, returns)?);
                    if out.len() > MAX_PATHS {
                        return None;
                    }
                    // Only paths missed by earlier arms reach the next pattern.
                    assume(&mut s, &either(lt(&value, &lit)?, lt(&lit, &value)?)?)?;
                }
                if opaque_arm {
                    return Some(out);
                }
                // An uncovered case must never silently disappear.
                self.prove(&s, &vec![], "match_exhaustive", e.span)?;
                Some(out)
            }
            ExprKind::If {
                cond,
                then_branch,
                else_branch,
            } => {
                let f = self.condition(&mut s, cond)?;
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
                if returns {
                    s.control = Control::Return(self.eval(&mut s, e)?);
                } else {
                    self.discard(&mut s, e)?;
                }
                Some(vec![s])
            }
        }
    }

    fn fixed_range(
        &mut self,
        mut s: State,
        var: &str,
        range: std::ops::Range<i128>,
        body: &Block,
    ) -> Option<Vec<State>> {
        s.types.insert(var.into(), "i64".into());
        let mut active = vec![s];
        let mut exits = Vec::new();
        for i in range {
            if active.is_empty() {
                break;
            }
            for path in &mut active {
                path.env.insert(var.into(), LinExpr::from_const(i));
            }
            let paths = self.block(body, active, false)?;
            active = Vec::new();
            for mut path in paths {
                // Drop only branches contradicted by constant comparisons.
                path.guards.retain(|row| {
                    row.iter().all(|a| {
                        a.lhs
                            .as_const()
                            .is_none_or(|v| v.is_neg() || (!a.strict && v.is_zero()))
                    })
                });
                if path.guards.is_empty() {
                    continue;
                }
                match path.control {
                    Control::Return(_) => exits.push(path),
                    Control::Break => {
                        path.control = Control::Next;
                        exits.push(path);
                    }
                    Control::Next | Control::Continue => {
                        path.control = Control::Next;
                        active.push(path);
                    }
                }
            }
            if active.len() + exits.len() > MAX_PATHS {
                return None;
            }
        }
        exits.extend(active);
        for path in &mut exits {
            path.env.remove(var);
            path.types.remove(var);
        }
        Some(exits)
    }

    pub(super) fn havoc_arrays(&mut self, s: &mut State) {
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
        // A method can update its receiver without an assignment in the caller.
        // Forget fields that may have changed on an earlier iteration.
        let mut effects = |e: &Expr| {
            let ExprKind::Call { callee, args } = &e.kind else {
                return;
            };
            if let ExprKind::Field { target, name } = &super::specialize::call_target(callee).0.kind
                && let Some(key) = expr_place_key(target)
                && (self.has_method(&s, target, name)
                    || (s.pools.contains_key(&key) && name != "remaining"))
            {
                modified.insert(key);
            }
            for arg in args {
                if arg.mode == ParamMode::Mut
                    && let Some(key) = expr_place_key(&arg.expr)
                {
                    modified.insert(key);
                }
            }
        };
        trout_syntax::visit::block(body, &mut effects);
        if let Some(cond) = cond {
            trout_syntax::visit::expr(cond, &mut effects);
        }
        // Only a place in scope at loop entry carries a value across
        // iterations. A variable declared in the body is fresh on each
        // iteration and its `let` binds it there (#212).
        modified.retain(|k| {
            let root = k.split('.').next().unwrap_or(k);
            let prefix = format!("{root}.");
            s.env.contains_key(root)
                || s.env.keys().any(|p| p.starts_with(&prefix))
                || s.pools.contains_key(root)
                || s.arrays.contains_key(root)
                || s.types.contains_key(root)
                || s.callbacks.contains_key(root)
        });
        if modified.iter().any(|k| s.arrays.contains_key(k)) {
            self.havoc_arrays(&mut s);
        }
        for k in modified {
            if s.pools.contains_key(&k) {
                s.pools.insert(k.clone(), self.fresh());
            }
            let prefix = format!("{k}.");
            s.env.retain(|p, _| {
                !p.starts_with(&prefix) || (s.arrays.contains_key(&k) && p == &format!("{k}.len"))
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
            self.condition(&mut s, e)?
        } else {
            let (v, _, hi) = interval.as_ref()?;
            lt(s.env.get(*v)?, hi)?
        };
        let mut exit = s.clone();
        assume(&mut exit, &negate(&test)?)?;
        assume(&mut s, &test)?;
        // A call inside an unannotated while loop must hold on an arbitrary
        // iteration. Modified places were forgotten above. No termination
        // claim is needed to check just the preconditions. A contract-free
        // function promises no termination either, so its own unannotated
        // while loops (no `dec`, hence no metric) skip the measure too (#212).
        let before = if (self.calls_only || self.runtime_bounds)
            && self.depth == 0
            && interval.is_none()
            && contracts.is_empty()
        {
            None
        } else {
            let metric = self.metric(&mut s, dec, interval.as_ref())?;
            self.prove(
                &s,
                &le(&LinExpr::from_const(0), &metric)?,
                "loop_nonnegative",
                span,
            )?;
            Some(metric)
        };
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
            if let Some(before) = &before {
                let after = self.metric(&mut path, dec, interval.as_ref())?;
                self.prove(&path, &lt(&after, before)?, "loop_decrease", span)?;
            }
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

/// Every place that running `b` can assign, in any expression or closure inside it.
fn modifications(b: &Block, keys: &mut BTreeSet<String>) -> Option<()> {
    let mut known = true;
    super::opaque::statements(b, &mut |st| match &st.kind {
        StmtKind::Assign { target, .. } => {
            let base = match &target.kind {
                ExprKind::Bracket { target, .. } => target.as_ref(),
                _ => target,
            };
            match expr_place_key(base) {
                Some(key) => {
                    keys.insert(key);
                }
                None => known = false,
            }
        }
        StmtKind::Pool { .. } => known = false,
        _ => {}
    });
    known.then_some(())
}
