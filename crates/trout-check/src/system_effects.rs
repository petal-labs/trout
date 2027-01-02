//! Check the authority of calls, effect-polymorphic callbacks, and simulator entry points.
use crate::checker::{CallableSigs, CheckDiagnostic, ResolvedCalls, named, set_file};
use std::collections::{BTreeSet, HashMap};
use trout_syntax::{ast::*, span::Span, visit};

fn name(e: &Expr) -> Option<String> {
    match &e.kind {
        ExprKind::Ident(n) | ExprKind::Field { name: n, .. } => Some(n.clone()),
        ExprKind::Path(p) => Some(p.display_str()),
        ExprKind::Bracket { target, .. } | ExprKind::Grouped(target) => name(target),
        _ => None,
    }
}
pub(super) fn is_system_effect(n: &str) -> bool {
    matches!(
        n,
        "FS" | "IO" | "Env" | "FFI" | "Clock" | "Rand" | "Net" | "Async" | "Process" | "Thread"
    )
}
fn system(n: &str) -> bool {
    is_system_effect(n)
}

// The module linker reserves std__ names. These calls have a defined,
// host-independent simulator result: Unsupported for env, false for TTY.
fn simulated_probe(n: &str) -> Option<&'static str> {
    match n {
        "std__env__vars"
        | "std__env__set_var"
        | "std__env__remove_var"
        | "std__env__set_current_dir"
        | "std__env__current_exe"
        | "std__env__temp_dir"
        | "std__env__home_dir" => Some("Env"),
        "std__io__is_tty_stdin" | "std__io__is_tty_stdout" | "std__io__is_tty_stderr" => Some("IO"),
        _ => None,
    }
}
pub(super) fn host_effects(n: &str) -> &'static [&'static str] {
    match n {
        n if n.starts_with("core::thread_") || n.starts_with("core::executor_") => &["Thread"],
        "core::env_set_dir" => &["Env", "FS"],
        "core::net_readv" | "core::net_writev" => &["Async", "Net"],
        "core::fs_mmap_open" => &["FS", "Mem"],
        "core::fs_mmap_view" | "core::fs_mmap_length" | "core::fs_mmap_close" => &["Mem"],
        "core::signal_listen" => &["Process"],
        "core::signal_wait" => &["Process", "Async"],
        "core::net_tls_system" => &["Net", "FS", "Env"],
        "core::net_tls_cert_file"
        | "core::net_tls_mutual_root_file"
        | "core::net_tls_client_ca_file" => &["Net", "FS"],
        "core::net_tls_key_file" => &["Net", "FS", "Rand"],
        "core::net_tls_name" | "core::net_tls_key" => &["Net", "Rand"],
        "core::net_tls_connect"
        | "core::net_tls_accept"
        | "core::net_tls_accept_raw"
        | "core::net_tls_handshake" => &["Async", "Net", "Rand", "Clock"],
        "core::net_tls_send"
        | "core::net_tls_recv"
        | "core::net_tls_close"
        | "core::net_unix_connect"
        | "core::net_peek"
        | "core::net_resolve" => &["Async", "Net"],
        "core::ed25519_generate"
        | "core::ecdsa_p256_generate"
        | "core::ecdsa_p384_generate"
        | "core::x25519_generate"
        | "core::ml_dsa65_generate"
        | "core::ml_dsa87_generate"
        | "core::secret_generate" => &["Rand"],
        "core::channel_wait_send" | "core::channel_wait_recv" => &["Async"],
        n if n.starts_with("core::coop_") || n.starts_with("core::blocking_") => &["Async"],
        "core::fs_read_async" => &["Async", "FS"],
        "core::clock_sleep" | "core::clock_sleep_ns" => &["Clock", "Async"],
        n if n.starts_with("core::process_") => &["Process"],
        "println" => &["IO"],
        n if n.starts_with("core::clock_") => &["Clock"],
        n if n.starts_with("core::rand_") => &["Rand"],
        n if n.starts_with("core::net_") => &["Net"],
        n if n.starts_with("core::fs_") => &["FS"],
        n if n.starts_with("core::io_") => &["IO"],
        n if n.starts_with("core::env_") => &["Env"],
        _ => &[],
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
/// What a call in one file reaches: the typed resolver's method when it found one (the one
/// method a concrete receiver runs, or a bounded spec's), else the signature `sigs` names.
#[derive(Clone, Copy)]
struct Calls<'a> {
    sigs: &'a CallableSigs,
    resolved: &'a ResolvedCalls,
    file_idx: usize,
}

impl<'a> Calls<'a> {
    fn resolved_method(&self, call: &Expr) -> Option<&'a crate::checker::ResolvedCall> {
        self.resolved
            .get(&(self.file_idx, call.span))
            .filter(|r| r.method.is_some())
    }

    /// The signature the call `call` (with callee `callee`) reaches.
    fn sig(&self, call: &Expr, callee: &Expr) -> Option<&'a FnSig> {
        match self.resolved_method(call) {
            Some(r) => r.method.as_ref().map(|m| &m.signature),
            None => self.sigs.callee(callee),
        }
    }

    /// Whether the call `call` (with callee `callee`) reaches an `Async` function.
    fn is_async(&self, call: &Expr, callee: &Expr) -> bool {
        match self.resolved_method(call) {
            Some(r) => {
                r.effects.iter().any(|e| e == "Async")
                    || r.method
                        .as_ref()
                        .is_some_and(|m| sig_has_async(&m.signature))
            }
            None => self.sigs.callee(callee).is_some_and(sig_has_async),
        }
    }
}

fn expr_suspends(expr: &Expr, calls: Calls<'_>, async_closure_vars: &BTreeSet<String>) -> bool {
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
                    if host_effects(&n).contains(&"Async")
                        || async_closure_vars.contains(&n)
                        || calls.is_async(x, callee)
                    {
                        found = true;
                        return;
                    }
                    if let Some(sig) = calls.sig(x, callee) {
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
                                && arg_is_async_callback(&arg.expr, calls, async_closure_vars)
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
    calls: Calls<'_>,
    async_closure_vars: &BTreeSet<String>,
) -> bool {
    let sigs = calls.sigs;
    match &expr.kind {
        ExprKind::Closure { body, .. } => expr_suspends(body, calls, async_closure_vars),
        ExprKind::Ident(n) => {
            async_closure_vars.contains(n) || sigs.value(expr).is_some_and(sig_has_async)
        }
        ExprKind::Path(_) => sigs.value(expr).is_some_and(sig_has_async),
        _ => false,
    }
}
fn collect_async_closure_vars(blk: &Block, calls: Calls<'_>, out: &mut BTreeSet<String>) {
    for st in &blk.stmts {
        if let StmtKind::Let { pattern, value, .. } = &st.kind
            && let ExprKind::Closure { body, .. } = &value.kind
            && expr_suspends(body, calls, out)
            && let Pattern::Ident(n, _) | Pattern::MutIdent(n, _) = pattern
        {
            out.insert(n.clone());
        }
    }
}
pub(super) fn check(
    files: &[SourceFile],
    policy: &crate::pkg::PackagePolicy,
    sigs: &CallableSigs,
    resolved_calls: &ResolvedCalls,
    out: &mut Vec<CheckDiagnostic>,
) {
    let probes: HashMap<_, _> = files
        .iter()
        .filter(|file| file.bundled_std)
        .flat_map(visit::functions)
        .filter_map(|f| Some((f.sig.name.as_str(), simulated_probe(&f.sig.name)?)))
        .collect();
    let mut externs = BTreeSet::new();
    for item in files.iter().flat_map(|f| &f.items) {
        if let TopItemKind::ExternBlock(b) = &item.kind {
            externs.extend(b.fns.iter().map(|s| s.name.as_str()));
        }
    }
    for (file_idx, file) in files.iter().enumerate() {
        let found = out.len();
        // Constants are expanded at each use. Contracts and invariants may also execute.
        // These contexts have no effect signature, even when their package holds a grant.
        super::declaration_exprs::walk(file, |_| false, false, &mut |owner, e| {
            let call = match &e.kind {
                ExprKind::Call { callee, .. } => resolved_calls
                    .get(&(file_idx, e.span))
                    .and_then(|r| r.method.as_ref().map(|m| &m.signature))
                    .or_else(|| sigs.callee(callee)),
                _ => sigs.value(e),
            };
            for effect in ["Process", "Thread", "FFI"] {
                let intrinsic = matches!(&e.kind, ExprKind::Path(p) if host_effects(&p.display_str()).contains(&effect));
                if intrinsic || call.is_some_and(|s| s.effects.iter().any(|eff| eff.name == effect))
                {
                    out.push(CheckDiagnostic {
                        file: None,
                        code: "E0316",
                        severity: "error",
                        symbol: owner.into(),
                        message: format!(
                            "{effect} operations are unavailable in constants and contracts"
                        ),
                        span: e.span,
                    });
                }
            }
        });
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
            let calls = Calls {
                sigs,
                resolved: resolved_calls,
                file_idx,
            };
            let mut async_closure_vars = BTreeSet::new();
            collect_async_closure_vars(&f.body, calls, &mut async_closure_vars);

            let mut report = |code: &'static str, msg: String, span: Span| {
                out.push(CheckDiagnostic {
                    file: None,
                    code,
                    severity: "error",
                    symbol: f.sig.name.clone(),
                    message: msg,
                    span,
                })
            };
            // Even a root package must opt in before it may start arbitrary programs.
            // Linked standard modules supply implementations; their callers carry the effect.
            if !file.bundled_std
                && allowed.contains("Process")
                && !policy.allows_process(file.package_id.as_deref())
            {
                report(
                    "E0317",
                    "the root trout.toml must grant Process to this package in [capabilities]"
                        .into(),
                    f.sig.span,
                );
            }
            let mut simulated_effects = BTreeSet::new();
            visit::block(&f.body, &mut |e| {
                let ExprKind::Call { callee, args } = &e.kind else {
                    // A named function used as a callback or local value still carries its authority.
                    if matches!(&e.kind, ExprKind::Ident(n) if n.starts_with("std__process__") || n.starts_with("std__signal__"))
                        && !allowed.contains("Process")
                        && sigs
                            .value(e)
                            .is_some_and(|sig| sig.effects.iter().any(|eff| eff.name == "Process"))
                    {
                        report(
                            "E0316",
                            "process function reference requires ! Process".into(),
                            e.span,
                        );
                    }
                    return;
                };
                let Some(n) = name(callee) else {
                    return;
                };
                let mut required: BTreeSet<&str> = host_effects(&n).iter().copied().collect();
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
                let resolved = resolved_calls.get(&(file_idx, e.span));
                if let Some(res) = resolved {
                    required.extend(res.effects.iter().map(String::as_str));
                }
                let signature = resolved
                    .and_then(|r| r.method.as_ref().map(|m| &m.signature))
                    .or_else(|| sigs.callee(callee));
                if let Some(sig) = signature {
                    if !resolved.is_some_and(|r| r.method.is_some()) {
                        if sig_has_async(sig) {
                            required.insert("Async");
                        }
                        required.extend(
                            sig.effects
                                .iter()
                                .map(|e| e.name.as_str())
                                .filter(|n| system(n)),
                        );
                    }
                    for (arg, param) in args.iter().zip(&sig.params) {
                        if let Param::Named {
                            mode: ParamMode::Move,
                            ..
                        } = param
                            && arg.mode != ParamMode::Move
                        {
                            report(
                                "E0316",
                                format!(
                                    "ownership transfer requires a move argument{}",
                                    named(&arg.expr)
                                ),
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
                            let named_cb_sig = sigs.value(&arg.expr);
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
                            if arg_is_async_callback(&arg.expr, calls, &async_closure_vars) {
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
                    let has_mock = sim && probes.get(n.as_str()).copied() == Some(eff);
                    if has_mock {
                        simulated_effects.insert(eff.to_owned());
                    }
                    if sim && !has_mock && matches!(eff, "IO" | "Env" | "FFI") {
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
            for e in &f.sig.effects {
                if sim
                    && matches!(e.name.as_str(), "Env" | "IO" | "FFI")
                    && !simulated_effects.contains(&e.name)
                {
                    report(
                        "E0316",
                        format!("{} needs an explicit simulator mock", e.name),
                        e.span,
                    );
                }
            }
            super::linear::check(f, file, sigs, out);
            crate::bytes_freeze::check(f, sigs, file_idx, resolved_calls, out);
        }
        set_file(&mut out[found..], file_idx);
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
