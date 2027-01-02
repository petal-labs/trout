//! Pooled synchronization objects have sealed identities and may be copied between workers.
use super::*;

pub fn thread_handle(n: &str) -> bool {
    matches!(
        n,
        "std__thread__AtomicI64"
            | "std__thread__AtomicU64"
            | "std__thread__AtomicBool"
            | "std__thread__Mutex"
            | "std__thread__RwLock"
            | "std__thread__Semaphore"
            | "std__thread__Barrier"
    )
}

impl CallChecker<'_> {
    // A worker receives one explicit copy. Its type must have no address into
    // another thread's pool, including when nested inside a user-defined record.
    fn thread_value(&self, ty: &ValueType, depth: usize) -> bool {
        if ty.is_integer() || matches!(ty.name.as_str(), "bool" | "f64") {
            return true;
        }
        if depth > 64 || crate::linear_handle(&ty.name) {
            return false;
        }
        if ty.name == "()" {
            return ty.args.iter().all(|t| self.thread_value(t, depth + 1));
        }
        let Some(s) = self.index.structs.get(&ty.name) else {
            return false;
        };
        let bindings = s
            .generics
            .iter()
            .filter(|g| !g.is_effect)
            .map(|g| g.name.clone())
            .zip(ty.args.iter().cloned())
            .collect();
        !s.fields.is_empty()
            && s.fields.iter().all(|f| {
                ValueType::from_ast(&f.ty, &bindings)
                    .is_some_and(|t| self.thread_value(&t, depth + 1))
            })
    }
    fn thread_worker(&self, worker: &Expr, input: Option<&ValueType>) -> Result<(), String> {
        let forbidden = |eff: &str| !matches!(eff, "Mem" | "Alloc" | "Thread");
        let inspect = |sig: &FnSig| sig.effects.iter().any(|e| forbidden(&e.name));
        match &worker.kind {
            ExprKind::Ident(n) if !self.locals.contains_key(n) => {
                if self.index.functions.get(n).is_none_or(|f| inspect(f.sig)) {
                    return Err(
                        "a thread worker must declare only Thread and worker-local memory effects"
                            .into(),
                    );
                }
            }
            ExprKind::Closure { modes, .. } if modes.contains(&ParamMode::Mut) => {
                return Err("thread worker parameters cannot be `mut`".into());
            }
            ExprKind::Closure { params, body, .. } => {
                // Closure parameters acquire their concrete types from the matching
                // worker input. Resolve method effects again with these bindings.
                let mut diagnostics = Vec::new();
                let mut calls = ResolvedCalls::new();
                let mut typed = (**body).clone();
                let mut checker = CallChecker {
                    contract_visibility: self.contract_visibility,
                    member_callees: Default::default(),
                    thread_library: self.thread_library,
                    generics: self.generics,
                    index: self.index,
                    file_idx: self.file_idx,
                    symbol: self.symbol,
                    locals: params.iter().map(|p| (p.clone(), input.cloned())).collect(),
                    types: HashMap::new(),
                    unit_calls: Default::default(),
                    std_code: self.std_code,
                    ret: None,
                    pending_variants: Vec::new(),
                    resolved_calls: &mut calls,
                    diagnostics: &mut diagnostics,
                    scope_var: None,
                    callback_modes: Default::default(),
                    closure_params: Default::default(),
                };
                visit::VisitMut::expr(&mut checker, &mut typed);
                if let Some(error) = diagnostics.into_iter().next() {
                    return Err(error.message);
                }
                let mut capture = false;
                let mut ambient = false;
                visit::expr(body, &mut |e| {
                    if matches!(&e.kind, ExprKind::SelfRef)
                        || matches!(&e.kind,ExprKind::Ident(n) if self.locals.contains_key(n) && !params.contains(n))
                    {
                        capture = true;
                    }
                    if matches!(&e.kind, ExprKind::Await(_) | ExprKind::AsyncScope { .. }) {
                        ambient = true;
                    }
                    if let ExprKind::Call { callee, .. } = &e.kind {
                        if calls
                            .get(&(self.file_idx, e.span))
                            .is_some_and(|c| c.effects.iter().any(|eff| forbidden(eff)))
                        {
                            ambient = true;
                        }
                        let name = match &callee.kind {
                            ExprKind::Ident(n) => n.clone(),
                            ExprKind::Path(p) => p.display_str(),
                            _ => return,
                        };
                        if self
                            .index
                            .functions
                            .get(&name)
                            .is_some_and(|f| inspect(f.sig))
                            || crate::system_effects::host_effects(&name)
                                .iter()
                                .any(|eff| forbidden(eff))
                        {
                            ambient = true;
                        }
                    }
                });
                if capture {
                    return Err("a thread worker must take captured values explicitly through its input argument".into());
                }
                if ambient {
                    return Err(
                        "a thread worker cannot suspend or call ambient host effects".into(),
                    );
                }
            }
            _ => {
                return Err(
                    "a thread worker must be a named function or a capture-free closure".into(),
                );
            }
        }
        Ok(())
    }

    pub(super) fn check_thread_call(&self, name: &str, args: &[CallArg]) -> Result<(), String> {
        if !self.thread_library && matches!(name, "std__thread__scope" | "std__thread__scope_into")
        {
            let (left, right, inputs) = match args {
                [left, a, right, b] => (left, right, vec![a, b]),
                [left, a, out_a, right, b, out_b] => (left, right, vec![a, b, out_a, out_b]),
                _ => return Err("invalid scoped worker arguments".into()),
            };
            self.thread_worker(&left.expr, self.types.get(&inputs[0].expr.span))?;
            let right_input = if inputs.len() == 2 { 1 } else { 2 };
            self.thread_worker(&right.expr, self.types.get(&inputs[right_input].expr.span))?;
            for input in inputs {
                if self
                    .types
                    .get(&input.expr.span)
                    .is_some_and(|t| !self.thread_value(t, 0))
                {
                    return Err("thread inputs and results must be copied scalars, synchronization handles, or records of those values".into());
                }
            }
        }
        if matches!(name, "std__thread__mutex" | "std__thread__rwlock")
            && let Some(v) = args.get(1)
            && self
                .types
                .get(&v.expr.span)
                .is_some_and(|t| !self.thread_value(t, 0))
        {
            return Err("a synchronized payload must be an initialized value without pool references or linear handles".into());
        }
        Ok(())
    }
}
