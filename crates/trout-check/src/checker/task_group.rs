//! P0 ownership, effect, and signature validation for scoped homogeneous dynamic task groups.
use super::*;

/// Connection handle types permitted for single-owner handoff into a dynamic task group in P0.
pub fn group_connection_handle(name: &str) -> bool {
    matches!(
        name,
        "std__net__TcpStream" | "std__tls__TlsStream" | "std__net__UnixStream"
    )
}

fn is_disallowed_view_or_pool(name: &str) -> bool {
    matches!(
        name,
        "Str"
            | "Bytes"
            | "Slice"
            | "Chunk"
            | "StackPool"
            | "SlotPool"
            | "SlicePool"
            | "ArenaPool"
            | "SharedPool"
            | "TaskPool"
            | "std__channel__Channel"
            | "std__channel__Oneshot"
    ) || name.starts_with("dyn ")
}

impl CallChecker<'_> {
    /// Pure by-value data allowed in task-group context (`Ctx`), results (`Out`, `E`),
    /// and by-value inputs (`In`). Rejects pools, views, channels, and linear handles.
    pub(super) fn is_group_by_value(&self, ty: &ValueType, depth: usize) -> bool {
        if depth > 64 {
            return false;
        }
        if ty.is_integer() || matches!(ty.name.as_str(), "bool" | "f32" | "f64" | "char" | "()") {
            return ty.args.iter().all(|a| self.is_group_by_value(a, depth + 1));
        }
        if is_disallowed_view_or_pool(&ty.name) || crate::linear_handle(&ty.name) {
            return false;
        }
        if crate::thread_handle(&ty.name) {
            return true;
        }
        if self
            .generics
            .iter()
            .any(|g| !g.is_effect && g.name == ty.name)
        {
            // Generic type parameters in generic wrappers (e.g. `H: Handler`) are checked
            // again on concrete specialization in MIR lowering.
            return true;
        }
        if let Some(s) = self.index.structs.get(&ty.name) {
            if s.region.is_some() {
                return false;
            }
            let bindings: BTreeMap<String, ValueType> = s
                .generics
                .iter()
                .filter(|g| !g.is_effect)
                .map(|g| g.name.clone())
                .zip(ty.args.iter().cloned())
                .collect();
            return s.fields.iter().all(|f| {
                ValueType::from_ast(&f.ty, &bindings)
                    .is_some_and(|t| self.is_group_by_value(&t, depth + 1))
            });
        }
        if let Some(e) = self.index.enums.get(&ty.name) {
            let bindings: BTreeMap<String, ValueType> = e
                .generics
                .iter()
                .filter(|g| !g.is_effect)
                .map(|g| g.name.clone())
                .zip(ty.args.iter().cloned())
                .collect();
            return e.variants.iter().all(|v| {
                v.fields.iter().all(|f| {
                    ValueType::from_ast(f, &bindings)
                        .is_some_and(|t| self.is_group_by_value(&t, depth + 1))
                })
            });
        }
        if matches!(ty.name.as_str(), "Option" | "Result") {
            return ty.args.iter().all(|a| self.is_group_by_value(a, depth + 1));
        }
        false
    }

    /// P0 task-group input ownership subset: pure by-value data OR a uniquely owned
    /// connection handle (`TcpStream`, `TlsStream`, `UnixStream`).
    pub(super) fn is_group_input(&self, ty: &ValueType) -> bool {
        group_connection_handle(&ty.name) || self.is_group_by_value(ty, 0)
    }

    fn describe_disallowed_input(ty: &ValueType) -> String {
        if matches!(
            ty.name.as_str(),
            "std__net__TcpListener"
                | "std__tls__TlsListener"
                | "std__net__UnixListener"
                | "std__net__UdpSocket"
        ) {
            format!(
                "task group child cannot capture or receive listener/socket `{}`; keep listeners in the owning scope and hand off accepted streams",
                ty.name
            )
        } else if matches!(
            ty.name.as_str(),
            "StackPool" | "SlotPool" | "SlicePool" | "ArenaPool" | "SharedPool" | "TaskPool"
        ) {
            format!(
                "task group child cannot share mutable pool cursor `{}`; allocate a disjoint pool inside the child",
                ty.name
            )
        } else if matches!(ty.name.as_str(), "Str" | "Bytes" | "Slice" | "Chunk") {
            format!(
                "task group child cannot receive borrowed view `{}` across task slot boundary",
                ty.name
            )
        } else {
            format!(
                "type `{}` is outside the P0 task group ownership subset (allowed: by-value data or uniquely owned TcpStream/TlsStream/UnixStream)",
                ty.name
            )
        }
    }

    pub(super) fn check_task_group_call(
        &mut self,
        call_span: Span,
        method: &str,
        explicit: &[BracketItem],
        args: &[CallArg],
    ) -> Result<Option<ValueType>, String> {
        let with_ctx = method == "group_with";
        let expected_args = if with_ctx { 4 } else { 3 };
        if args.len() != expected_args {
            return Err(format!(
                "scope.{method} expects {expected_args} arguments, got {}",
                args.len()
            ));
        }
        // Arg 0: mut frames: @stack
        let frames_arg = &args[0];
        if frames_arg.mode != ParamMode::Mut {
            return Err(format!(
                "scope.{method} requires a mutable backing stack pool (`mut frames`)"
            ));
        }
        if let Some(ft) = self.types.get(&frames_arg.expr.span)
            && ft.name != "StackPool"
        {
            return Err(format!(
                "scope.{method} backing storage must be a `StackPool` (`@stack`), got `{}`",
                ft.name
            ));
        }
        // Arg 1: capacity: integer
        let cap_arg = &args[1];
        if let Some(ct) = self.types.get(&cap_arg.expr.span)
            && !ct.is_integer()
        {
            return Err(format!(
                "scope.{method} capacity must be an integer, got `{}`",
                ct.name
            ));
        }
        // Optional Arg 2: pure by-value context
        let ctx_ty = if with_ctx {
            let ct = self.types.get(&args[2].expr.span).cloned();
            if let Some(t) = &ct
                && !self.is_group_by_value(t, 0)
            {
                return Err(format!(
                    "scope.group_with context `{}` must be pure by-value data without pools, views, or linear handles",
                    t.name
                ));
            }
            ct
        } else {
            None
        };

        let worker_arg = &args[if with_ctx { 3 } else { 2 }];
        let explicit_types: Vec<ValueType> = explicit
            .iter()
            .filter_map(|item| match item {
                BracketItem::Type(t) => ValueType::from_ast(t, &BTreeMap::new()),
                BracketItem::Expr(Expr {
                    kind: ExprKind::Ident(n),
                    ..
                }) => Some(ValueType::named(n)),
                _ => None,
            })
            .collect();

        let (in_ty, out_ty, err_ty, worker_effects) =
            self.check_group_worker(&worker_arg.expr, with_ctx, ctx_ty.as_ref(), &explicit_types)?;

        // Register a ResolvedCall carrying the worker's effects so the enclosing function's
        // effect and capability checkers enforce every effect the worker uses.
        self.resolved_calls.insert(
            (self.file_idx, call_span),
            ResolvedCall {
                effects: worker_effects,
                method: None,
            },
        );

        let group_ty = ValueType {
            name: "std__task__TaskGroup".into(),
            args: vec![in_ty, out_ty, err_ty],
        };
        Ok(Some(ValueType {
            name: "Result".into(),
            args: vec![group_ty, ValueType::named("std__task__GroupError")],
        }))
    }

    fn check_group_worker(
        &self,
        worker: &Expr,
        with_ctx: bool,
        ctx_ty: Option<&ValueType>,
        explicit_types: &[ValueType],
    ) -> Result<(ValueType, ValueType, ValueType, Vec<String>), String> {
        let (worker_base, worker_explicit) = match &worker.kind {
            ExprKind::Bracket { target, items } => {
                let ts: Vec<ValueType> = items
                    .iter()
                    .filter_map(|item| match item {
                        BracketItem::Type(t) => ValueType::from_ast(t, &BTreeMap::new()),
                        BracketItem::Expr(Expr {
                            kind: ExprKind::Ident(n),
                            ..
                        }) => Some(ValueType::named(n)),
                        _ => None,
                    })
                    .collect();
                (target.as_ref(), ts)
            }
            _ => (worker, Vec::new()),
        };

        match &worker_base.kind {
            ExprKind::Ident(n) if !self.locals.contains_key(n) => {
                let decl = self
                    .index
                    .functions
                    .get(n)
                    .ok_or_else(|| format!("unknown task group worker `{n}`"))?;
                self.check_named_group_worker(decl.sig, with_ctx, ctx_ty, &worker_explicit)
            }
            ExprKind::Path(p) => {
                let path = p.display_str().replace('.', "::");
                let key = match self.index.names.resolve(&path) {
                    crate::callable_keys::Resolution::Free(k)
                    | crate::callable_keys::Resolution::Path(k) => k.to_owned(),
                    _ => p.last_ident().to_owned(),
                };
                let decl = self
                    .index
                    .functions
                    .get(&key)
                    .or_else(|| self.index.statics.get(&key))
                    .ok_or_else(|| format!("unknown task group worker `{path}`"))?;
                self.check_named_group_worker(decl.sig, with_ctx, ctx_ty, &worker_explicit)
            }
            ExprKind::Closure { params, body } => {
                let expected_params = if with_ctx { 2 } else { 1 };
                if params.len() != expected_params {
                    return Err(format!(
                        "task group closure expects {expected_params} parameter(s), got {}",
                        params.len()
                    ));
                }
                // Check for forbidden implicit outer captures (shared cursors, listeners, views, outer locals).
                let mut captured: Option<String> = None;
                visit::expr(body, &mut |e| {
                    if captured.is_some() {
                        return;
                    }
                    if matches!(&e.kind, ExprKind::SelfRef) {
                        captured = Some("self".into());
                    } else if let ExprKind::Ident(n) = &e.kind
                        && self.locals.contains_key(n)
                        && !params.contains(n)
                    {
                        captured = Some(n.clone());
                    }
                });
                if let Some(cap_name) = captured {
                    return Err(format!(
                        "task group worker cannot capture outer binding `{cap_name}`; pass data explicitly through the task input or `group_with` context"
                    ));
                }

                let in_ty = explicit_types
                    .first()
                    .cloned()
                    .unwrap_or_else(|| ValueType::named("i64"));
                if !self.is_group_input(&in_ty) {
                    return Err(Self::describe_disallowed_input(&in_ty));
                }

                // Type-check closure body with typed parameters and collect its effects.
                let mut clocals = BTreeMap::new();
                if with_ctx {
                    clocals.insert(params[0].clone(), ctx_ty.cloned());
                    clocals.insert(params[1].clone(), Some(in_ty.clone()));
                } else {
                    clocals.insert(params[0].clone(), Some(in_ty.clone()));
                }
                let mut diagnostics = Vec::new();
                let mut calls = ResolvedCalls::new();
                let mut typed = (**body).clone();
                let expected_ret = if explicit_types.len() >= 3 {
                    Some(ValueType {
                        name: "Result".into(),
                        args: vec![explicit_types[1].clone(), explicit_types[2].clone()],
                    })
                } else {
                    None
                };
                let mut checker = CallChecker {
                    thread_library: self.thread_library,
                    generics: self.generics,
                    index: self.index,
                    file_idx: self.file_idx,
                    symbol: self.symbol,
                    locals: clocals,
                    types: HashMap::new(),
                    unit_calls: Default::default(),
                    std_code: self.std_code,
                    ret: expected_ret.clone(),
                    pending_variants: Vec::new(),
                    resolved_calls: &mut calls,
                    diagnostics: &mut diagnostics,
                    scope_var: None,
                };
                visit::VisitMut::expr(&mut checker, &mut typed);
                let mut ret_ty_opt = checker.types.get(&typed.span).cloned().or(expected_ret);
                if ret_ty_opt.is_none() {
                    let tail = match &typed.kind {
                        ExprKind::Block(b) => b.tail.as_deref().unwrap_or(&typed),
                        _ => &typed,
                    };
                    if let ExprKind::Call { callee, args } = &tail.kind
                        && let ExprKind::Ident(n) = &callee.kind
                        && let Some(a0) = args.first()
                    {
                        if n == "Ok" {
                            let ok_ty = checker
                                .types
                                .get(&a0.expr.span)
                                .cloned()
                                .unwrap_or_else(|| ValueType::named("i64"));
                            ret_ty_opt = Some(ValueType {
                                name: "Result".into(),
                                args: vec![ok_ty, ValueType::named("i64")],
                            });
                        } else if n == "Err" {
                            let err_ty = checker
                                .types
                                .get(&a0.expr.span)
                                .cloned()
                                .unwrap_or_else(|| ValueType::named("i64"));
                            ret_ty_opt = Some(ValueType {
                                name: "Result".into(),
                                args: vec![ValueType::named("()"), err_ty],
                            });
                        }
                    }
                }
                drop(checker);
                if let Some(err) = diagnostics.into_iter().next() {
                    return Err(err.message);
                }

                let ret_ty = ret_ty_opt.ok_or_else(|| {
                    "task group closure return type could not be inferred; specify explicit Result[Out, E] or use a named worker function".to_string()
                })?;
                let (out_ty, err_ty) = self.unpack_group_result(&ret_ty)?;

                let mut effects = BTreeSet::new();
                visit::expr(body, &mut |e| {
                    if matches!(&e.kind, ExprKind::Await(_) | ExprKind::AsyncScope { .. }) {
                        effects.insert("Async".to_string());
                    }
                    if let ExprKind::Call { callee, .. } = &e.kind {
                        if let Some(rc) = calls.get(&(self.file_idx, e.span)) {
                            for eff in &rc.effects {
                                if eff != "Alloc" {
                                    effects.insert(eff.clone());
                                }
                            }
                        }
                        let name = match &callee.kind {
                            ExprKind::Ident(n) => n.clone(),
                            ExprKind::Path(p) => p.display_str(),
                            _ => return,
                        };
                        for eff in crate::system_effects::host_effects(&name) {
                            effects.insert(eff.to_string());
                        }
                    }
                });
                Ok((in_ty, out_ty, err_ty, effects.into_iter().collect()))
            }
            _ => Err("task group worker must be a named function or a capture-free closure".into()),
        }
    }

    fn check_named_group_worker(
        &self,
        sig: &FnSig,
        with_ctx: bool,
        ctx_ty: Option<&ValueType>,
        worker_explicit: &[ValueType],
    ) -> Result<(ValueType, ValueType, ValueType, Vec<String>), String> {
        let expected_params = if with_ctx { 2 } else { 1 };
        if sig.params.len() != expected_params {
            return Err(format!(
                "task group worker `{}` expects {} parameter(s), got {}",
                sig.name,
                expected_params,
                sig.params.len()
            ));
        }

        // Build generic type bindings from explicit worker type args or ctx_ty.
        let type_generics: Vec<&str> = sig
            .generics
            .iter()
            .filter(|g| !g.is_effect)
            .map(|g| g.name.as_str())
            .collect();
        let mut bindings = BTreeMap::new();
        for (name, ty) in type_generics.iter().zip(worker_explicit.iter()) {
            bindings.insert((*name).to_string(), ty.clone());
        }
        if with_ctx
            && let (
                Some(Param::Named {
                    ty: ParamType::Type(pt),
                    ..
                }),
                Some(ct),
            ) = (sig.params.first(), ctx_ty)
        {
            bind_pattern_type(pt, ct, &type_generics, &mut bindings);
        }

        // Validate parameter modes and types.
        if with_ctx {
            let Param::Named { mode, ty, .. } = &sig.params[0] else {
                return Err("task group worker context parameter must be named".into());
            };
            if *mode == ParamMode::Mut {
                return Err("task group worker context parameter cannot be `mut`".into());
            }
            let ParamType::Type(pt) = ty else {
                return Err(
                    "task group worker cannot take a shared `@stack` pool parameter".into(),
                );
            };
            let resolved_ctx = ValueType::from_ast(pt, &bindings)
                .ok_or_else(|| "cannot resolve task group worker context type".to_string())?;
            if !self.is_group_by_value(&resolved_ctx, 0) {
                return Err(format!(
                    "task group worker context `{}` must be pure by-value data",
                    resolved_ctx.name
                ));
            }
        }

        let in_param = &sig.params[if with_ctx { 1 } else { 0 }];
        let Param::Named { mode, ty, .. } = in_param else {
            return Err("task group worker input parameter must be named".into());
        };
        let ParamType::Type(in_pt) = ty else {
            return Err(
                "task group worker cannot take a shared `@stack` pool parameter; allocate a disjoint pool inside the worker"
                    .into(),
            );
        };
        if *mode == ParamMode::Mut {
            return Err(
                "task group worker input parameter cannot be `mut` (pass by value or `move`)"
                    .into(),
            );
        }
        let in_ty = ValueType::from_ast(in_pt, &bindings)
            .ok_or_else(|| "cannot resolve task group worker input type".to_string())?;
        if !self.is_group_input(&in_ty) {
            return Err(Self::describe_disallowed_input(&in_ty));
        }
        if group_connection_handle(&in_ty.name) && *mode != ParamMode::Move {
            return Err(format!(
                "task group worker receiving connection `{}` must declare `move` parameter ownership",
                in_ty.name
            ));
        }

        let ret_ast = sig.ret_type.as_ref().ok_or_else(|| {
            format!(
                "task group worker `{}` must return `Result[Out, E]`",
                sig.name
            )
        })?;
        let ret_ty = ValueType::from_ast(ret_ast, &bindings)
            .ok_or_else(|| "cannot resolve task group worker return type".to_string())?;
        let (out_ty, err_ty) = self.unpack_group_result(&ret_ty)?;

        let effects: Vec<String> = sig
            .effects
            .iter()
            .filter(|e| e.name != "Alloc")
            .map(|e| e.name.clone())
            .collect();
        Ok((in_ty, out_ty, err_ty, effects))
    }

    fn unpack_group_result(&self, ret_ty: &ValueType) -> Result<(ValueType, ValueType), String> {
        if ret_ty.name != "Result" || ret_ty.args.len() != 2 {
            return Err(format!(
                "task group worker must return `Result[Out, E]`, got `{}`",
                ret_ty.name
            ));
        }
        let out_ty = ret_ty.args[0].clone();
        let err_ty = ret_ty.args[1].clone();
        if !self.is_group_by_value(&out_ty, 0) {
            return Err(format!(
                "task group result `Ok` type `{}` cannot contain pools, views, or handles (must not outlive child slot)",
                out_ty.name
            ));
        }
        if !self.is_group_by_value(&err_ty, 0) {
            return Err(format!(
                "task group result `Err` type `{}` cannot contain pools, views, or handles (must not outlive child slot)",
                err_ty.name
            ));
        }
        Ok((out_ty, err_ty))
    }
}

fn bind_pattern_type(
    pattern: &TypeExpr,
    actual: &ValueType,
    generics: &[&str],
    out: &mut BTreeMap<String, ValueType>,
) {
    if let TypeKind::Named { path, args, .. } = &pattern.kind {
        if path.segments.len() == 1 && generics.contains(&path.last_ident()) {
            out.entry(path.last_ident().to_string())
                .or_insert_with(|| actual.clone());
            return;
        }
        for (a, act) in args
            .iter()
            .filter_map(|a| match a {
                TypeArg::Type(t) => Some(t),
                _ => None,
            })
            .zip(actual.args.iter())
        {
            bind_pattern_type(a, act, generics, out);
        }
    }
}

#[cfg(test)]
mod tests {
    use trout_syntax::parse_source;

    fn check_src(src: &str) -> Result<(), String> {
        let ast = parse_source(src).map_err(|e| e.message)?;
        let linked = crate::stdlib::link(vec![("test.tr".into(), src.to_string(), ast)])
            .map_err(|e| e.message)?;
        let files: Vec<_> = linked.into_iter().map(|(_, _, f)| f).collect();
        let out = crate::check_workspace(&files, &[], crate::CheckOptions::default());
        let errs: Vec<_> = out
            .diagnostics
            .iter()
            .filter(|d| d.severity == "error")
            .map(|d| format!("[{}] {}", d.code, d.message))
            .collect();
        if errs.is_empty() {
            Ok(())
        } else {
            Err(errs.join("\n"))
        }
    }

    #[test]
    fn valid_named_generic_and_closure_task_groups_pass_checker() {
        let src = r#"
use std::task

struct Ctx[T] {
    bias: T,
}

enum WorkErr {
    Bad(i64),
}

fn generic_worker[T](ctx: Ctx[T], x: i64) -> Result[(i64, bool), WorkErr] {
    Ok((x + 1, true))
}

fn main() -> i64 ! Async {
    let mut tasks = TaskPool::fixed(4)
    pool frames = StackPool::fixed(65536)
    let c: Ctx[i64] = Ctx { bias: 10 }
    let _ = async scope(mut tasks) |s| {
        let mut g = match s.group_with(mut frames, 2, c, generic_worker) {
            Ok(gr) => gr,
            Err(_) => return 0,
        }
        let _ = g.try_spawn(5)
        let _ = g.drain().await
        0
    }
    let _ = async scope(mut tasks) |s| {
        let mut g = match s.group[i64, i64, i64](mut frames, 2, |x| Ok(x * 2)) {
            Ok(gr) => gr,
            Err(_) => return 0,
        }
        let _ = g.try_spawn(3)
        let _ = g.drain().await
        0
    }
    0
}
"#;
        assert_eq!(check_src(src), Ok(()));
    }

    #[test]
    fn task_group_checker_rejects_invalid_signatures_and_ownership_violations() {
        let cases: &[(&str, &str)] = &[
            (
                "wrong arg count",
                r#"
use std::task
fn w(x: i64) -> Result[i64, i64] { Ok(x) }
fn main() -> i64 ! Async {
    let mut tasks = TaskPool::fixed(2)
    pool frames = StackPool::fixed(4096)
    async scope(mut tasks) |s| { let _ = s.group(mut frames, 2); 0 }
}
"#,
            ),
            (
                "non-mut frames",
                r#"
use std::task
fn w(x: i64) -> Result[i64, i64] { Ok(x) }
fn main() -> i64 ! Async {
    let mut tasks = TaskPool::fixed(2)
    pool frames = StackPool::fixed(4096)
    async scope(mut tasks) |s| { let _ = s.group(frames, 2, w); 0 }
}
"#,
            ),
            (
                "non-int capacity",
                r#"
use std::task
fn w(x: i64) -> Result[i64, i64] { Ok(x) }
fn main() -> i64 ! Async {
    let mut tasks = TaskPool::fixed(2)
    pool frames = StackPool::fixed(4096)
    async scope(mut tasks) |s| { let _ = s.group(mut frames, true, w); 0 }
}
"#,
            ),
            (
                "non-by-value ctx",
                r#"
use std::task
fn w(c: Str, x: i64) -> Result[i64, i64] { Ok(x) }
fn main() -> i64 ! Async {
    let mut tasks = TaskPool::fixed(2)
    pool frames = StackPool::fixed(4096)
    async scope(mut tasks) |s| { let _ = s.group_with(mut frames, 2, "hi", w); 0 }
}
"#,
            ),
            (
                "mut input param",
                r#"
use std::task
fn w(mut x: i64) -> Result[i64, i64] { Ok(x) }
fn main() -> i64 ! Async {
    let mut tasks = TaskPool::fixed(2)
    pool frames = StackPool::fixed(4096)
    async scope(mut tasks) |s| { let _ = s.group(mut frames, 2, w); 0 }
}
"#,
            ),
            (
                "non-Result return",
                r#"
use std::task
fn w(x: i64) -> i64 { x }
fn main() -> i64 ! Async {
    let mut tasks = TaskPool::fixed(2)
    pool frames = StackPool::fixed(4096)
    async scope(mut tasks) |s| { let _ = s.group(mut frames, 2, w); 0 }
}
"#,
            ),
            (
                "connection without move",
                r#"
use std::net
use std::task
fn w(st: net::TcpStream) -> Result[i64, i64] { Ok(0) }
fn main() -> i64 ! Async {
    let mut tasks = TaskPool::fixed(2)
    pool frames = StackPool::fixed(4096)
    async scope(mut tasks) |s| { let _ = s.group(mut frames, 2, w); 0 }
}
"#,
            ),
            (
                "err type with view",
                r#"
use std::task
fn w(x: i64) -> Result[i64, Str] { Ok(x) }
fn main() -> i64 ! Async {
    let mut tasks = TaskPool::fixed(2)
    pool frames = StackPool::fixed(4096)
    async scope(mut tasks) |s| { let _ = s.group(mut frames, 2, w); 0 }
}
"#,
            ),
            (
                "wrong closure arity",
                r#"
use std::task
fn main() -> i64 ! Async {
    let mut tasks = TaskPool::fixed(2)
    pool frames = StackPool::fixed(4096)
    async scope(mut tasks) |s| { let _ = s.group[i64](mut frames, 2, |a, b| Ok(a + b)); 0 }
}
"#,
            ),
            (
                "unknown worker",
                r#"
use std::task
fn main() -> i64 ! Async {
    let mut tasks = TaskPool::fixed(2)
    pool frames = StackPool::fixed(4096)
    async scope(mut tasks) |s| { let _ = s.group(mut frames, 2, nonexistent_worker); 0 }
}
"#,
            ),
            (
                "pool-backed struct input",
                r#"
use std::task
struct PoolRec @p {
    buf: Bytes,
}
fn w(r: PoolRec) -> Result[i64, i64] { Ok(0) }
fn main() -> i64 ! Async {
    let mut tasks = TaskPool::fixed(2)
    pool frames = StackPool::fixed(4096)
    async scope(mut tasks) |s| { let _ = s.group(mut frames, 2, w); 0 }
}
"#,
            ),
        ];
        for (label, src) in cases {
            assert!(
                check_src(src).is_err(),
                "expected checker error for case `{label}`"
            );
        }
    }

    #[test]
    fn pure_enum_variant_next_not_charged_task_group_async() {
        let src = r#"
use std::task

struct Iter {
    n: i64,
}

impl Iter {
    fn next(mut self) -> Option[i64] {
        if self.n > 0 {
            self.n -= 1
            Some(self.n)
        } else {
            None
        }
    }
}

struct Wrapper {
    count: i64,
}

impl Wrapper {
    fn iter(self) -> Iter {
        Iter { n: self.count }
    }
}

enum Event {
    Start(Wrapper),
    End,
}

fn consume(ev: Event) -> i64 {
    match ev {
        Start(w) => {
            let mut it = w.iter()
            match it.next() {
                Some(v) => v,
                None => 0,
            }
        },
        End => 0,
    }
}
"#;
        assert_eq!(check_src(src), Ok(()));
    }

    #[test]
    fn task_group_output_struct_is_not_tainted_linear_while_group_remains_linear() {
        let ok_src = r#"
use std::task

struct Out {
    val: i64,
}

fn tally(acc: i64, out: Out) -> i64 {
    acc + out.val
}

fn worker(x: i64) -> Result[Out, i64] {
    Ok(Out { val: x + 1 })
}

fn main() -> i64 ! Async {
    let mut tasks = TaskPool::fixed(2)
    pool frames = StackPool::fixed(8192)
    async scope(mut tasks) |s| {
        let mut g = match s.group(mut frames, 2, worker) {
            Ok(gr) => gr,
            Err(_) => return -1,
        }
        let _ = g.try_spawn(41)
        let _ = g.close()
        let mut sum = 0
        match g.next_timeout(5).await {
            Ok(Some(out)) => {
                sum = tally(sum, out)
            },
            _ => {},
        }
        match g.try_next() {
            Ok(Some(out)) => {
                sum = tally(sum, out)
            },
            _ => {},
        }
        let _ = g.drain().await
        sum
    }
}
"#;
        assert_eq!(check_src(ok_src), Ok(()));

        // Passing a TaskGroup into a non-resource function parameter must still fail E0320.
        let bad_src = r#"
use std::task

fn worker(x: i64) -> Result[i64, i64] {
    Ok(x)
}

fn sink(x: i64) -> i64 {
    x
}

fn main() -> i64 ! Async {
    let mut tasks = TaskPool::fixed(2)
    pool frames = StackPool::fixed(8192)
    async scope(mut tasks) |s| {
        let g = match s.group(mut frames, 2, worker) {
            Ok(gr) => gr,
            Err(_) => return -1,
        }
        sink(g)
    }
}
"#;
        assert!(check_src(bad_src).is_err());
    }

    #[test]
    fn split_tls_accept_raw_and_handshake_enforce_effects() {
        let missing_rand = r#"
use std::tls

fn bad(mut p: @stack, mut l: tls::TlsListener) -> i64 ! Async, Net, Clock, Alloc(p) {
    match tls::accept_raw(mut p, mut l, 50).await {
        Ok(st) => {
            let mut s = st
            let _ = tls::handshake(mut s, 50).await
            let _ = tls::close(move s, 50).await
            0
        },
        Err(_) => 1,
    }
}
"#;
        assert!(check_src(missing_rand).is_err());
    }
}
