//! Check the authority of calls, effect-polymorphic callbacks, and simulator entry points.
use crate::checker::CheckDiagnostic;
use std::collections::{BTreeMap, BTreeSet};
use trout_syntax::{ast::*, span::Span, visit};

fn name(e: &Expr) -> Option<String> {
    match &e.kind {
        ExprKind::Ident(n) | ExprKind::Field { name: n, .. } => Some(n.clone()),
        ExprKind::Path(p) => Some(p.display_str()),
        ExprKind::Bracket { target, .. } => name(target),
        _ => None,
    }
}
fn system(n: &str) -> bool {
    matches!(
        n,
        "FS" | "IO" | "Env" | "FFI" | "Clock" | "Rand" | "Net" | "Async"
    )
}
fn host(n: &str) -> Option<&str> {
    if n.starts_with("core::clock_") {
        Some("Clock")
    } else if n.starts_with("core::rand_") {
        Some("Rand")
    } else if n.starts_with("core::net_") {
        Some("Net")
    } else if n.starts_with("core::fs_") {
        Some("FS")
    } else if n.starts_with("core::io_") {
        Some("IO")
    } else if n.starts_with("core::env_") {
        Some("Env")
    } else {
        None
    }
}
fn sig_has_async(sig: &FnSig) -> bool {
    sig.effects.iter().any(|e| {
        e.name == "Async"
            || sig.generics.iter().any(|g| {
                g.is_effect
                    && g.name == e.name
                    && g.bounds.iter().any(|b| b.last_ident() == "Async")
            })
    })
}
fn callback_async_mode(sig: &FnSig, fn_effects: &[EffectSpec]) -> CallbackAsyncMode {
    let mut saw_sync_bound = false;
    for e in fn_effects {
        if e.name == "Async" {
            return CallbackAsyncMode::Allowed;
        }
        if let Some(g) = sig
            .generics
            .iter()
            .find(|g| g.is_effect && g.name == e.name)
        {
            if g.bounds.iter().any(|b| b.last_ident() == "Sync") {
                saw_sync_bound = true;
            } else {
                return CallbackAsyncMode::Allowed;
            }
        }
    }
    if saw_sync_bound {
        CallbackAsyncMode::SyncBounded
    } else {
        CallbackAsyncMode::SyncOnly
    }
}
#[derive(Clone, Copy, PartialEq, Eq)]
enum CallbackAsyncMode {
    Allowed,
    SyncBounded,
    SyncOnly,
}
fn expr_suspends(
    expr: &Expr,
    sigs: &BTreeMap<String, FnSig>,
    async_closure_vars: &BTreeSet<String>,
) -> bool {
    let mut found = false;
    visit::expr(expr, &mut |x| {
        if found {
            return;
        }
        match &x.kind {
            ExprKind::Await(_) | ExprKind::AsyncScope { .. } => found = true,
            ExprKind::Call { callee, args } => {
                if let ExprKind::Bracket { items, .. } = &callee.kind
                    && items
                        .iter()
                        .any(|it| matches!(it, BracketItem::Effect(e) if e.name == "Async"))
                {
                    found = true;
                    return;
                }
                if let Some(n) = name(callee) {
                    if n == "core::clock_sleep"
                        || async_closure_vars.contains(&n)
                        || sigs.get(&n).is_some_and(sig_has_async)
                    {
                        found = true;
                        return;
                    }
                    if let Some(sig) = sigs.get(&n) {
                        for (arg, param) in args.iter().zip(&sig.params) {
                            if let Param::Named {
                                ty:
                                    ParamType::Type(TypeExpr {
                                        kind: TypeKind::Fn { effects, .. },
                                        ..
                                    }),
                                ..
                            } = param
                                && callback_async_mode(sig, effects) == CallbackAsyncMode::Allowed
                                && arg_is_async_callback(&arg.expr, sigs, async_closure_vars)
                            {
                                found = true;
                                return;
                            }
                        }
                    }
                }
            }
            _ => {}
        }
    });
    found
}
fn arg_is_async_callback(
    expr: &Expr,
    sigs: &BTreeMap<String, FnSig>,
    async_closure_vars: &BTreeSet<String>,
) -> bool {
    match &expr.kind {
        ExprKind::Closure { body, .. } => expr_suspends(body, sigs, async_closure_vars),
        ExprKind::Ident(n) => {
            async_closure_vars.contains(n) || sigs.get(n).is_some_and(sig_has_async)
        }
        ExprKind::Path(p) => sigs
            .get(&p.display_str())
            .or_else(|| sigs.get(p.last_ident()))
            .is_some_and(sig_has_async),
        _ => false,
    }
}
fn collect_async_closure_vars(
    blk: &Block,
    sigs: &BTreeMap<String, FnSig>,
    out: &mut BTreeSet<String>,
) {
    for st in &blk.stmts {
        if let StmtKind::Let { pattern, value, .. } = &st.kind
            && let ExprKind::Closure { body, .. } = &value.kind
            && expr_suspends(body, sigs, out)
            && let Pattern::Ident(n, _) | Pattern::MutIdent(n, _) = pattern
        {
            out.insert(n.clone());
        }
    }
}
pub(super) fn check(
    files: &[SourceFile],
    sigs: &BTreeMap<String, FnSig>,
    out: &mut Vec<CheckDiagnostic>,
) {
    let mut externs = BTreeSet::new();
    for item in files.iter().flat_map(|f| &f.items) {
        if let TopItemKind::ExternBlock(b) = &item.kind {
            externs.extend(b.fns.iter().map(|s| s.name.as_str()));
        }
    }
    for file in files {
        let simulations: BTreeSet<_> = file
            .items
            .iter()
            .filter(|i| i.attrs.iter().any(|a| a.name == "sim_test"))
            .filter_map(|i| {
                if let TopItemKind::Fn(d) = &i.kind {
                    Some(d.sig.name.as_str())
                } else {
                    None
                }
            })
            .collect();
        for f in visit::functions(file) {
            let sim = simulations.contains(f.sig.name.as_str());
            let mut allowed: BTreeSet<&str> =
                f.sig.effects.iter().map(|e| e.name.as_str()).collect();
            if sig_has_async(&f.sig) {
                allowed.insert("Async");
            }
            let mut async_closure_vars = BTreeSet::new();
            collect_async_closure_vars(&f.body, sigs, &mut async_closure_vars);

            let mut report = |code: &'static str, msg: String, span: Span| {
                out.push(CheckDiagnostic {
                    code,
                    severity: "error",
                    symbol: f.sig.name.clone(),
                    message: msg,
                    span,
                })
            };
            for e in &f.sig.effects {
                if sim && matches!(e.name.as_str(), "Env" | "IO" | "FFI") {
                    report(
                        "E0316",
                        format!("{} needs an explicit simulator mock", e.name),
                        e.span,
                    );
                }
            }
            visit::block(&f.body, &mut |e| {
                let ExprKind::Call { callee, args } = &e.kind else {
                    return;
                };
                let Some(n) = name(callee) else {
                    return;
                };
                let mut required = BTreeSet::new();
                if let Some(effect) = host(&n) {
                    required.insert(effect);
                }
                if n == "core::clock_sleep" {
                    required.insert("Async");
                }
                if n == "println" {
                    required.insert("IO");
                }
                if externs.contains(n.as_str()) {
                    required.insert("FFI");
                }
                if let ExprKind::Bracket { items, .. } = &callee.kind {
                    for it in items {
                        if let BracketItem::Effect(eff) = it
                            && system(eff.name.as_str())
                        {
                            required.insert(eff.name.as_str());
                        }
                    }
                }
                if let Some(sig) = sigs.get(&n) {
                    if sig_has_async(sig) {
                        required.insert("Async");
                    }
                    required.extend(
                        sig.effects
                            .iter()
                            .map(|e| e.name.as_str())
                            .filter(|n| system(n)),
                    );
                    for (arg, param) in args.iter().zip(&sig.params) {
                        if let Param::Named {
                            mode: ParamMode::Move,
                            ..
                        } = param
                            && arg.mode != ParamMode::Move
                        {
                            report(
                                "E0316",
                                "ownership transfer requires a move argument".into(),
                                arg.span,
                            );
                        }
                        if let Param::Named {
                            ty:
                                ParamType::Type(TypeExpr {
                                    kind:
                                        TypeKind::Fn {
                                            effects: cb_effs, ..
                                        },
                                    ..
                                }),
                            ..
                        } = param
                        {
                            // Propagate ambient effects from named function references passed as callbacks
                            let named_cb_sig = match &arg.expr.kind {
                                ExprKind::Ident(cb_name) => sigs.get(cb_name),
                                ExprKind::Path(p) => sigs
                                    .get(&p.display_str())
                                    .or_else(|| sigs.get(p.last_ident())),
                                _ => None,
                            };
                            if let Some(cb_sig) = named_cb_sig {
                                if sig_has_async(cb_sig) {
                                    required.insert("Async");
                                }
                                required.extend(
                                    cb_sig
                                        .effects
                                        .iter()
                                        .map(|e| e.name.as_str())
                                        .filter(|eff| system(eff)),
                                );
                            }
                            if arg_is_async_callback(&arg.expr, sigs, &async_closure_vars) {
                                match callback_async_mode(sig, cb_effs) {
                                    CallbackAsyncMode::Allowed => {
                                        required.insert("Async");
                                    }
                                    CallbackAsyncMode::SyncBounded => {
                                        report(
                                            "E0313",
                                            "cannot pass Async callback to sync-bounded effect parameter"
                                                .into(),
                                            arg.span,
                                        );
                                    }
                                    CallbackAsyncMode::SyncOnly => {
                                        report(
                                            "E0316",
                                            "synchronous callback cannot suspend or call an Async function"
                                                .into(),
                                            arg.span,
                                        );
                                    }
                                }
                            }
                        }
                    }
                }
                for eff in required {
                    if sim && matches!(eff, "IO" | "Env" | "FFI") {
                        report(
                            "E0316",
                            format!("{eff} needs an explicit simulator mock"),
                            e.span,
                        );
                    } else if !allowed.contains(eff) {
                        report("E0316", format!("call to {n} requires ! {eff}"), e.span);
                    }
                }
            });
            super::linear::check(f, file.std_module.as_deref(), sigs, out);
        }
    }
}

#[cfg(test)]
mod tests {
    use crate::{CheckOptions, check_workspace};
    use trout_syntax::parse_source;

    #[test]
    fn helper_cannot_hide_native_ffi_from_a_simulation() {
        let file = parse_source(
            r#"trusted extern "C" {fn host()->i64 ! FFI}
            fn hidden()->i64 {host()}
            @sim_test
            fn test(){let _=hidden()}"#,
        )
        .unwrap();
        let result = check_workspace(&[file], &["host".into()], CheckOptions::default());
        assert!(
            result
                .diagnostics
                .iter()
                .any(|d| d.code == "E0316" && d.message.contains("FFI"))
        );
    }
}
