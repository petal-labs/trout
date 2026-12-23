//! A try_join frame consists of two fixed sets of MIR locals and a resume index per child.
//! Each suspension has a matching cancellation edge with its live lexical cleanups.
use super::*;
use MirOperand::{ConstI64 as C, Local};
use trout_runtime::standard_io::Op;

const COMPLETE: i64 = -1;
const FAILED: i64 = -2;

#[derive(Clone)]
pub(super) struct InlineReturn {
    pub depth: usize,
    pub scalar: Option<String>,
    pub label: String,
    name: String,
    pub mapping_owner: Option<String>,
}
#[derive(Clone)]
pub(super) struct Child {
    pc: String,
    dispatch: String,
    start: String,
    next: String,
    failed: String,
    assembled: String,
    depth: usize,
    sites: Vec<(String, String)>,
}
struct Payload {
    ptr: String,
    ok: ResolvedTy,
    error: ResolvedTy,
}

fn method<'a>(e: &'a Expr, scope: &str, name: &str) -> Option<&'a [CallArg]> {
    let ExprKind::Call { callee, args } = &e.kind else {
        return None;
    };
    let ExprKind::Field {
        target,
        name: called,
    } = &callee.kind
    else {
        return None;
    };
    (called == name && matches!(&target.kind,ExprKind::Ident(n) if n==scope)).then_some(args)
}
fn spawn<'a>(stmt: &'a Stmt, scope: &str) -> Option<(&'a str, &'a Expr)> {
    let StmtKind::Let {
        pattern: Pattern::Ident(name, _),
        value,
        ..
    } = &stmt.kind
    else {
        return None;
    };
    let [arg] = method(value, scope, "spawn")? else {
        return None;
    };
    Some((name, &arg.expr))
}
struct JoinShape<'a> {
    prefix: &'a [Stmt],
    children: [&'a Expr; 2],
    swapped: bool,
}
fn join_shape<'a>(body: &'a Block, scope: &str) -> Result<JoinShape<'a>, LowerError> {
    let tail = body
        .tail
        .as_deref()
        .ok_or_else(|| err("scope requires an awaited join"))?;
    let ExprKind::Await(join) = &tail.kind else {
        return Err(err("scope must await its join"));
    };
    let Some([a, b]) = method(join, scope, "try_join") else {
        return Err(err("expected scope.try_join(a,b).await"));
    };
    let [prefix @ .., st_a, st_b] = body.stmts.as_slice() else {
        return Err(err("try_join needs two spawned futures"));
    };
    let (na, fa) = spawn(st_a, scope).ok_or_else(|| err("expected first named spawn"))?;
    let (nb, fb) = spawn(st_b, scope).ok_or_else(|| err("expected second named spawn"))?;
    let (ExprKind::Ident(first), ExprKind::Ident(second)) = (&a.expr.kind, &b.expr.kind) else {
        return Err(err("try_join expects named futures"));
    };
    let order = (first.as_str(), second.as_str());
    if first == second || (order != (na, nb) && order != (nb, na)) {
        return Err(err("try_join must join both distinct spawned futures"));
    }
    let swapped = order == (nb, na);
    Ok(JoinShape {
        prefix,
        children: [fa, fb],
        swapped,
    })
}
impl FnLowerer<'_> {
    pub(super) fn inline_async(
        &mut self,
        decl: &FnDecl,
        subst: BTreeMap<String, ResolvedTy>,
        args: Vec<(MirOperand, MirType)>,
        closures: BTreeMap<String, Closure>,
        ret: ResolvedTy,
    ) -> Result<LoweredVal, LowerError> {
        if self.inline.iter().any(|r| r.name == decl.sig.name) {
            return Err(err(
                "recursive suspension requires an unbounded future frame",
            ));
        }
        let vars = self.frame_parameters(&decl.sig, &subst, args)?;
        let (dst, scalar, label) = self.frame_return(&decl.sig.name, &ret)?;
        let vars = std::mem::replace(&mut self.vars, vars);
        let subst = std::mem::replace(&mut self.subst, subst);
        let closures = std::mem::replace(&mut self.closures, closures);
        let loops = std::mem::take(&mut self.loop_stack);
        let expressions = std::mem::take(&mut self.regions.expressions);
        let outer_ret = std::mem::replace(&mut self.ret_ty, ret.clone());
        let outer_dst = std::mem::replace(&mut self.ret_out_ptr, dst.clone());
        let result = self.lower_block(&decl.body, Some(&ret))?;
        if !self.terminated {
            self.emit_return_val(result)?;
        }
        self.inline.pop();
        self.vars = vars;
        self.subst = subst;
        self.closures = closures;
        self.ret_ty = outer_ret;
        self.ret_out_ptr = outer_dst;
        self.loop_stack = loops;
        self.regions.expressions = expressions;
        self.start_block(label);
        Ok(match (dst, scalar) {
            (Some(ptr_local), _) => LoweredVal::AggregatePtr { ptr_local, ty: ret },
            (_, Some(n)) => LoweredVal::Scalar {
                op: Local(n),
                ty: ret,
            },
            _ => LoweredVal::Unit,
        })
    }

    fn frame_parameters(
        &mut self,
        sig: &FnSig,
        subst: &BTreeMap<String, ResolvedTy>,
        args: Vec<(MirOperand, MirType)>,
    ) -> Result<BTreeMap<String, VarBinding>, LowerError> {
        let mut vars = BTreeMap::new();
        let mut args = args.into_iter();
        for p in &sig.params {
            let Param::Named { name, ty, mode, .. } = p else {
                return Err(err("expected named async parameter"));
            };
            let ty = match ty {
                ParamType::StackPool => ResolvedTy::StackPool,
                ParamType::Type(t) => self.index.resolve_type(t, subst)?,
            };
            if ty == ResolvedTy::FnClosure {
                continue;
            }
            let (arg, mty) = args.next().ok_or_else(|| err("missing async argument"))?;
            let by_ref =
                *mode == ParamMode::Mut && !ty.is_aggregate() && ty != ResolvedTy::StackPool;
            let local = self.fresh_local("frame_arg", mty);
            if let Local(n) = &arg {
                self.regions.mark(&local, self.regions.origin(n));
            }
            self.emit(MirStmt::Assign {
                dst: local.clone(),
                val: arg,
            });
            vars.insert(
                name.clone(),
                VarBinding {
                    mir_name: local,
                    ty,
                    is_ptr_to_scalar: by_ref,
                },
            );
        }
        Ok(vars)
    }
    fn frame_return(
        &mut self,
        name: &str,
        ret: &ResolvedTy,
    ) -> Result<(Option<String>, Option<String>, String), LowerError> {
        let dst = if ret.is_aggregate() {
            Some(self.alloc_aggregate("frame_out", ret)?)
        } else {
            None
        };
        let scalar = (!ret.is_aggregate() && *ret != ResolvedTy::Unit)
            .then(|| self.fresh_local("frame_scalar", ret.scalar_mir_type()));
        let label = self.fresh_bb("frame_return");
        let depth = self.regions.scopes.len();
        let mapping_owner = self
            .index
            .owns_pool(ret)
            .then(|| self.return_mapping_owner());
        self.inline.push(InlineReturn {
            mapping_owner,
            name: name.into(),
            label: label.clone(),
            depth,
            scalar: scalar.clone(),
        });
        Ok((dst, scalar, label))
    }

    fn jump(&mut self, label: &str) {
        self.terminate(MirTerminator::Jump(label.into()));
    }
    fn schedule(&mut self, op: Op, arg: MirOperand) {
        let n = self.runtime_call(
            "trout_rt_input",
            MirType::I64,
            vec![
                (C(op as i64), MirType::I64),
                (C(0), MirType::PtrI64),
                (C(0), MirType::I64),
                (arg, MirType::I64),
                (C(0), MirType::PtrI64),
            ],
        );
        let ok = self.compare(n, MirCmp::Eq, C(0));
        self.emit_trap_if_zero(ok, 106);
    }
    fn set_pc(&mut self, pc: &str, value: i64) {
        self.emit(MirStmt::Assign {
            dst: pc.into(),
            val: C(value),
        });
    }
    pub(super) fn suspendable_call(
        &mut self,
        op: Op,
        name: &str,
        params: Vec<(MirOperand, MirType)>,
    ) -> MirOperand {
        if self.task.is_none() || !op.can_suspend() {
            return self.runtime_call(name, MirType::I64, params);
        }
        let resume = self.fresh_bb("resume_io");
        let cancel = self.fresh_bb("drop_cancelled");
        let pending = self.fresh_bb("suspended");
        let ready = self.fresh_bb("ready");
        let task = self.task.as_mut().unwrap();
        task.sites.push((resume.clone(), cancel.clone()));
        let (site, pc, next, depth, assembled) = (
            task.sites.len() as i64,
            task.pc.clone(),
            task.next.clone(),
            task.depth,
            task.assembled.clone(),
        );
        self.start_block(resume);
        let n = self.runtime_call(name, MirType::I64, params);
        let suspended = self.compare(
            n.clone(),
            MirCmp::Eq,
            C(trout_runtime::standard_io::IO_PENDING),
        );
        self.branch(suspended, &pending, &ready);
        self.start_block(pending);
        self.set_pc(&pc, site);
        self.jump(&next);
        self.start_block(cancel);
        self.drop_scopes_from(depth);
        self.jump(&assembled);
        self.start_block(ready);
        n
    }
    pub(super) fn lower_scope(
        &mut self,
        pool: &CallArg,
        scope: &str,
        body: &Block,
    ) -> Result<LoweredVal, LowerError> {
        if self.task.is_some() {
            return Err(err(
                "nested task scopes inside a spawned future are unsupported",
            ));
        }
        let LoweredVal::Scalar {
            op: capacity,
            ty: ResolvedTy::TaskPool,
        } = self.lower_expr(&pool.expr, None)?
        else {
            return Err(err("async scope requires mut TaskPool"));
        };
        if pool.mode != ParamMode::Mut {
            return Err(err("async scope requires mut TaskPool"));
        }
        let join = join_shape(body, scope)?;
        let vars = self.vars.clone();
        let closures = self.closures.clone();
        self.regions.scopes.push(None);
        self.regions.file_owners.push(Vec::new());
        for stmt in join.prefix {
            self.lower_stmt(stmt)?;
        }
        let result = self.lower_pair(capacity, join.children, join.swapped)?;
        self.vars = vars;
        self.closures = closures;
        let depth = self.regions.scopes.len() - 1;
        Regions::check(self.value_region(&result), depth)?;
        self.drop_scopes_from(depth);
        self.regions.scopes.pop();
        self.regions.file_owners.pop();
        Ok(result)
    }
    fn lower_pair(
        &mut self,
        capacity: MirOperand,
        exprs: [&Expr; 2],
        swapped: bool,
    ) -> Result<LoweredVal, LowerError> {
        let assembled = self.fresh_bb("assemble");
        let round = self.fresh_bb("round");
        let dispatch = [self.fresh_bb("poll_first"), self.fresh_bb("poll_second")];
        let mut children: [Child; 2] = std::array::from_fn(|i| Child {
            pc: self.fresh_local("frame_pc", MirType::I64),
            dispatch: dispatch[i].clone(),
            start: self.fresh_bb("spawn"),
            next: if i == 0 {
                dispatch[1].clone()
            } else {
                round.clone()
            },
            failed: self.fresh_bb("child_error"),
            assembled: assembled.clone(),
            depth: self.regions.scopes.len(),
            sites: Vec::new(),
        });
        for c in &children {
            self.set_pc(&c.pc, 0);
        }
        self.schedule(Op::ScopeBegin, capacity);
        self.jump(&dispatch[0]);
        let first = self.lower_child(&mut children[0], exprs[0])?;
        let second = self.lower_child(&mut children[1], exprs[1])?;
        if first.error != second.error {
            return Err(err("try_join children must have the same error type"));
        }
        self.child_dispatchers(&children);
        self.start_block(round);
        let a = self.compare(Local(children[0].pc.clone()), MirCmp::Eq, C(COMPLETE));
        let b = self.compare(Local(children[1].pc.clone()), MirCmp::Eq, C(COMPLETE));
        let done = self.math(MirBinOp::BitAnd, a, b);
        let wait = self.fresh_bb("wait_ready");
        self.branch(done, &assembled, &wait);
        self.start_block(wait);
        self.schedule(Op::ScopeWait, C(0));
        self.jump(&dispatch[0]);
        self.start_block(assembled);
        self.schedule(Op::ScopeEnd, C(0));
        self.join_value(&children, [first, second], swapped)
    }
    fn child_dispatchers(&mut self, children: &[Child; 2]) {
        for i in 0..2 {
            let c = &children[i];
            self.start_block(c.dispatch.clone());
            self.schedule(Op::ScopeTask, C(i as i64));
            self.dispatch(c, false);
            self.start_block(c.failed.clone());
            self.set_pc(&c.pc, FAILED);
            self.schedule(Op::ScopeCancel, C((1 - i) as i64));
            self.dispatch(&children[1 - i], true);
        }
    }
    fn lower_child(&mut self, c: &mut Child, expr: &Expr) -> Result<Payload, LowerError> {
        self.start_block(c.start.clone());
        self.task = Some(c.clone());
        let result = self.lower_expr(expr, None)?;
        *c = self.task.take().unwrap();
        let LoweredVal::AggregatePtr {
            ptr_local,
            ty: ResolvedTy::Enum { name, type_args },
        } = result
        else {
            return Err(err("spawned futures must return Result"));
        };
        let [ok, error] = type_args.as_slice() else {
            return Err(err("spawned futures must return Result"));
        };
        if name != "Result" {
            return Err(err("spawned futures must return Result"));
        }
        let tag = self.word(&ptr_local, 0);
        self.set_pc(&c.pc, COMPLETE);
        self.branch(tag, &c.next, &c.failed);
        Ok(Payload {
            ptr: ptr_local,
            ok: ok.clone(),
            error: error.clone(),
        })
    }
    fn dispatch(&mut self, c: &Child, cancel: bool) {
        let labels = c.sites.iter().map(|(r, k)| if cancel { k } else { r });
        let mut entries = (!cancel)
            .then_some((0, &c.start))
            .into_iter()
            .chain(labels.enumerate().map(|(i, l)| (i as i64 + 1, l)));
        for (id, label) in &mut entries {
            let matched = self.compare(Local(c.pc.clone()), MirCmp::Eq, C(id));
            let next = self.fresh_bb("next_state");
            self.branch(matched, label, &next);
            self.start_block(next);
        }
        self.jump(if cancel { &c.assembled } else { &c.next });
    }
    fn join_value(
        &mut self,
        children: &[Child; 2],
        values: [Payload; 2],
        swapped: bool,
    ) -> Result<LoweredVal, LowerError> {
        let order = if swapped { [1, 0] } else { [0, 1] };
        let ty = ResolvedTy::Enum {
            name: "Result".into(),
            type_args: vec![
                ResolvedTy::Tuple(order.iter().map(|&i| values[i].ok.clone()).collect()),
                values[0].error.clone(),
            ],
        };
        let ptr = self.alloc_aggregate("joined", &ty)?;
        let done = self.fresh_bb("joined");
        for (c, v) in children.iter().zip(&values) {
            let error = self.fresh_bb("copy_error");
            let next = self.fresh_bb("next_result");
            let failed = self.compare(Local(c.pc.clone()), MirCmp::Eq, C(FAILED));
            self.branch(failed, &error, &next);
            self.start_block(error);
            self.put_word(&ptr, 0, C(0));
            let value = self.load_val_from_words(&v.ptr, 1, &v.error)?;
            self.store_val_into_words(&value, &ptr, 1)?;
            self.jump(&done);
            self.start_block(next);
        }
        self.put_word(&ptr, 0, C(1));
        let mut offset = 1;
        for i in order {
            let v = &values[i];
            let value = self.load_val_from_words(&v.ptr, 1, &v.ok)?;
            self.store_val_into_words(&value, &ptr, offset)?;
            offset += self.index.word_count(&v.ok)?;
        }
        self.start_block(done);
        Ok(LoweredVal::AggregatePtr { ptr_local: ptr, ty })
    }
}
