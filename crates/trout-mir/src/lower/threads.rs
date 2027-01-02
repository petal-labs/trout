//! Workers receive independent flat frames; no borrowed Trout address crosses a thread.
use super::*;
use trout_runtime::{standard_io::Op, threads};

impl WorkspaceIndex {
    pub(super) fn thread_value(&self, ty: &ResolvedTy) -> Result<(), LowerError> {
        match ty {
            ResolvedTy::Int(_) | ResolvedTy::F64 => Ok(()),
            ResolvedTy::Tuple(parts) => parts.iter().try_for_each(|p| self.thread_value(p)),
            ResolvedTy::Struct { name, type_args } if !trout_check::linear_handle(name) => {
                let fields = self.struct_fields(name, type_args)?;
                if !fields.is_empty() {
                    return fields
                        .iter()
                        .try_for_each(|(_, ty, _)| self.thread_value(ty));
                }
                Err(err("thread payload requires an initialized value"))
            }
            _ => Err(err(
                "thread payloads must be copied scalars, synchronization handles, or records of those values; pools and borrowed views cannot cross workers",
            )),
        }
    }
}
impl FnLowerer<'_> {
    pub(super) fn thread_buffer(
        &mut self,
        op: Op,
        args: &[CallArg],
    ) -> Result<LoweredVal, LowerError> {
        let (buf, id, owner) = match args {
            [] if matches!(op, Op::ThreadSupported | Op::ThreadYield) => {
                (None, MirOperand::ConstI64(0), MirOperand::ConstI64(0))
            }
            [id] if !threads::creates(op) => {
                (None, self.int_expr(&id.expr)?, MirOperand::ConstI64(0))
            }
            [p, buf] if threads::creates(op) => {
                (Some(buf), MirOperand::ConstI64(0), self.resource_owner(p)?)
            }
            [p, workers, buf] if op == Op::ExecutorNew => (
                Some(buf),
                self.int_expr(&workers.expr)?,
                self.resource_owner(p)?,
            ),
            [id, buf] => (Some(buf), self.int_expr(&id.expr)?, MirOperand::ConstI64(0)),
            _ => return Err(err("invalid synchronization operation")),
        };
        let (slot, words) = if let Some(buf) = buf {
            let LoweredVal::AggregatePtr { ptr_local, ty } = self.lower_expr(&buf.expr, None)?
            else {
                return Err(err("synchronization requires a typed value frame"));
            };
            if op.writes() && buf.mode != ParamMode::Mut {
                return Err(err("synchronization output requires a mut frame"));
            }
            self.index.thread_value(&ty)?;
            (ptr_local, self.index.word_count(&ty)?)
        } else {
            let slot = self.fresh_local("thread_empty", MirType::PtrI64);
            self.emit(MirStmt::StackAllocWords {
                dst: slot.clone(),
                words: 1,
            });
            (slot, 0)
        };
        Ok(LoweredVal::Scalar {
            op: self.call_buffer(
                op,
                slot,
                MirOperand::ConstI64((words * 8) as i64),
                id,
                owner,
            ),
            ty: ResolvedTy::Int(IntKind::I64),
        })
    }
    pub(super) fn thread_pair(&mut self, args: &[CallArg]) -> Result<LoweredVal, LowerError> {
        let [a, fa, b, fb] = args else {
            return Err(err("thread scope requires two workers"));
        };
        let mut jobs = Vec::new();
        for (frame, work) in [(a, fa), (b, fb)] {
            let LoweredVal::AggregatePtr {
                ptr_local,
                ty: ResolvedTy::Struct { name, type_args },
            } = self.lower_expr(&frame.expr, None)?
            else {
                return Err(err("expected a private thread job frame"));
            };
            if name != "std__thread__Job" || type_args.len() != 2 || frame.mode != ParamMode::Mut {
                return Err(err("invalid thread job frame"));
            }
            for t in &type_args {
                self.index.thread_value(t)?;
            }
            let words = self.index.word_count(&ResolvedTy::Struct {
                name,
                type_args: type_args.clone(),
            })? as usize;
            let ExprKind::Ident(n) = &work.expr.kind else {
                return Err(err("invalid thread worker"));
            };
            let closure = self
                .closures
                .get(n)
                .cloned()
                .ok_or_else(|| err("missing thread worker"))?;
            if !closure.captures.is_empty()
                || !closure.captured_closures.is_empty()
                || closure.suspends
            {
                return Err(err(
                    "thread workers must take captures explicitly as copied arguments and cannot suspend",
                ));
            }
            let bindings = BTreeMap::from([("work".into(), closure)]);
            let tag = self.index.closure_tag_for((
                "std__thread__run_job".into(),
                type_args.clone(),
                bindings.clone(),
            ))?;
            let worker = self.index.enqueue_mono(
                "std__thread__run_job".into(),
                type_args,
                bindings,
                Some(tag),
            );
            jobs.push((worker, ptr_local, words));
        }
        let [(left, x, n), (right, y, m)] = jobs.try_into().unwrap();
        self.index
            .runtime_fns
            .entry("trout_rt_thread_pair".into())
            .or_insert_with(|| MirExternFn {
                name: "trout_rt_thread_pair".into(),
                params: vec![MirType::PtrI64; 4],
                ret_ty: MirType::I64,
                c_abi: None,
            });
        let dst = self.fresh_local("thread_status", MirType::I64);
        self.emit(MirStmt::ThreadPair {
            dst: dst.clone(),
            workers: [left, right],
            frames: [x, y],
            words: [n, m],
        });
        Ok(LoweredVal::Scalar {
            op: MirOperand::Local(dst),
            ty: ResolvedTy::Int(IntKind::I64),
        })
    }
}

// Generic specialization can determine an overload or a callback's effects
// after source checking. Follow the exact generated call targets before codegen.
pub(super) fn check_worker_calls(
    functions: &[MirFn],
    ambient: &BTreeSet<String>,
    index: &WorkspaceIndex,
) -> Result<(), LowerError> {
    let by_name: BTreeMap<_, _> = functions
        .iter()
        .map(|f| (f.export_name.as_str(), f))
        .collect();
    let mut pending = Vec::new();
    for stmt in functions
        .iter()
        .flat_map(|f| &f.blocks)
        .flat_map(|b| &b.stmts)
    {
        match stmt {
            MirStmt::ThreadPair { workers, .. } => {
                pending.extend(workers.iter().map(String::as_str));
            }
            MirStmt::ExecutorSubmit { worker_fn, .. } => {
                pending.push(worker_fn.as_str());
            }
            _ => {}
        }
    }
    let mut seen = BTreeSet::new();
    while let Some(name) = pending.pop() {
        if !seen.insert(name) {
            continue;
        }
        if ambient.contains(name) || index.extern_fns.contains_key(name) {
            return Err(err(format!(
                "thread worker cannot call ambient function {name}"
            )));
        }
        if let Some(f) = by_name.get(name) {
            for stmt in f.blocks.iter().flat_map(|b| &b.stmts) {
                match stmt {
                    MirStmt::Call { callee, .. } => pending.push(callee.linkage()),
                    MirStmt::PrintI64 { .. }
                    | MirStmt::PrintF64 { .. }
                    | MirStmt::PrintStr { .. }
                    | MirStmt::PrintBytes { .. } => {
                        return Err(err("thread worker cannot print to ambient stdout"));
                    }
                    _ => {}
                }
            }
        }
    }
    Ok(())
}
