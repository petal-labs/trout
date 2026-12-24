//! Recognize the direct-window induction and the contract it discharges.
//! Match AST nodes, including binders, access modes and both result arms.
//! A different algorithm may be replayed for a refutation, never proved by this rule.
use super::*;

fn ungroup(mut e: &Expr) -> &Expr {
    while let ExprKind::Grouped(x) = &e.kind {
        e = x;
    }
    e
}

fn id(e: &Expr, s: &str) -> bool {
    matches!(&ungroup(e).kind, ExprKind::Ident(name) if name == s)
}

fn integer(e: &Expr) -> Option<u64> {
    let ExprKind::IntLit(s) = &ungroup(e).kind else {
        return None;
    };
    s.replace('_', "").parse().ok()
}

fn float(e: &Expr) -> Option<f64> {
    let ExprKind::FloatLit(s) = &ungroup(e).kind else {
        return None;
    };
    let x = s.replace('_', "").parse::<f64>().ok()?;
    x.is_finite().then_some(x)
}

fn bin(e: &Expr, op: BinOp) -> Option<(&Expr, &Expr)> {
    match &ungroup(e).kind {
        ExprKind::Binary { op: o, lhs, rhs } if *o == op => Some((lhs, rhs)),
        _ => None,
    }
}

fn field<'a>(e: &'a Expr, name: &str) -> Option<&'a Expr> {
    match &ungroup(e).kind {
        ExprKind::Field { target, name: n } if n == name => Some(target),
        _ => None,
    }
}

fn len(e: &Expr, array: &str) -> bool {
    field(e, "len").is_some_and(|x| id(x, array))
}

fn index<'a>(e: &'a Expr, array: &str) -> Option<&'a Expr> {
    let ExprKind::Bracket { target, items } = &ungroup(e).kind else {
        return None;
    };
    let [BracketItem::Expr(i)] = items.as_slice() else {
        return None;
    };
    id(target, array).then_some(i)
}

fn call<const N: usize>(e: &Expr) -> Option<(&Expr, &[CallArg; N])> {
    let ExprKind::Call { callee, args } = &ungroup(e).kind else {
        return None;
    };
    if args.iter().any(|a| a.mode != ParamMode::In) {
        return None;
    }
    Some((callee, args.as_slice().try_into().ok()?))
}

fn method<'a>(e: &'a Expr, name: &str) -> Option<&'a Expr> {
    field(call::<0>(e)?.0, name)
}

fn ty(t: &TypeExpr) -> Option<String> {
    let TypeKind::Named {
        path,
        args,
        member: None,
        region,
    } = &t.kind
    else {
        return None;
    };
    let mut s = path.display_str();
    if !args.is_empty() {
        let args = args
            .iter()
            .map(|a| match a {
                TypeArg::Type(t) => ty(t),
                _ => None,
            })
            .collect::<Option<Vec<_>>>()?;
        s.push_str(&format!("[{}]", args.join(",")));
    }
    if let Some(r) = region {
        s.push_str(&format!("@{r}"));
    }
    Some(s)
}

fn cast<'a>(e: &'a Expr, to: &str) -> Option<&'a Expr> {
    let ExprKind::Cast { expr, ty: t } = &ungroup(e).kind else {
        return None;
    };
    (ty(t)? == to).then_some(expr)
}

fn f64_target(e: &Expr) -> Option<&Expr> {
    let ExprKind::Bracket { target, items } = &e.kind else {
        return None;
    };
    let [BracketItem::Type(t)] = items.as_slice() else {
        return None;
    };
    (ty(t)? == "f64").then_some(target)
}

fn param(p: &Param, n: &str, t: &str) -> bool {
    matches!(p, Param::Named { name, mode: ParamMode::In, ty: ParamType::Type(v), .. }
        if name == n && ty(v).as_deref() == Some(t))
}

fn signature(sig: &FnSig) -> Option<()> {
    let [
        xs,
        w,
        Param::Named {
            mode: ParamMode::Mut,
            name,
            ty: ParamType::StackPool,
            ..
        },
    ] = sig.params.as_slice()
    else {
        return None;
    };
    let [effect] = sig.effects.as_slice() else {
        return None;
    };
    (sig.generics.is_empty()
        && param(xs, "xs", "Slice[f64]")
        && param(w, "window", "usize")
        && name == "p"
        && effect.name == "Alloc"
        && effect.arg.as_deref() == Some("p")
        && ty(sig.ret_type.as_ref()?)? == "Result[Slice[f64]@p,PoolFull]")
        .then_some(())
}

fn tail(b: &Block) -> Option<&Expr> {
    b.stmts.is_empty().then_some(ungroup(b.tail.as_deref()?))
}

fn ghost<'a>(sp: &'a SpecDecl, name: &str, third: &str) -> Option<&'a Expr> {
    let mut defs = sp.members.iter().filter_map(|m| match &m.kind {
        SpecMemberKind::GhostFn(f) if f.sig.name == name => Some(f),
        _ => None,
    });
    let f = defs.next()?;
    let sig = &f.sig;
    let [xs, start, last] = sig.params.as_slice() else {
        return None;
    };
    if defs.next().is_some()
        || !sig.generics.is_empty()
        || !sig.effects.is_empty()
        || !sig.contracts.is_empty()
        || ty(sig.ret_type.as_ref()?)? != "real"
        || !param(xs, "xs", "Slice[f64]")
        || !param(start, "start", "usize")
        || !param(last, third, "usize")
    {
        return None;
    }
    tail(&f.body)
}

// Establish the recurrence S(0)=0, S(j+1)=S(j)+real(xs[start+j]), and A=S(w)/w.
fn exact_average(sp: &SpecDecl) -> Option<()> {
    let ExprKind::If {
        cond,
        then_branch,
        else_branch: Some(other),
    } = &ghost(sp, "exact_window_sum", "len")?.kind
    else {
        return None;
    };
    let (n, zero) = bin(cond, BinOp::Eq)?;
    let ExprKind::Block(step) = &other.kind else {
        return None;
    };
    let (prior, value) = bin(tail(step)?, BinOp::Add)?;
    let (sum, [array, base, size]) = call(prior)?;
    let (prev, one) = bin(&size.expr, BinOp::Sub)?;
    let (end, last) = bin(index(cast(value, "real")?, "xs")?, BinOp::Sub)?;
    let (start, count) = bin(end, BinOp::Add)?;
    let (numerator, denominator) = bin(ghost(sp, "exact_avg", "window")?, BinOp::Div)?;
    let (total, [xs, k, w]) = call(numerator)?;
    (id(n, "len")
        && integer(zero)? == 0
        && float(cast(tail(then_branch)?, "real")?)? == 0.0
        && id(sum, "exact_window_sum")
        && id(&array.expr, "xs")
        && id(&base.expr, "start")
        && id(prev, "len")
        && integer(one)? == 1
        && integer(last)? == 1
        && id(start, "start")
        && id(count, "len")
        && id(total, "exact_window_sum")
        && id(&xs.expr, "xs")
        && id(&k.expr, "start")
        && id(&w.expr, "window")
        && id(cast(denominator, "real")?, "window"))
    .then_some(())
}

fn out_len(e: &Expr) -> Option<()> {
    let (diff, one) = bin(e, BinOp::Add)?;
    let (n, w) = bin(diff, BinOp::Sub)?;
    (len(n, "xs") && id(w, "window") && integer(one)? == 1).then_some(())
}

fn forall<'a>(e: &'a Expr, var_name: &str, array: &str) -> Option<&'a Expr> {
    let ExprKind::Quant {
        kind: QuantKind::Forall,
        var,
        domain,
        body,
    } = &ungroup(e).kind
    else {
        return None;
    };
    let (lo, hi) = bin(domain, BinOp::Range)?;
    (var == var_name && integer(lo)? == 0 && len(hi, array)).then_some(body)
}

fn remaining(e: &Expr, old: bool) -> Option<()> {
    let pool = if old {
        let ExprKind::Old(x) = &ungroup(e).kind else {
            return None;
        };
        x
    } else {
        e
    };
    id(method(pool, "remaining")?, "p").then_some(())
}

fn error_arm(e: &Expr) -> Option<()> {
    let (short, unchanged) = bin(e, BinOp::And)?;
    let (before, layout) = bin(short, BinOp::Lt)?;
    remaining(before, true)?;
    let (target, [size]) = call(layout)?;
    out_len(&size.expr)?;
    let (after, old) = bin(unchanged, BinOp::Eq)?;
    remaining(after, false)?;
    remaining(old, true)?;
    id(f64_target(target)?, "layout_of").then_some(())
}

fn success_arm(e: &Expr) -> Option<(f64, f64)> {
    let (size, values) = bin(e, BinOp::And)?;
    let (n, length) = bin(size, BinOp::Eq)?;
    out_len(length)?;
    let (finite, bound) = bin(forall(values, "k", "out")?, BinOp::And)?;
    let (error, tolerance) = bin(bound, BinOp::Le)?;
    let (actual, expected) = bin(method(error, "abs")?, BinOp::Sub)?;
    let (avg, [xs, k, w]) = call(expected)?;
    let (factor, scale) = bin(tolerance, BinOp::Mul)?;
    let (window, epsilon) = bin(factor, BinOp::Mul)?;
    (len(n, "out")
        && id(index(method(finite, "is_finite")?, "out")?, "k")
        && id(index(cast(actual, "real")?, "out")?, "k")
        && id(avg, "exact_avg")
        && id(&xs.expr, "xs")
        && id(&k.expr, "k")
        && id(&w.expr, "window")
        && id(cast(window, "real")?, "window"))
    .then_some((float(epsilon)?, float(scale)?))
}

pub(super) fn contract(sig: &FnSig, decl: &FnDecl, files: &[SourceFile]) -> Option<Bounds> {
    signature(sig)?;
    signature(&decl.sig)?;
    if !decl.sig.contracts.is_empty() {
        return None;
    }
    let mut specs = files
        .iter()
        .flat_map(|f| &f.items)
        .filter_map(|i| match &i.kind {
            TopItemKind::Spec(s) if s.path.display_str() == "math.stats" => Some(s),
            _ => None,
        });
    let sp = specs.next()?;
    if specs.next().is_some()
        || !sp.generics.is_empty()
        || !sp
            .members
            .iter()
            .any(|m| matches!(&m.kind, SpecMemberKind::FnSig(s) if std::ptr::eq(s, sig)))
        || sp
            .members
            .iter()
            .any(|m| matches!(m.kind, SpecMemberKind::Import(_)))
    {
        return None;
    }
    exact_average(sp)?;
    let [windows, elements, post] = sig.contracts.as_slice() else {
        return None;
    };
    if [windows.kind, elements.kind, post.kind]
        != [ContractKind::Req, ContractKind::Req, ContractKind::Ens]
    {
        return None;
    }
    let (valid, bounded) = bin(&windows.expr, BinOp::And)?;
    let (pos, fits) = bin(valid, BinOp::And)?;
    let (a, zero) = bin(pos, BinOp::Gt)?;
    let (b, n) = bin(fits, BinOp::Le)?;
    let (c, limit) = bin(bounded, BinOp::Le)?;
    let max_window = integer(limit)?;
    if !id(a, "window")
        || integer(zero)? != 0
        || !id(b, "window")
        || !len(n, "xs")
        || !id(c, "window")
        || max_window == 0
    {
        return None;
    }

    let input = forall(&elements.expr, "i", "xs")?;
    let (finite, max_abs) = if let Some((finite, bound)) = bin(input, BinOp::And) {
        let (abs, maximum) = bin(bound, BinOp::Le)?;
        if !id(index(method(abs, "abs")?, "xs")?, "i") {
            return None;
        }
        (finite, Some(float(maximum)?))
    } else {
        (input, None)
    };
    if !id(index(method(finite, "is_finite")?, "xs")?, "i") {
        return None;
    }

    let ExprKind::Match { scrutinee, arms } = &post.expr.kind else {
        return None;
    };
    let [ok, err] = arms.as_slice() else {
        return None;
    };
    let Pattern::Variant {
        path: success,
        args: output,
        ..
    } = &ok.pattern
    else {
        return None;
    };
    let Pattern::Variant {
        path: failure,
        args: error,
        ..
    } = &err.pattern
    else {
        return None;
    };
    if !id(scrutinee, "ret")
        || success.display_str() != "Ok"
        || !matches!(output.as_slice(), [Pattern::Ident(n, _)] if n == "out")
        || failure.display_str() != "Err"
        || !matches!(error.as_slice(), [Pattern::Wildcard(_)])
    {
        return None;
    }
    error_arm(&err.body)?;
    let (epsilon, scale) = success_arm(&ok.body)?;
    Some(Bounds {
        max_window,
        max_abs,
        epsilon,
        scale,
    })
}

fn binding<'a>(s: &'a Stmt, n: &str, mutable: bool) -> Option<&'a Expr> {
    let StmtKind::Let {
        is_mut,
        pattern: Pattern::Ident(name, _),
        ty: None,
        value,
    } = &s.kind
    else {
        return None;
    };
    (name == n && *is_mut == mutable).then_some(value)
}

fn range_loop<'a>(s: &'a Stmt, counter: &str, limit: &str) -> Option<&'a [Stmt]> {
    let StmtKind::Expr(Expr {
        kind:
            ExprKind::For {
                var,
                iter,
                contracts,
                body,
            },
        ..
    }) = &s.kind
    else {
        return None;
    };
    let (lo, hi) = bin(iter, BinOp::Range)?;
    if var != counter || integer(lo)? != 0 || !id(hi, limit) || body.tail.is_some() {
        return None;
    }
    for inv in contracts {
        if inv.kind != ContractKind::Inv {
            return None;
        }
        if counter == "j" && method(&inv.expr, "is_finite").is_some_and(|v| id(v, "sum")) {
            continue;
        }
        let (lb, ub) = bin(&inv.expr, BinOp::And)?;
        let (zero, a) = bin(lb, BinOp::Le)?;
        let (b, high) = bin(ub, BinOp::Le)?;
        if integer(zero)? != 0 || !id(a, var) || !id(b, var) || !id(high, limit) {
            return None;
        }
    }
    Some(&body.stmts)
}

// A single fallible allocation precedes every write. Each outer iteration
// starts again at zero, visits each input in order, and writes exactly out[k].
pub(super) fn direct(body: &Block) -> Option<()> {
    let [size, alloc, outer] = body.stmts.as_slice() else {
        return None;
    };
    out_len(binding(size, "out_len", false)?)?;
    let ExprKind::Try(allocation) = &binding(alloc, "out", true)?.kind else {
        return None;
    };
    let (target, [n, init]) = call(allocation)?;
    if !id(field(f64_target(target)?, "try_alloc_slice")?, "p")
        || !id(&n.expr, "out_len")
        || float(&init.expr)? != 0.0
    {
        return None;
    }
    let [reset, inner, store] = range_loop(outer, "k", "out_len")? else {
        return None;
    };
    if float(binding(reset, "sum", true)?)? != 0.0 {
        return None;
    }
    let [step] = range_loop(inner, "j", "window")? else {
        return None;
    };
    let StmtKind::Assign {
        target,
        op: AssignOp::Eq,
        value,
    } = &step.kind
    else {
        return None;
    };
    let (acc, read) = bin(value, BinOp::Add)?;
    let (k, j) = bin(index(read, "xs")?, BinOp::Add)?;
    if !id(target, "sum") || !id(acc, "sum") || !id(k, "k") || !id(j, "j") {
        return None;
    }
    let StmtKind::Assign {
        target,
        op: AssignOp::Eq,
        value,
    } = &store.kind
    else {
        return None;
    };
    let (sum, divisor) = bin(value, BinOp::Div)?;
    let (ok, [out]) = call(body.tail.as_deref()?)?;
    (id(index(target, "out")?, "k")
        && id(sum, "sum")
        && id(cast(divisor, "f64")?, "window")
        && id(ok, "Ok")
        && id(method(&out.expr, "freeze")?, "out"))
    .then_some(())
}
