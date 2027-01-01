//! Definitional equality for pure byte predicates. Expand the imported definition
//! at the call site, then ask the kernel to check reflexivity of the actual terms.
//! Neither a helper's name nor a successful sample execution establishes equality.
use super::*;

fn plain(ty: &TypeExpr, name: &str) -> bool {
    matches!(&ty.kind, TypeKind::Named { path, args, member: None, region: None }
        if path.display_str() == name && args.is_empty())
}

fn parameters(sig: &FnSig) -> Option<Vec<&str>> {
    if !sig.effects.is_empty() || !sig.generics.is_empty() || !plain(sig.ret_type.as_ref()?, "bool")
    {
        return None;
    }
    let mut params = Vec::new();
    for param in &sig.params {
        let Param::Named {
            name,
            ty: ParamType::Type(t),
            mode: ParamMode::In,
            ..
        } = param
        else {
            return None;
        };
        if !plain(t, "Bytes")
            || params.contains(&name.as_str())
            || name == "hmac_eq"
            || name == "ret"
        {
            return None;
        }
        params.push(name.as_str());
    }
    Some(params)
}

pub(super) fn selected_helper<'a>(
    spec: &'a SpecDecl,
    name: &str,
    span: Span,
    files: &'a [SourceFile],
) -> Option<&'a FnDecl> {
    // The opaque predicate in §10.5 must still be the primitive on both
    // sides of the equality. A user declaration requires normal call checks.
    let opaque_name = |name: &str| {
        name == "hmac_eq"
            || ((name.starts_with("pkg__") || name.starts_with("std__"))
                && name.ends_with("__hmac_eq"))
    };
    if opaque_name(name)
        || files.iter().any(|f| {
            f.imports
                .iter()
                .any(|i| i.alias.as_deref().unwrap_or(i.path.last_ident()) == "hmac_eq")
                || f.items.iter().any(|i| match &i.kind {
                    TopItemKind::Fn(f) | TopItemKind::GhostFn(f) => opaque_name(&f.sig.name),
                    TopItemKind::ExternBlock(b) => b.fns.iter().any(|f| opaque_name(&f.name)),
                    TopItemKind::Spec(s) => s.members.iter().any(|m| match &m.kind {
                        SpecMemberKind::FnSig(s) => opaque_name(&s.name),
                        SpecMemberKind::GhostFn(f) => opaque_name(&f.sig.name),
                        SpecMemberKind::Import(i) => {
                            i.alias.as_deref().unwrap_or(i.path.last_ident()) == "hmac_eq"
                        }
                        _ => false,
                    }),
                    TopItemKind::Impl(i) => i.members.iter().any(|m| match &m.kind {
                        ImplMemberKind::Fn(f) | ImplMemberKind::GhostFn(f) => {
                            opaque_name(&f.sig.name)
                        }
                        ImplMemberKind::Import(i) => {
                            i.alias.as_deref().unwrap_or(i.path.last_ident()) == "hmac_eq"
                        }
                        _ => false,
                    }),
                    _ => false,
                })
        })
    {
        return None;
    }
    if spec
        .resolved_ghosts
        .iter()
        .any(|(at, target)| *at == span && target == name)
    {
        let mut definitions = files
            .iter()
            .flat_map(|f| &f.items)
            .filter_map(|i| match &i.kind {
                TopItemKind::GhostFn(f) if f.sig.name == name => Some((i, f)),
                _ => None,
            });
        let (item, f) = definitions.next()?;
        (definitions.next().is_none() && item.attrs.is_empty()).then_some(f)
    } else {
        let mut local = spec.members.iter().filter_map(|m| match &m.kind {
            SpecMemberKind::GhostFn(f) if f.sig.name == name => Some((m, f)),
            _ => None,
        });
        let (member, f) = local.next()?;
        (local.next().is_none()
            && member.attrs.is_empty()
            && !spec.members.iter().any(|m| {
                matches!(&m.kind, SpecMemberKind::FnSig(s) if s.name == name)
                    || matches!(&m.kind, SpecMemberKind::Const(c) if c.name == name)
            })
            && !spec
                .imports()
                .any(|i| i.alias.as_deref().unwrap_or(i.path.last_ident()) == name))
        .then_some(f)
    }
}

type Bindings<'a> = BTreeMap<&'a str, usize>;

/// The terms [`predicate`] builds: byte-string inputs `x0`..`x{inputs - 1}` of the
/// uninterpreted sort `Bytes`, `len : Bytes -> Int` and `hmac_eq : Bytes Bytes -> Bool`.
fn signature(inputs: usize) -> Signature {
    let bytes = Sort::Uninterpreted("Bytes".into());
    let mut sig = Signature::default();
    for i in 0..inputs {
        sig.consts.insert(format!("x{i}"), bytes.clone());
    }
    let len = FunSort {
        args: vec![bytes.clone()],
        ret: Sort::Int,
    };
    let hmac_eq = FunSort {
        args: vec![bytes.clone(), bytes],
        ret: Sort::Bool,
    };
    sig.funs.insert("len".into(), len);
    sig.funs.insert("hmac_eq".into(), hmac_eq);
    sig
}

fn input(expr: &Expr, env: &Bindings) -> Option<usize> {
    let ExprKind::Ident(n) = &expr.kind else {
        return None;
    };
    env.get(n.as_str()).copied()
}

fn predicate(e: &Expr, env: &Bindings) -> Option<String> {
    match &e.kind {
        ExprKind::Grouped(x) => predicate(x, env),
        ExprKind::BoolLit(b) => Some(b.to_string()),
        ExprKind::Binary {
            op: op @ (BinOp::And | BinOp::Or),
            lhs,
            rhs,
        } => {
            let connective = if *op == BinOp::And { "and" } else { "or" };
            Some(format!(
                "({connective} {} {})",
                predicate(lhs, env)?,
                predicate(rhs, env)?
            ))
        }
        ExprKind::Binary {
            op: BinOp::Eq,
            lhs,
            rhs,
        } => {
            let ExprKind::Field { target, name } = &lhs.kind else {
                return None;
            };
            let ExprKind::IntLit(n) = &rhs.kind else {
                return None;
            };
            let n = n.replace('_', "").parse::<u64>().ok()?;
            (name == "len").then_some(format!("(= (len x{}) {n})", input(target, env)?))
        }
        ExprKind::Call { callee, args } if matches!(&callee.kind, ExprKind::Ident(n) if n == "hmac_eq") =>
        {
            let [a, b] = args.as_slice() else { return None };
            if a.mode != ParamMode::In || b.mode != ParamMode::In {
                return None;
            }
            Some(format!(
                "(hmac_eq x{} x{})",
                input(&a.expr, env)?,
                input(&b.expr, env)?
            ))
        }
        _ => None,
    }
}

pub(super) fn verify(
    sig: &FnSig,
    decl: &FnDecl,
    callees: &Callees<'_>,
    hash: &str,
    policy: &VerifierPolicy,
) -> Option<ObligationResult> {
    let [ens] = sig.contracts.as_slice() else {
        return None;
    };
    let ExprKind::Binary {
        op: BinOp::Eq,
        lhs,
        rhs,
    } = &ens.expr.kind
    else {
        return None;
    };
    let ExprKind::Call { callee, args } = &rhs.kind else {
        return None;
    };
    let ExprKind::Ident(alias) = &callee.kind else {
        return None;
    };
    if ens.kind != ContractKind::Ens
        || !matches!(&lhs.kind, ExprKind::Ident(n) if n == "ret")
        || !decl.sig.contracts.is_empty()
        || !decl.body.stmts.is_empty()
    {
        return None;
    }
    let params = parameters(sig)?;
    if params != parameters(&decl.sig)? || params.contains(&alias.as_str()) {
        return None;
    }
    let helper = callees.ghost_helper(sig, alias, callee.span)?;
    let formal = parameters(&helper.sig)?;
    if formal.len() != args.len()
        || !helper.sig.contracts.is_empty()
        || !helper.body.stmts.is_empty()
    {
        return None;
    }
    let caller: Bindings = params.iter().copied().zip(0..).collect();
    let mut bindings = Bindings::new();
    for (name, arg) in formal.into_iter().zip(args) {
        if arg.mode != ParamMode::In {
            return None;
        }
        bindings.insert(name, input(&arg.expr, &caller)?);
    }
    let actual = predicate(decl.body.tail.as_ref()?, &caller)?;
    let expected = predicate(helper.body.tail.as_ref()?, &bindings)?;
    let status = if actual == expected {
        let goal = format!("(= {actual} {expected})");
        let cert = format!(
            "(assume h (not {goal}))\n(step r {goal} :rule refl)\n(step done (cl) :rule resolution :premises (h r))"
        );
        prove_via_alethe(&cert, &signature(params.len()), &goal, hash, policy)
    } else {
        // An empty byte string may make both sides executable via short-circuiting.
        // An opaque call on either path aborts replay, never guess its result.
        // Pin both bodies to the definitions used above. A same-named
        // function elsewhere must not supply a result for either call.
        let mut exec = ExecContext {
            fns: BTreeMap::from([
                (decl.sig.name.clone(), decl),
                (helper.sig.name.clone(), helper),
            ]),
            steps_left: policy.rlimit.min(10_000) as usize,
        };
        let mut run = |f: &FnDecl| match exec
            .call_fn(
                &f.sig.name,
                vec![Val::Slice(vec![]); f.sig.params.len()],
                None,
            )
            .ok()?
        {
            Val::Bool(b) => Some(b),
            _ => None,
        };
        let (observed, expected) = (run(decl)?, run(helper)?);
        if observed == expected {
            return None;
        }
        ProofStatus::Refuted {
            counterexample: ValidatedCounterexample {
                validated: true,
                inputs: params
                    .into_iter()
                    .map(|n| (n.to_owned(), "[]".to_owned()))
                    .collect(),
                observed: BTreeMap::from([("ret".into(), observed.to_string())]),
                expected: BTreeMap::from([("ret".into(), expected.to_string())]),
            },
        }
    };
    let (code, kind, message) = match status {
        ProofStatus::Proven { .. } => (
            "V0104",
            "postcondition_proven",
            format!("Return value equals the expanded ghost predicate `{alias}`."),
        ),
        ProofStatus::Refuted { .. } => (
            "V0104",
            "postcondition_failed",
            format!("Return value differs from `{alias}` on empty byte strings."),
        ),
        ProofStatus::Unknown { .. } => (
            "V0402",
            "certificate_invalid",
            "Ghost predicate equality failed kernel replay.".into(),
        ),
    };
    Some(ObligationResult {
        code,
        kind,
        message,
        span: decl.sig.span,
        contract_span: Some(ens.span),
        status,
    })
}

/// A public ghost accessor can describe private state without adding an executable
/// getter. Expand only the defining expression of a bound, unary field projection.
pub(super) fn projection(f: &FnDecl) -> Option<&str> {
    let [
        Param::Named {
            name,
            mode: ParamMode::In,
            ..
        },
    ] = f.sig.params.as_slice()
    else {
        return None;
    };
    if !f.sig.generics.is_empty()
        || !f.sig.effects.is_empty()
        || !f.sig.contracts.is_empty()
        || !f.body.stmts.is_empty()
    {
        return None;
    }
    let ExprKind::Field {
        target,
        name: field,
    } = &f.body.tail.as_ref()?.kind
    else {
        return None;
    };
    matches!(&target.kind, ExprKind::Ident(base) if base == name).then_some(field)
}

pub(super) fn expand_projections<'a>(
    sig: &'a FnSig,
    callees: &Callees<'_>,
) -> std::borrow::Cow<'a, FnSig> {
    use trout_syntax::visit::{self, VisitMut};
    struct Expand<'a, 'b>(&'a Callees<'b>);
    impl VisitMut for Expand<'_, '_> {
        // Block-local bindings have their own scope. Leave these to the ordinary prover.
        fn block(&mut self, _: &mut Block) {}
        fn expr(&mut self, expr: &mut Expr) {
            visit::walk_expr_mut(expr, self);
            let ExprKind::Call { callee, args } = &expr.kind else {
                return;
            };
            let ExprKind::Ident(name) = &callee.kind else {
                return;
            };
            let [arg] = args.as_slice() else { return };
            if arg.mode == ParamMode::In
                && matches!(arg.expr.kind, ExprKind::Ident(_) | ExprKind::SelfRef)
                && let Some(field) = self.0.projected_field(name)
            {
                expr.kind = ExprKind::Field {
                    target: Box::new(arg.expr.clone()),
                    name: field.into(),
                };
            }
        }
    }
    let mut output = std::borrow::Cow::Borrowed(sig);
    for (i, c) in sig.contracts.iter().enumerate() {
        let mut has_projection = false;
        visit::expr(&c.expr, &mut |e| {
            if let ExprKind::Call { callee, .. } = &e.kind
                && let ExprKind::Ident(name) = &callee.kind
                && callees.projected_field(name).is_some()
            {
                has_projection = true;
            }
        });
        if has_projection {
            Expand(callees).expr(&mut output.to_mut().contracts[i].expr);
        }
    }
    output
}
