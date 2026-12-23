//! Check the authority of synchronous calls, including callbacks and simulator entry points.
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
            let allowed: BTreeSet<_> = f.sig.effects.iter().map(|e| e.name.as_str()).collect();
            let mut report = |msg: String, span: Span| {
                out.push(CheckDiagnostic {
                    code: "E0316",
                    severity: "error",
                    symbol: f.sig.name.clone(),
                    message: msg,
                    span,
                })
            };
            for e in &f.sig.effects {
                if sim && matches!(e.name.as_str(), "Env" | "IO" | "FFI") {
                    report(
                        format!("{} needs an explicit simulator mock", e.name),
                        e.span,
                    );
                }
            }
            visit::block(&f.body, &mut |e| {
                if let ExprKind::Closure { body, .. } = &e.kind {
                    visit::expr(body, &mut |x| {
                        let suspends = match &x.kind {
                            ExprKind::Await(_) | ExprKind::AsyncScope { .. } => true,
                            ExprKind::Call { callee, .. } => name(callee)
                                .and_then(|n| sigs.get(&n))
                                .is_some_and(|s| s.effects.iter().any(|e| e.name == "Async")),
                            _ => false,
                        };
                        if suspends {
                            report(
                                "synchronous callback cannot suspend or call an Async function"
                                    .into(),
                                x.span,
                            );
                        }
                    });
                }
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
                if let Some(sig) = sigs.get(&n) {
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
                                "ownership transfer requires a move argument".into(),
                                arg.span,
                            );
                        }
                    }
                }
                for eff in required {
                    if sim && matches!(eff, "IO" | "Env" | "FFI") {
                        report(format!("{eff} needs an explicit simulator mock"), e.span);
                    } else if !allowed.contains(eff) {
                        report(format!("call to {n} requires ! {eff}"), e.span);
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
