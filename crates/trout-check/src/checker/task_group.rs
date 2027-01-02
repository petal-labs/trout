//! Ownership, transfer classification, budget, effect, and signature validation for scoped
//! homogeneous dynamic task groups (#231, #233).
use super::*;

/// Connection handle types permitted for single-owner handoff into a dynamic task group.
pub fn group_connection_handle(name: &str) -> bool {
    matches!(
        name,
        "std__net__TcpStream" | "std__tls__TlsStream" | "std__net__UnixStream"
    )
}

/// Ownership and transfer classification for Trout types across task-group and worker boundaries.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TransferClass {
    /// Pure copied values (scalars, sealed `std::thread` sync primitives, and records/tuples/arrays/enums
    /// composed solely of `CopiedValue` fields). Eligible for task groups, scoped threads, and native workers.
    CopiedValue,
    /// Contains a `std::state::State`, which refers to a value in a pool of the scheduler that
    /// runs the group. Valid as the context of a task group, never on another thread.
    SharedState,
    /// Uniquely owned connection handle (`TcpStream`, `TlsStream`, `UnixStream`) transferred via `move`.
    /// Eligible as a single-owner `TaskGroup` input on its owning scheduler; pinned to that scheduler's
    /// handle table for native cross-worker dispatch.
    ExclusiveConnectionMove,
    /// Disjoint subpool cursor (`Chunk` from `StackPool::try_split`).
    /// Valid for sibling static `async scope` branches; cannot cross into dynamic task groups or workers.
    DisjointSubpool,
    /// Borrowed view or region-bound frame pointer (`Str`, `Bytes`, `Slice`, `MutSlice`, `@p` struct,
    /// `dyn Trait`, or function value). Never permitted across task-group inputs/contexts/results or workers.
    BorrowedFrameView,
    /// Resource pinned to its owning scheduler or thread (listeners, UDP sockets, files/mmaps/dirs,
    /// child processes, crypto/compression handles, channels/oneshots, pool cursors, `TaskGroup`/`Permit`).
    SchedulerPinnedResource,
    /// Linear handle hidden inside a composite struct, enum, tuple, or array.
    /// Rejected because linear handle ownership must remain explicit at the boundary.
    NestedLinearHandle,
}

impl TransferClass {
    /// Whether values of this class are eligible to cross onto an independent native worker thread.
    pub fn is_worker_transferable(self) -> bool {
        self == Self::CopiedValue
    }

    /// Whether the workers of a group can share this as their context.
    fn fits_context(self, on_executor: bool) -> bool {
        self == Self::CopiedValue || self == Self::SharedState && !on_executor
    }

    fn combine_nested(self, other: Self) -> Self {
        use TransferClass::*;
        match (self, other) {
            (CopiedValue, x) | (x, CopiedValue) => x,
            (NestedLinearHandle, _) | (_, NestedLinearHandle) => NestedLinearHandle,
            (BorrowedFrameView, _) | (_, BorrowedFrameView) => BorrowedFrameView,
            (DisjointSubpool, _) | (_, DisjointSubpool) => DisjointSubpool,
            (SchedulerPinnedResource, _) | (_, SchedulerPinnedResource) => SchedulerPinnedResource,
            (ExclusiveConnectionMove, _) | (_, ExclusiveConnectionMove) => NestedLinearHandle,
            (SharedState, SharedState) => SharedState,
        }
    }
}

/// Shared by tasks on one scheduler. Its pool has to outlive the task group.
pub fn state_handle(name: &str) -> bool {
    name == "std__state__State"
}

fn is_borrowed_view_name(name: &str) -> bool {
    matches!(name, "Str" | "Bytes" | "Slice" | "MutSlice" | "fn") || name.starts_with("dyn ")
}

fn is_pool_cursor_name(name: &str) -> bool {
    matches!(
        name,
        "StackPool" | "SlotPool" | "SlicePool" | "ArenaPool" | "SharedPool" | "TaskPool"
    )
}

fn is_scheduler_pinned_name(name: &str) -> bool {
    is_pool_cursor_name(name)
        || matches!(name, "std__channel__Channel" | "std__channel__Oneshot")
        || (crate::linear_handle(name) && !group_connection_handle(name))
}

struct TaskGroupErr {
    code: &'static str,
    message: String,
}

impl TaskGroupErr {
    fn transfer(message: impl Into<String>) -> Self {
        Self {
            code: "E0321",
            message: message.into(),
        }
    }

    fn call(message: impl Into<String>) -> Self {
        Self {
            code: "E0216",
            message: message.into(),
        }
    }
}

impl CallChecker<'_> {
    /// Classifies `ty` into its exact `TransferClass` across nested structs, enums, tuples,
    /// arrays, and generic specializations.
    pub(super) fn classify_transfer_type(&self, ty: &ValueType, depth: usize) -> TransferClass {
        if depth > 64 {
            return TransferClass::BorrowedFrameView;
        }
        if ty.name == "Chunk" {
            return TransferClass::DisjointSubpool;
        }
        if is_borrowed_view_name(&ty.name) {
            return TransferClass::BorrowedFrameView;
        }
        if group_connection_handle(&ty.name) {
            return if depth == 0 {
                TransferClass::ExclusiveConnectionMove
            } else {
                TransferClass::NestedLinearHandle
            };
        }
        if is_scheduler_pinned_name(&ty.name) {
            return if depth > 0 && crate::linear_handle(&ty.name) {
                TransferClass::NestedLinearHandle
            } else {
                TransferClass::SchedulerPinnedResource
            };
        }
        if ty.is_integer() || matches!(ty.name.as_str(), "bool" | "f32" | "f64" | "char") {
            return TransferClass::CopiedValue;
        }
        if crate::thread_handle(&ty.name) {
            return TransferClass::CopiedValue;
        }
        if matches!(ty.name.as_str(), "()" | "[]" | "Option" | "Result") {
            let mut acc = TransferClass::CopiedValue;
            for a in &ty.args {
                let c = self.classify_transfer_type(a, depth + 1);
                let c = if c == TransferClass::ExclusiveConnectionMove {
                    TransferClass::NestedLinearHandle
                } else {
                    c
                };
                acc = acc.combine_nested(c);
            }
            return acc;
        }
        if self
            .generics
            .iter()
            .any(|g| !g.is_effect && g.name == ty.name)
        {
            // Uninstantiated generic type parameter in a generic wrapper (e.g. `H: Handler`);
            // concrete specializations are checked at each call site and again in MIR lowering.
            return TransferClass::CopiedValue;
        }
        if state_handle(&ty.name) {
            return TransferClass::SharedState;
        }
        if let Some(s) = self.index.structs.get(&ty.name) {
            // The fields of a user's struct say what it holds. A std handle can hide a view.
            if s.region.is_some() && ty.name.starts_with("std__") {
                return TransferClass::BorrowedFrameView;
            }
            let bindings: BTreeMap<String, ValueType> = s
                .generics
                .iter()
                .filter(|g| !g.is_effect)
                .map(|g| g.name.clone())
                .zip(ty.args.iter().cloned())
                .collect();
            let mut acc = TransferClass::CopiedValue;
            for f in &s.fields {
                let Some(ft) = ValueType::from_ast(&f.ty, &bindings) else {
                    return TransferClass::BorrowedFrameView;
                };
                let c = self.classify_transfer_type(&ft, depth + 1);
                let c = if c == TransferClass::ExclusiveConnectionMove {
                    TransferClass::NestedLinearHandle
                } else {
                    c
                };
                acc = acc.combine_nested(c);
            }
            return acc;
        }
        if let Some(e) = self.index.enums.get(&ty.name) {
            let bindings: BTreeMap<String, ValueType> = e
                .generics
                .iter()
                .filter(|g| !g.is_effect)
                .map(|g| g.name.clone())
                .zip(ty.args.iter().cloned())
                .collect();
            let mut acc = TransferClass::CopiedValue;
            for v in &e.variants {
                for f in &v.fields {
                    let Some(ft) = ValueType::from_ast(f, &bindings) else {
                        return TransferClass::BorrowedFrameView;
                    };
                    let c = self.classify_transfer_type(&ft, depth + 1);
                    let c = if c == TransferClass::ExclusiveConnectionMove {
                        TransferClass::NestedLinearHandle
                    } else {
                        c
                    };
                    acc = acc.combine_nested(c);
                }
            }
            return acc;
        }
        TransferClass::BorrowedFrameView
    }

    fn describe_transfer_violation(role: &str, ty: &ValueType, class: TransferClass) -> String {
        match class {
            TransferClass::DisjointSubpool => format!(
                "task group {role} `{}` is a disjoint subpool (`Chunk`) tied to the parent stack frame; allocate a local `StackPool::fixed(...)` inside the child task instead",
                ty.name
            ),
            TransferClass::BorrowedFrameView => format!(
                "task group {role} cannot contain pools, views, or handles: borrowed view `{}` cannot cross a task slot boundary",
                ty.name
            ),
            TransferClass::NestedLinearHandle => format!(
                "task group {role} `{}` hides a linear handle inside a record/container; pass uniquely owned connection handles directly with `move`",
                ty.name
            ),
            TransferClass::ExclusiveConnectionMove => format!(
                "task group {role} `{}` is a connection handle; connection handles are only permitted as `move` task inputs, never in `{role}`",
                ty.name
            ),
            TransferClass::SchedulerPinnedResource => {
                if is_pool_cursor_name(&ty.name) {
                    format!(
                        "task group {role} cannot share mutable pool cursor `{}`; allocate a disjoint pool inside the child task",
                        ty.name
                    )
                } else if matches!(
                    ty.name.as_str(),
                    "std__net__TcpListener"
                        | "std__tls__TlsListener"
                        | "std__net__UnixListener"
                        | "std__net__UdpSocket"
                ) {
                    format!(
                        "task group {role} cannot capture or receive listener/socket `{}` (scheduler-pinned); keep listeners in the owning scope and hand off accepted streams",
                        ty.name
                    )
                } else {
                    format!(
                        "task group {role} `{}` is a scheduler-pinned or thread-local resource and cannot cross task-group or worker boundaries",
                        ty.name
                    )
                }
            }
            TransferClass::SharedState => format!(
                "task group {role} `{}` shares a `std::state::State`, which works only in the context of a group on the scheduler that owns it",
                ty.name
            ),
            TransferClass::CopiedValue => String::new(),
        }
    }

    pub(super) fn check_task_group_call(
        &mut self,
        call_span: Span,
        method: &str,
        explicit: &[BracketItem],
        args: &[CallArg],
    ) -> Result<Option<ValueType>, String> {
        match self.check_task_group_call_inner(call_span, method, explicit, args) {
            Ok(ty) => Ok(ty),
            Err(TaskGroupErr {
                code: "E0321",
                message,
            }) => {
                self.diagnostics.push(CheckDiagnostic {
                    file: None,
                    code: "E0321",
                    severity: "error",
                    symbol: self.symbol.into(),
                    span: call_span,
                    message,
                });
                Ok(None)
            }
            Err(TaskGroupErr { message, .. }) => Err(message),
        }
    }

    fn check_task_group_call_inner(
        &mut self,
        call_span: Span,
        method: &str,
        explicit: &[BracketItem],
        args: &[CallArg],
    ) -> Result<Option<ValueType>, TaskGroupErr> {
        let with_ctx = matches!(
            method,
            "group_with" | "group_with_budget" | "group_with_on" | "group_with_budget_on"
        );
        let with_budget = matches!(
            method,
            "group_budgeted" | "group_with_budget" | "group_budgeted_on" | "group_with_budget_on"
        );
        let on_executor = matches!(
            method,
            "group_on" | "group_with_on" | "group_budgeted_on" | "group_with_budget_on"
        );
        let expected_args =
            3 + usize::from(with_ctx) + usize::from(with_budget) + usize::from(on_executor);
        if args.len() != expected_args {
            return Err(TaskGroupErr::call(format!(
                "scope.{method} expects {expected_args} arguments, got {}",
                args.len()
            )));
        }
        // Arg 0: mut frames: @stack
        let frames_arg = &args[0];
        if frames_arg.mode != ParamMode::Mut {
            return Err(TaskGroupErr::call(format!(
                "scope.{method} requires a mutable backing stack pool (`mut frames`)"
            )));
        }
        if let Some(ft) = self.types.get(&frames_arg.expr.span)
            && ft.name != "StackPool"
        {
            return Err(TaskGroupErr::call(format!(
                "scope.{method} backing storage must be a `StackPool` (`@stack`), got `{}`",
                ft.name
            )));
        }
        // Arg 1: capacity: integer
        let cap_arg = &args[1];
        if let Some(ct) = self.types.get(&cap_arg.expr.span)
            && !ct.is_integer()
        {
            return Err(TaskGroupErr::call(format!(
                "scope.{method} capacity must be an integer, got `{}`",
                ct.name
            )));
        }
        let mut next_idx = 2usize;
        // Optional budget_bytes: integer
        if with_budget {
            let budget_arg = &args[next_idx];
            if let Some(bt) = self.types.get(&budget_arg.expr.span)
                && !bt.is_integer()
            {
                return Err(TaskGroupErr::call(format!(
                    "scope.{method} byte budget must be an integer, got `{}`",
                    bt.name
                )));
            }
            next_idx += 1;
        }
        // Optional borrowed persistent Executor handle
        if on_executor {
            let exec_arg = &args[next_idx];
            if exec_arg.mode == ParamMode::Move {
                return Err(TaskGroupErr::call(format!(
                    "scope.{method} borrows the persistent `Executor`; do not pass `move`"
                )));
            }
            if let Some(et) = self.types.get(&exec_arg.expr.span)
                && et.name != "std__task__Executor"
            {
                return Err(TaskGroupErr::call(format!(
                    "scope.{method} requires a `std::task::Executor` handle, got `{}`",
                    et.name
                )));
            }
            next_idx += 1;
        }
        // Optional pure by-value context
        let ctx_ty = if with_ctx {
            let ct = self.types.get(&args[next_idx].expr.span).cloned();
            if let Some(t) = &ct {
                let class = self.classify_transfer_type(t, 0);
                if !class.fits_context(on_executor) {
                    return Err(TaskGroupErr::transfer(Self::describe_transfer_violation(
                        "context", t, class,
                    )));
                }
            }
            next_idx += 1;
            ct
        } else {
            None
        };

        let worker_arg = &args[next_idx];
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

        let (in_ty, out_ty, err_ty, mut worker_effects) = self.check_group_worker(
            &worker_arg.expr,
            with_ctx,
            on_executor,
            ctx_ty.as_ref(),
            &explicit_types,
        )?;

        if on_executor {
            for eff in &worker_effects {
                if !matches!(eff.as_str(), "Mem" | "Alloc" | "Thread") {
                    return Err(TaskGroupErr::transfer(format!(
                        "persistent executor worker cannot use effect `{eff}`; executor workers may only run independently owned compute, worker-local pools, and `std::thread` synchronization"
                    )));
                }
            }
            if !worker_effects.iter().any(|e| e == "Thread") {
                worker_effects.push("Thread".to_string());
            }
        }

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
        on_executor: bool,
        ctx_ty: Option<&ValueType>,
        explicit_types: &[ValueType],
    ) -> Result<(ValueType, ValueType, ValueType, Vec<String>), TaskGroupErr> {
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

        let merged_explicit = if !worker_explicit.is_empty() {
            worker_explicit.as_slice()
        } else {
            explicit_types
        };

        match &worker_base.kind {
            ExprKind::Ident(n) if !self.locals.contains_key(n) => {
                let decl = self.index.functions.get(n).ok_or_else(|| {
                    TaskGroupErr::call(format!("unknown task group worker `{n}`"))
                })?;
                self.check_named_group_worker(
                    decl.sig,
                    with_ctx,
                    on_executor,
                    ctx_ty,
                    merged_explicit,
                )
            }
            ExprKind::Path(p) => {
                let path = p.display_str().replace('.', "::");
                let key = match self.index.names.resolve(&path) {
                    crate::callable_keys::Resolution::Free(k)
                    | crate::callable_keys::Resolution::Path(k) => k.to_owned(),
                    _ => path.clone(),
                };
                let decl = self
                    .index
                    .functions
                    .get(&key)
                    .or_else(|| self.index.statics.get(&key))
                    .ok_or_else(|| {
                        TaskGroupErr::call(format!("unknown task group worker `{path}`"))
                    })?;
                self.check_named_group_worker(
                    decl.sig,
                    with_ctx,
                    on_executor,
                    ctx_ty,
                    merged_explicit,
                )
            }
            ExprKind::Closure {
                params,
                modes,
                body,
            } => {
                if modes.contains(&ParamMode::Mut) {
                    return Err(TaskGroupErr::call(
                        "task group worker parameters cannot be `mut`",
                    ));
                }
                let expected_params = if with_ctx { 2 } else { 1 };
                if params.len() != expected_params {
                    return Err(TaskGroupErr::call(format!(
                        "task group closure expects {expected_params} parameter(s), got {}",
                        params.len()
                    )));
                }
                // Check for forbidden implicit outer captures across nested blocks and inner closures.
                let mut bound: BTreeSet<String> = params.iter().cloned().collect();
                if let Some(cap_name) = find_outer_capture(body, &self.locals, &mut bound) {
                    return Err(TaskGroupErr::transfer(format!(
                        "task group worker cannot capture outer binding `{cap_name}`; pass copied data explicitly through the task input or `group_with` context"
                    )));
                }

                let in_ty = explicit_types
                    .first()
                    .cloned()
                    .unwrap_or_else(|| ValueType::named("i64"));
                let in_class = self.classify_transfer_type(&in_ty, 0);
                if on_executor {
                    if !in_class.is_worker_transferable() {
                        return Err(TaskGroupErr::transfer(format!(
                            "persistent executor worker input `{}` must be a copied value (not a scheduler-pinned socket, pool, or borrowed view)",
                            in_ty.name
                        )));
                    }
                } else if !matches!(
                    in_class,
                    TransferClass::CopiedValue | TransferClass::ExclusiveConnectionMove
                ) {
                    return Err(TaskGroupErr::transfer(Self::describe_transfer_violation(
                        "input", &in_ty, in_class,
                    )));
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
                    contract_visibility: self.contract_visibility,
                    member_callees: Default::default(),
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
                    callback_modes: Default::default(),
                    closure_params: Default::default(),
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
                    return Err(TaskGroupErr {
                        code: err.code,
                        message: err.message,
                    });
                }

                let ret_ty = ret_ty_opt.ok_or_else(|| {
                    TaskGroupErr::call(
                        "task group closure return type could not be inferred; specify explicit Result[Out, E] or use a named worker function",
                    )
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
            _ => Err(TaskGroupErr::call(
                "task group worker must be a named function or a capture-free closure",
            )),
        }
    }

    fn check_named_group_worker(
        &self,
        sig: &FnSig,
        with_ctx: bool,
        on_executor: bool,
        ctx_ty: Option<&ValueType>,
        worker_explicit: &[ValueType],
    ) -> Result<(ValueType, ValueType, ValueType, Vec<String>), TaskGroupErr> {
        let expected_params = if with_ctx { 2 } else { 1 };
        if sig.params.len() != expected_params {
            return Err(TaskGroupErr::call(format!(
                "task group worker `{}` expects {} parameter(s), got {}",
                sig.name,
                expected_params,
                sig.params.len()
            )));
        }

        // Build generic type bindings from explicit worker/scope type args or ctx_ty.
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
                return Err(TaskGroupErr::call(
                    "task group worker context parameter must be named",
                ));
            };
            if *mode == ParamMode::Mut {
                return Err(TaskGroupErr::transfer(
                    "task group worker context parameter cannot be `mut`",
                ));
            }
            let ParamType::Type(pt) = ty else {
                return Err(TaskGroupErr::transfer(
                    "task group worker cannot take a shared `@stack` pool parameter",
                ));
            };
            let resolved_ctx = ValueType::from_ast(pt, &bindings).ok_or_else(|| {
                TaskGroupErr::call("cannot resolve task group worker context type")
            })?;
            let ctx_class = self.classify_transfer_type(&resolved_ctx, 0);
            if !ctx_class.fits_context(on_executor) {
                return Err(TaskGroupErr::transfer(Self::describe_transfer_violation(
                    "context",
                    &resolved_ctx,
                    ctx_class,
                )));
            }
        }

        let in_param = &sig.params[if with_ctx { 1 } else { 0 }];
        let Param::Named { mode, ty, .. } = in_param else {
            return Err(TaskGroupErr::call(
                "task group worker input parameter must be named",
            ));
        };
        let ParamType::Type(in_pt) = ty else {
            return Err(TaskGroupErr::transfer(
                "task group worker cannot take a shared `@stack` pool parameter; allocate a disjoint pool inside the worker",
            ));
        };
        if *mode == ParamMode::Mut {
            return Err(TaskGroupErr::transfer(
                "task group worker input parameter cannot be `mut` (pass by value or `move`)",
            ));
        }
        let in_ty = ValueType::from_ast(in_pt, &bindings)
            .ok_or_else(|| TaskGroupErr::call("cannot resolve task group worker input type"))?;
        let in_class = self.classify_transfer_type(&in_ty, 0);
        if on_executor {
            if !in_class.is_worker_transferable() {
                return Err(TaskGroupErr::transfer(format!(
                    "persistent executor worker input `{}` must be a copied value (not a scheduler-pinned socket, pool, or borrowed view)",
                    in_ty.name
                )));
            }
        } else if !matches!(
            in_class,
            TransferClass::CopiedValue | TransferClass::ExclusiveConnectionMove
        ) {
            return Err(TaskGroupErr::transfer(Self::describe_transfer_violation(
                "input", &in_ty, in_class,
            )));
        }
        if !on_executor
            && in_class == TransferClass::ExclusiveConnectionMove
            && *mode != ParamMode::Move
        {
            return Err(TaskGroupErr::transfer(format!(
                "task group worker receiving connection `{}` must declare `move` parameter ownership",
                in_ty.name
            )));
        }

        let ret_ast = sig.ret_type.as_ref().ok_or_else(|| {
            TaskGroupErr::call(format!(
                "task group worker `{}` must return `Result[Out, E]`",
                sig.name
            ))
        })?;
        let ret_ty = ValueType::from_ast(ret_ast, &bindings)
            .ok_or_else(|| TaskGroupErr::call("cannot resolve task group worker return type"))?;
        let (out_ty, err_ty) = self.unpack_group_result(&ret_ty)?;

        let effects: Vec<String> = sig
            .effects
            .iter()
            .filter(|e| e.name != "Alloc")
            .map(|e| e.name.clone())
            .collect();
        Ok((in_ty, out_ty, err_ty, effects))
    }

    fn unpack_group_result(
        &self,
        ret_ty: &ValueType,
    ) -> Result<(ValueType, ValueType), TaskGroupErr> {
        if ret_ty.name != "Result" || ret_ty.args.len() != 2 {
            return Err(TaskGroupErr::call(format!(
                "task group worker must return `Result[Out, E]`, got `{}`",
                ret_ty.name
            )));
        }
        let out_ty = ret_ty.args[0].clone();
        let err_ty = ret_ty.args[1].clone();
        let out_class = self.classify_transfer_type(&out_ty, 0);
        if out_class != TransferClass::CopiedValue {
            return Err(TaskGroupErr::transfer(Self::describe_transfer_violation(
                "result `Ok`",
                &out_ty,
                out_class,
            )));
        }
        let err_class = self.classify_transfer_type(&err_ty, 0);
        if err_class != TransferClass::CopiedValue {
            return Err(TaskGroupErr::transfer(Self::describe_transfer_violation(
                "result `Err`",
                &err_ty,
                err_class,
            )));
        }
        Ok((out_ty, err_ty))
    }
}

fn collect_pattern_bindings(pat: &Pattern, bound: &mut BTreeSet<String>) {
    match pat {
        Pattern::Ident(n, _) | Pattern::MutIdent(n, _) => {
            bound.insert(n.clone());
        }
        Pattern::Tuple(ps, _) | Pattern::Variant { args: ps, .. } => {
            for p in ps {
                collect_pattern_bindings(p, bound);
            }
        }
        _ => {}
    }
}

/// Recursively finds any outer variable or `self` captured inside a task-group closure,
/// including through nested closures, blocks, loops, and match arms while honoring inner shadowing.
fn find_outer_capture(
    expr: &Expr,
    outer_locals: &BTreeMap<String, Option<ValueType>>,
    bound: &mut BTreeSet<String>,
) -> Option<String> {
    match &expr.kind {
        ExprKind::SelfRef => Some("self".into()),
        ExprKind::Ident(n) => {
            if !bound.contains(n) && outer_locals.contains_key(n) {
                Some(n.clone())
            } else {
                None
            }
        }
        ExprKind::Block(b) => find_outer_capture_block(b, outer_locals, bound),
        ExprKind::AsyncScope {
            scope_var, body, ..
        } => {
            let mut inner = bound.clone();
            inner.insert(scope_var.clone());
            find_outer_capture_block(body, outer_locals, &mut inner)
        }
        ExprKind::Closure { params, body, .. } => {
            let mut inner = bound.clone();
            for p in params {
                inner.insert(p.clone());
            }
            find_outer_capture(body, outer_locals, &mut inner)
        }
        ExprKind::For {
            var, iter, body, ..
        } => {
            if let Some(c) = find_outer_capture(iter, outer_locals, bound) {
                return Some(c);
            }
            let mut inner = bound.clone();
            inner.insert(var.clone());
            find_outer_capture_block(body, outer_locals, &mut inner)
        }
        ExprKind::While { cond, body, .. } => find_outer_capture(cond, outer_locals, bound)
            .or_else(|| find_outer_capture_block(body, outer_locals, &mut bound.clone())),
        ExprKind::If {
            cond,
            then_branch,
            else_branch,
        } => find_outer_capture(cond, outer_locals, bound)
            .or_else(|| find_outer_capture_block(then_branch, outer_locals, &mut bound.clone()))
            .or_else(|| {
                else_branch
                    .as_deref()
                    .and_then(|e| find_outer_capture(e, outer_locals, &mut bound.clone()))
            }),
        ExprKind::Match { scrutinee, arms } => {
            if let Some(c) = find_outer_capture(scrutinee, outer_locals, bound) {
                return Some(c);
            }
            for arm in arms {
                let mut inner = bound.clone();
                collect_pattern_bindings(&arm.pattern, &mut inner);
                if let Some(c) = find_outer_capture(&arm.body, outer_locals, &mut inner) {
                    return Some(c);
                }
            }
            None
        }
        ExprKind::Call { callee, args } => {
            find_outer_capture(callee, outer_locals, bound).or_else(|| {
                args.iter()
                    .find_map(|a| find_outer_capture(&a.expr, outer_locals, bound))
            })
        }
        ExprKind::Binary { lhs, rhs, .. } => find_outer_capture(lhs, outer_locals, bound)
            .or_else(|| find_outer_capture(rhs, outer_locals, bound)),
        ExprKind::Unary { expr: x, .. }
        | ExprKind::Cast { expr: x, .. }
        | ExprKind::Grouped(x)
        | ExprKind::Try(x)
        | ExprKind::Await(x)
        | ExprKind::Old(x)
        | ExprKind::Field { target: x, .. } => find_outer_capture(x, outer_locals, bound),
        ExprKind::Return(Some(x)) => find_outer_capture(x, outer_locals, bound),
        ExprKind::Tuple(es) | ExprKind::ArrayLit(es) => es
            .iter()
            .find_map(|e| find_outer_capture(e, outer_locals, bound)),
        ExprKind::StructLit { fields, .. } => fields
            .iter()
            .find_map(|f| find_outer_capture(&f.value, outer_locals, bound)),
        ExprKind::Bracket { target, items } => find_outer_capture(target, outer_locals, bound)
            .or_else(|| {
                items.iter().find_map(|it| match it {
                    BracketItem::Expr(x) => find_outer_capture(x, outer_locals, bound),
                    _ => None,
                })
            }),
        _ => None,
    }
}

fn find_outer_capture_block(
    b: &Block,
    outer_locals: &BTreeMap<String, Option<ValueType>>,
    bound: &mut BTreeSet<String>,
) -> Option<String> {
    let mut inner = bound.clone();
    for s in &b.stmts {
        match &s.kind {
            StmtKind::Let { pattern, value, .. } => {
                if let Some(c) = find_outer_capture(value, outer_locals, &mut inner) {
                    return Some(c);
                }
                collect_pattern_bindings(pattern, &mut inner);
            }
            StmtKind::Pool { name, value, .. } => {
                if let Some(c) = find_outer_capture(value, outer_locals, &mut inner) {
                    return Some(c);
                }
                inner.insert(name.clone());
            }
            StmtKind::Assign { target, value, .. } => {
                if let Some(c) = find_outer_capture(target, outer_locals, &mut inner) {
                    return Some(c);
                }
                if let Some(c) = find_outer_capture(value, outer_locals, &mut inner) {
                    return Some(c);
                }
            }
            StmtKind::Expr(e) => {
                if let Some(c) = find_outer_capture(e, outer_locals, &mut inner) {
                    return Some(c);
                }
            }
        }
    }
    b.tail
        .as_deref()
        .and_then(|t| find_outer_capture(t, outer_locals, &mut inner))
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

    #[test]
    fn task_group_e0321_enforces_complete_transfer_matrix_and_nested_captures() {
        let cases: &[(&str, &str, &str)] = &[
            (
                "borrowed Str input",
                "E0321",
                r#"
use std::task
fn w(s: Str) -> Result[i64, i64] { Ok(0) }
fn main() -> i64 ! Async {
    let mut tasks = TaskPool::fixed(2)
    pool frames = StackPool::fixed(4096)
    async scope(mut tasks) |s| { let _ = s.group(mut frames, 2, w); 0 }
}
"#,
            ),
            (
                "array of borrowed Str input",
                "E0321",
                r#"
use std::task
fn w(xs: [Str; 2]) -> Result[i64, i64] { Ok(0) }
fn main() -> i64 ! Async {
    let mut tasks = TaskPool::fixed(2)
    pool frames = StackPool::fixed(4096)
    async scope(mut tasks) |s| { let _ = s.group(mut frames, 2, w); 0 }
}
"#,
            ),
            (
                "disjoint Chunk input",
                "E0321",
                r#"
use std::task
fn w(c: Chunk[i64]) -> Result[i64, i64] { Ok(0) }
fn main() -> i64 ! Async {
    let mut tasks = TaskPool::fixed(2)
    pool frames = StackPool::fixed(4096)
    async scope(mut tasks) |s| { let _ = s.group(mut frames, 2, w); 0 }
}
"#,
            ),
            (
                "scheduler-pinned TcpListener input",
                "E0321",
                r#"
use std::net
use std::task
fn w(move l: net::TcpListener) -> Result[i64, i64] { Ok(0) }
fn main() -> i64 ! Async {
    let mut tasks = TaskPool::fixed(2)
    pool frames = StackPool::fixed(4096)
    async scope(mut tasks) |s| { let _ = s.group(mut frames, 2, w); 0 }
}
"#,
            ),
            (
                "scheduler-pinned UdpSocket input",
                "E0321",
                r#"
use std::net
use std::task
fn w(move u: net::UdpSocket) -> Result[i64, i64] { Ok(0) }
fn main() -> i64 ! Async {
    let mut tasks = TaskPool::fixed(2)
    pool frames = StackPool::fixed(4096)
    async scope(mut tasks) |s| { let _ = s.group(mut frames, 2, w); 0 }
}
"#,
            ),
            (
                "scheduler-pinned File input",
                "E0321",
                r#"
use std::fs
use std::task
fn w(move f: fs::File) -> Result[i64, i64] { Ok(0) }
fn main() -> i64 ! Async {
    let mut tasks = TaskPool::fixed(2)
    pool frames = StackPool::fixed(4096)
    async scope(mut tasks) |s| { let _ = s.group(mut frames, 2, w); 0 }
}
"#,
            ),
            (
                "nested TcpStream inside struct",
                "E0321",
                r#"
use std::net
use std::task
struct Wrapped {
    conn: net::TcpStream,
}
fn w(move wrap: Wrapped) -> Result[i64, i64] { Ok(0) }
fn main() -> i64 ! Async {
    let mut tasks = TaskPool::fixed(2)
    pool frames = StackPool::fixed(4096)
    async scope(mut tasks) |s| { let _ = s.group(mut frames, 2, w); 0 }
}
"#,
            ),
            (
                "nested TcpStream inside array",
                "E0321",
                r#"
use std::net
use std::task
fn w(move conns: [net::TcpStream; 2]) -> Result[i64, i64] { Ok(0) }
fn main() -> i64 ! Async {
    let mut tasks = TaskPool::fixed(2)
    pool frames = StackPool::fixed(4096)
    async scope(mut tasks) |s| { let _ = s.group(mut frames, 2, w); 0 }
}
"#,
            ),
            (
                "generic specialization with Str via scope args",
                "E0321",
                r#"
use std::task
fn w[T](x: T) -> Result[i64, i64] { Ok(0) }
fn main() -> i64 ! Async {
    let mut tasks = TaskPool::fixed(2)
    pool frames = StackPool::fixed(4096)
    async scope(mut tasks) |s| { let _ = s.group[Str](mut frames, 2, w); 0 }
}
"#,
            ),
            (
                "generic specialization with Str via ctx type",
                "E0321",
                r#"
use std::task
struct Boxed[T] { val: T }
fn w[T](ctx: Boxed[T], x: i64) -> Result[i64, i64] { Ok(x) }
fn main() -> i64 ! Async {
    let mut tasks = TaskPool::fixed(2)
    pool frames = StackPool::fixed(4096)
    let c: Boxed[Str] = Boxed { val: "nope" }
    async scope(mut tasks) |s| { let _ = s.group_with(mut frames, 2, c, w); 0 }
}
"#,
            ),
            (
                "nested closure capturing outer local",
                "E0321",
                r#"
use std::task
fn main() -> i64 ! Async {
    let outer: i64 = 7
    let mut tasks = TaskPool::fixed(2)
    pool frames = StackPool::fixed(4096)
    async scope(mut tasks) |s| {
        let _ = s.group[i64, i64, i64](mut frames, 2, |x| {
            let f = |y| y + outer
            Ok(f(x))
        })
        0
    }
}
"#,
            ),
            (
                "returning connection handle from worker",
                "E0321",
                r#"
use std::net
use std::task
fn w(move st: net::TcpStream) -> Result[net::TcpStream, i64] { Ok(st) }
fn main() -> i64 ! Async {
    let mut tasks = TaskPool::fixed(2)
    pool frames = StackPool::fixed(4096)
    async scope(mut tasks) |s| { let _ = s.group(mut frames, 2, w); 0 }
}
"#,
            ),
            (
                "shared StackPool in group_budgeted context",
                "E0321",
                r#"
use std::task
fn w(c: StackPool, x: i64) -> Result[i64, i64] { Ok(x) }
fn main() -> i64 ! Async {
    let mut tasks = TaskPool::fixed(2)
    pool frames = StackPool::fixed(4096)
    pool other = StackPool::fixed(256)
    async scope(mut tasks) |s| { let _ = s.group_with_budget(mut frames, 2, 4096, other, w); 0 }
}
"#,
            ),
            (
                "duplicate linear move on try_spawn still emits E0320",
                "E0320",
                r#"
use std::net
use std::task
fn w(move st: net::TcpStream) -> Result[i64, i64] ! Async, Net {
    let _ = net::close_stream(move st)
    Ok(0)
}
fn run(move st: net::TcpStream) -> i64 ! Async, Net {
    let mut tasks = TaskPool::fixed(2)
    pool frames = StackPool::fixed(8192)
    async scope(mut tasks) |s| {
        let mut g = match s.group(mut frames, 2, w) {
            Ok(gr) => gr,
            Err(_) => return -1,
        }
        let _ = g.try_spawn(move st)
        let _ = g.try_spawn(move st)
        let _ = g.drain().await
        0
    }
}
"#,
            ),
            (
                "shared @stack pool across concurrent async scope tasks still emits E0305",
                "E0305",
                r#"
fn work(mut p: @stack) -> i64 ! Async, Alloc(p) { 0 }
fn main() -> i64 ! Async {
    let mut tasks = TaskPool::fixed(2)
    pool shared = StackPool::fixed(1024)
    async scope(mut tasks) |s| {
        let a = s.spawn(work(mut shared))
        let b = s.spawn(work(mut shared))
        a.await + b.await
    }
}
"#,
            ),
        ];
        for (label, expected_code, src) in cases {
            let err = check_src(src).expect_err(&format!("expected error for `{label}`"));
            assert!(
                err.contains(expected_code),
                "case `{label}` expected `{expected_code}`, got:\n{err}"
            );
        }
    }

    #[test]
    fn group_budgeted_and_shadowed_nested_closures_pass_checker() {
        let src = r#"
use std::task

struct Ctx {
    salt: i64,
}

fn worker(ctx: Ctx, x: i64) -> Result[i64, i64] {
    Ok(ctx.salt + x)
}

fn main() -> i64 ! Async {
    let outer: i64 = 99
    let mut tasks = TaskPool::fixed(4)
    pool frames = StackPool::fixed(16384)
    let ctx = Ctx { salt: 10 }
    let _ = async scope(mut tasks) |s| {
        let mut g = match s.group_with_budget(mut frames, 2, 16384, ctx, worker) {
            Ok(gr) => gr,
            Err(_) => return -1,
        }
        let _ = g.frame_bytes()
        let _ = g.slot_bytes()
        let _ = g.shared_bytes()
        let _ = g.reserved_bytes()
        let _ = g.budget_bytes()
        let _ = g.try_spawn(1)
        let _ = g.drain().await
        0
    }
    let _ = async scope(mut tasks) |s| {
        let mut g = match s.group_budgeted[i64, i64, i64](mut frames, 2, 8192, |x| {
            let f = |outer| outer + x
            Ok(f(5))
        }) {
            Ok(gr) => gr,
            Err(_) => return -1,
        }
        let _ = g.try_spawn(3)
        let _ = g.drain().await
        0
    }
    outer
}
"#;
        assert_eq!(check_src(src), Ok(()));
    }

    #[test]
    fn persistent_executor_group_on_passes_valid_and_enforces_effects_transfer_and_linearity() {
        let valid = r#"
use std::task
use std::thread

struct Ctx {
    counter: thread::AtomicI64,
    scale: i64,
}

fn compute(ctx: Ctx, x: i64) -> Result[i64, i64] ! Thread {
    let _ = ctx.counter.fetch_add(1)
    Ok(x * ctx.scale)
}

fn main() -> i64 ! Async, Thread {
    pool ep = StackPool::fixed(4096)
    let cfg = task::ExecutorConfig { workers: 2, queue_capacity: 16 }
    let exec = match task::executor_start(mut ep, cfg) {
        Ok(e) => e,
        Err(_) => return -1,
    }
    let counter = match thread::atomic_i64(mut ep, 0) {
        Ok(a) => a,
        Err(_) => {
            let _ = exec.shutdown()
            return -2
        }
    }
    let ctx = Ctx { counter: counter, scale: 3 }
    let mut tasks = TaskPool::fixed(8)
    pool frames = StackPool::fixed(16384)
    let r1 = async scope(mut tasks) |s| {
        let mut g = match s.group_with_on(mut frames, 4, exec, ctx, compute) {
            Ok(gr) => gr,
            Err(_) => return -3,
        }
        let _ = g.try_spawn(7)
        let _ = g.drain().await
        0
    }
    let r2 = async scope(mut tasks) |s| {
        let mut g = match s.group_budgeted_on[i64, i64, i64](mut frames, 4, 16384, exec, |x| {
            Ok(x + 1)
        }) {
            Ok(gr) => gr,
            Err(_) => return -4,
        }
        let _ = g.try_spawn(9)
        let _ = g.drain().await
        0
    }
    let r3 = async scope(mut tasks) |s| {
        let mut g = match s.group_with_budget_on(mut frames, 4, 16384, exec, ctx, compute) {
            Ok(gr) => gr,
            Err(_) => return -5,
        }
        let _ = g.try_spawn(11)
        let _ = g.drain().await
        0
    }
    let _ = exec.workers()
    let _ = exec.active_workers()
    let _ = exec.queue_capacity()
    let _ = exec.queued()
    let _ = exec.inflight()
    let _ = exec.is_closed()
    let _ = exec.completed()
    let _ = exec.queue_full_count()
    let _ = exec.warm_up()
    let _ = exec.shutdown()
    r1 + r2 + r3
}
"#;
        assert_eq!(check_src(valid), Ok(()));

        let invalid_cases = [
            (
                "missing ! Thread capability on enclosing function",
                "E0316",
                r#"
use std::task

fn pure_work(x: i64) -> Result[i64, i64] {
    Ok(x)
}

fn main(exec: task::Executor) -> i64 ! Async {
    let mut tasks = TaskPool::fixed(4)
    pool frames = StackPool::fixed(8192)
    async scope(mut tasks) |s| {
        let mut g = match s.group_on(mut frames, 2, exec, pure_work) {
            Ok(gr) => gr,
            Err(_) => return -1,
        }
        let _ = g.drain().await
        0
    }
}
"#,
            ),
            (
                "Async effect forbidden on executor worker",
                "E0321",
                r#"
use std::task
use std::clock

fn async_work(x: i64) -> Result[i64, i64] ! Async, Clock {
    let _ = clock::sleep_ms(1).await
    Ok(x)
}

fn main() -> i64 ! Async, Thread, Clock {
    pool ep = StackPool::fixed(4096)
    let exec = match task::executor_start(mut ep, task::default_executor_config()) {
        Ok(e) => e,
        Err(_) => return -1,
    }
    let mut tasks = TaskPool::fixed(4)
    pool frames = StackPool::fixed(8192)
    let r = async scope(mut tasks) |s| {
        let mut g = match s.group_on(mut frames, 2, exec, async_work) {
            Ok(gr) => gr,
            Err(_) => return -2,
        }
        let _ = g.drain().await
        0
    }
    let _ = exec.shutdown()
    r
}
"#,
            ),
            (
                "TcpStream connection handle rejected as executor worker input",
                "E0321",
                r#"
use std::task
use std::net

fn conn_work(move c: net::TcpStream) -> Result[i64, i64] ! Net {
    let _ = c.close()
    Ok(0)
}

fn main() -> i64 ! Async, Thread, Net {
    pool ep = StackPool::fixed(4096)
    let exec = match task::executor_start(mut ep, task::default_executor_config()) {
        Ok(e) => e,
        Err(_) => return -1,
    }
    let mut tasks = TaskPool::fixed(4)
    pool frames = StackPool::fixed(8192)
    let r = async scope(mut tasks) |s| {
        let mut g = match s.group_on(mut frames, 2, exec, conn_work) {
            Ok(gr) => gr,
            Err(_) => return -2,
        }
        let _ = g.drain().await
        0
    }
    let _ = exec.shutdown()
    r
}
"#,
            ),
            (
                "double shutdown of linear Executor handle",
                "E0320",
                r#"
use std::task

fn main() -> i64 ! Thread {
    pool ep = StackPool::fixed(4096)
    let exec = match task::executor_start(mut ep, task::default_executor_config()) {
        Ok(e) => e,
        Err(_) => return -1,
    }
    let _ = exec.shutdown()
    let _ = exec.shutdown()
    0
}
"#,
            ),
            (
                "use Executor in group_on after shutdown",
                "E0320",
                r#"
use std::task

fn work(x: i64) -> Result[i64, i64] {
    Ok(x)
}

fn main() -> i64 ! Async, Thread {
    pool ep = StackPool::fixed(4096)
    let exec = match task::executor_start(mut ep, task::default_executor_config()) {
        Ok(e) => e,
        Err(_) => return -1,
    }
    let _ = exec.shutdown()
    let mut tasks = TaskPool::fixed(4)
    pool frames = StackPool::fixed(8192)
    async scope(mut tasks) |s| {
        let mut g = match s.group_on(mut frames, 2, exec, work) {
            Ok(gr) => gr,
            Err(_) => return -2,
        }
        let _ = g.drain().await
        0
    }
}
"#,
            ),
            (
                "direct core::executor_new outside std::task rejected",
                "E0320",
                r#"
struct W { value: i64 }

fn main() -> i64 ! Thread {
    pool ep = StackPool::fixed(4096)
    let w = W { value: 8 }
    core::executor_new(mut ep, 2, w)
}
"#,
            ),
            (
                "direct core::blocking_run outside std::task rejected",
                "E0320",
                r#"
fn main() -> i64 ! Async {
    core::blocking_run(0, 1, 100)
}
"#,
            ),
            (
                "fs::read_bytes_async requires Async effect",
                "Async",
                r#"
use std::fs

fn main() -> i64 ! FS {
    pool p = StackPool::fixed(512)
    match fs::read_bytes_async(mut p, "a.txt", 32, 100).await {
        Ok(_) => 0,
        Err(_) => 1,
    }
}
"#,
            ),
        ];
        for (label, expected_code, src) in invalid_cases {
            let err = check_src(src).expect_err(&format!("expected error for `{label}`"));
            assert!(
                err.contains(expected_code),
                "case `{label}` expected `{expected_code}`, got:\n{err}"
            );
        }
    }
}
