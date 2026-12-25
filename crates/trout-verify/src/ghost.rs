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

fn imported<'a>(sig: &FnSig, alias: &str, files: &'a [SourceFile]) -> Option<&'a FnDecl> {
    let mut specs = files.iter().flat_map(|file| {
        file.items.iter().filter_map(move |item| {
            let TopItemKind::Spec(sp) = &item.kind else {
                return None;
            };
            sp.members
                .iter()
                .any(|m| matches!(&m.kind, SpecMemberKind::FnSig(s) if std::ptr::eq(s, sig)))
                .then_some((file, sp))
        })
    });
    let (owner, spec) = specs.next()?;
    let mut imports = spec.members.iter().filter_map(|m| match &m.kind {
        SpecMemberKind::Import(i) if i.alias.as_deref().unwrap_or(i.path.last_ident()) == alias => {
            Some(i.path.last_ident())
        }
        _ => None,
    });
    let name = imports.next()?;
    if imports.next().is_some() || name == "hmac_eq" || alias == "hmac_eq" {
        return None;
    }

    // The lock resolves external ghost helpers by leaf name. Require a unique
    // public binding in this package. §10.5 uses hmac_eq as an opaque pure
    // predicate on Bytes. A user declaration must go through normal call checks.
    let conflicts = |n: &str| n == name || n == alias || n == "hmac_eq";
    let mut helper = None;
    for file in files {
        if file
            .imports
            .iter()
            .any(|i| conflicts(i.alias.as_deref().unwrap_or(i.path.last_ident())))
        {
            return None;
        }
        for item in &file.items {
            match &item.kind {
                TopItemKind::GhostFn(f) if f.sig.name == name => {
                    if file.package_id != owner.package_id
                        || !item.is_pub
                        || !item.attrs.is_empty()
                        || helper.is_some()
                    {
                        return None;
                    }
                    helper = Some(f);
                }
                TopItemKind::Fn(f) | TopItemKind::GhostFn(f) if conflicts(&f.sig.name) => {
                    return None;
                }
                TopItemKind::ExternBlock(b) if b.fns.iter().any(|f| conflicts(&f.name)) => {
                    return None;
                }
                TopItemKind::Spec(s) => {
                    for m in &s.members {
                        match &m.kind {
                            SpecMemberKind::FnSig(s) if conflicts(&s.name) => return None,
                            SpecMemberKind::GhostFn(f) if conflicts(&f.sig.name) => return None,
                            _ => {}
                        }
                    }
                }
                TopItemKind::Impl(i) => {
                    for m in &i.members {
                        match &m.kind {
                            ImplMemberKind::Fn(f) | ImplMemberKind::GhostFn(f)
                                if conflicts(&f.sig.name) =>
                            {
                                return None;
                            }
                            ImplMemberKind::Import(i)
                                if conflicts(i.alias.as_deref().unwrap_or(i.path.last_ident())) =>
                            {
                                return None;
                            }
                            _ => {}
                        }
                    }
                }
                _ => {}
            }
        }
    }
    helper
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
    files: &[SourceFile],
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
    let helper = imported(sig, alias, files)?;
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
        prove_via_alethe(
            &cert,
            &signature(params.len()),
            &goal,
            hash,
            policy,
            ProofTier::Tier0Builtin,
        )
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
        evidence: crate::tier0_evidence(&status),
        status,
    })
}
