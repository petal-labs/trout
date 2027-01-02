//! A try_join frame consists of two fixed sets of MIR locals and a resume index per child.
//! Each suspension has a matching cancellation edge with its live lexical cleanups.
use super::*;
use MirOperand::{ConstI64 as C, Local};
use trout_runtime::standard_io::{Op, Subsystem};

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
    pub(super) pc: String,
    pub(super) dispatch: String,
    pub(super) start: String,
    pub(super) next: String,
    pub(super) failed: String,
    pub(super) assembled: String,
    pub(super) depth: usize,
    pub(super) sites: Vec<(String, String)>,
    pub(super) budget: Option<String>,
    pub(super) budget_used: bool,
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
    pub(super) fn inlining(&self, key: &str) -> bool {
        self.inline.iter().any(|r| r.name == key)
    }

    pub(super) fn inline_async(
        &mut self,
        key: &str,
        decl: &FnDecl,
        subst: BTreeMap<String, ResolvedTy>,
        args: Vec<(MirOperand, MirType)>,
        closures: BTreeMap<String, Closure>,
        ret: ResolvedTy,
    ) -> Result<LoweredVal, LowerError> {
        // Inlining re-enters by name, so any recursion here would inline without bound,
        // whatever callbacks it forwards; closure re-wrapping is bounded before this call.
        if self.inlining(key) {
            return Err(err(format!(
                "recursive function `{}` suspends inside an `async scope` task, which would need an unbounded future frame; rewrite the recursion as a loop",
                decl.sig.name
            )));
        }
        let vars = self.frame_parameters(&decl.sig, &subst, args)?;
        let (dst, scalar, label) = self.frame_return(key, &ret)?;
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
            // The inlined body sees the caller's own storage.
            if let Local(n) = &arg
                && mty != MirType::I64
            {
                self.regions.alias(&local, n);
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
    pub(super) fn frame_return(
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
        debug_assert!(!op.writes());
        let n = self.runtime_call(
            Subsystem::symbol_for(op),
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
    pub(super) fn call_coop_turn_budget(&mut self) -> MirOperand {
        self.runtime_call(
            Subsystem::symbol_for(Op::CoopTurnBudget),
            MirType::I64,
            vec![
                (C(Op::CoopTurnBudget as i64), MirType::I64),
                (C(0), MirType::PtrI64),
                (C(0), MirType::I64),
                (C(0), MirType::I64),
                (C(0), MirType::PtrI64),
            ],
        )
    }

    pub(super) fn call_coop_budget_sync(&mut self, rem: MirOperand) {
        let _ = self.runtime_call(
            Subsystem::symbol_for(Op::CoopBudgetSync),
            MirType::I64,
            vec![
                (C(Op::CoopBudgetSync as i64), MirType::I64),
                (C(0), MirType::PtrI64),
                (C(0), MirType::I64),
                (rem, MirType::I64),
                (C(0), MirType::PtrI64),
            ],
        );
    }

    /// Emits a zero-overhead cooperative execution budget checkpoint inside an active async task.
    ///
    /// Fast path is one wrapping subtraction (`budget -= 1`) and a branch on `budget == 0`.
    /// When budgets are disabled (`budget` starts at `0`), the first decrement produces `-1` and
    /// never triggers the yield slow path. Ordinary synchronous functions (`self.task.is_none()`)
    /// and persistent multithreaded executor workers (`budget.is_none()`) emit no instructions.
    pub(super) fn emit_coop_checkpoint(&mut self) {
        if self.terminated {
            return;
        }
        let Some(budget_local) = self.task.as_ref().and_then(|t| t.budget.clone()) else {
            return;
        };
        self.task.as_mut().unwrap().budget_used = true;
        let dec = self.math(MirBinOp::Sub, Local(budget_local.clone()), C(1));
        self.emit(MirStmt::Assign {
            dst: budget_local.clone(),
            val: dec,
        });
        let exhausted = self.compare(Local(budget_local), MirCmp::Eq, C(0));
        let yield_bb = self.fresh_bb("coop_yield");
        let resume_bb = self.fresh_bb("resume_coop");
        let cancel_bb = self.fresh_bb("drop_coop");
        let pending_bb = self.fresh_bb("coop_pending");
        let cont_bb = self.fresh_bb("coop_cont");
        self.branch(exhausted, &yield_bb, &cont_bb);

        let task = self.task.as_mut().unwrap();
        task.sites.push((resume_bb.clone(), cancel_bb.clone()));
        let (site, pc, next, depth, assembled) = (
            task.sites.len() as i64,
            task.pc.clone(),
            task.next.clone(),
            task.depth,
            task.assembled.clone(),
        );

        self.start_block(yield_bb);
        let y = self.runtime_call(
            Subsystem::symbol_for(Op::CoopYield),
            MirType::I64,
            vec![
                (C(Op::CoopYield as i64), MirType::I64),
                (C(0), MirType::PtrI64),
                (C(0), MirType::I64),
                (C(-1), MirType::I64),
                (C(0), MirType::PtrI64),
            ],
        );
        let is_pending = self.compare(y, MirCmp::Eq, C(trout_runtime::standard_io::IO_PENDING));
        self.branch(is_pending, &pending_bb, &cont_bb);

        self.start_block(pending_bb);
        self.set_pc(&pc, site);
        self.jump(&next);

        self.start_block(resume_bb);
        let _ = self.runtime_call(
            Subsystem::symbol_for(Op::CoopYield),
            MirType::I64,
            vec![
                (C(Op::CoopYield as i64), MirType::I64),
                (C(0), MirType::PtrI64),
                (C(0), MirType::I64),
                (C(-1), MirType::I64),
                (C(0), MirType::PtrI64),
            ],
        );
        self.jump(&cont_bb);

        self.start_block(cancel_bb);
        self.drop_scopes_from(depth);
        self.jump(&assembled);

        self.start_block(cont_bb);
    }

    pub(super) fn suspendable_call(
        &mut self,
        op: Op,
        name: &str,
        params: Vec<(MirOperand, MirType)>,
    ) -> MirOperand {
        if !op.can_suspend() {
            return self.runtime_call(name, MirType::I64, params);
        }
        if self.task.is_none() {
            if self.group_scope.is_some() {
                return self.group_producer_suspendable_call(op, name, params);
            }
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
        if op != Op::CoopYield && self.task.as_ref().is_some_and(|t| t.budget.is_some()) {
            let res_local = self.fresh_local("io_ready_res", MirType::I64);
            self.emit(MirStmt::Assign {
                dst: res_local.clone(),
                val: n,
            });
            self.emit_coop_checkpoint();
            return Local(res_local);
        }
        n
    }
    pub(super) fn lower_scope(
        &mut self,
        pool: &CallArg,
        scope: &str,
        body: &Block,
        expected: Option<&ResolvedTy>,
    ) -> Result<LoweredVal, LowerError> {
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
        let (group_uses, static_uses) = task_group::scan_scope_uses(body, scope);
        if group_uses > 0 {
            if static_uses > 0 {
                return Err(err(
                    "cannot mix `scope.group` with static `spawn`/`try_join`/`race` in the same `async scope`",
                ));
            }
            if group_uses > 1 {
                return Err(err(
                    "at most one `scope.group` or `scope.group_with` is allowed per `async scope`",
                ));
            }
            return self.lower_dynamic_group_scope(capacity, scope, body, expected);
        }
        let race = body.tail.as_deref().and_then(|tail| {
            if let ExprKind::Await(call) = &tail.kind {
                method(call, scope, "race")
            } else {
                None
            }
        });
        let (prefix, race_children, join) = if let Some(args) = race {
            if args.len() < 2 || args.len() > body.stmts.len() {
                return Err(err(
                    "scope.race requires at least two named spawned futures",
                ));
            }
            let (prefix, spawned) = body.stmts.split_at(body.stmts.len() - args.len());
            let mut children = Vec::new();
            let mut names = BTreeSet::new();
            for stmt in spawned {
                let (name, expr) =
                    spawn(stmt, scope).ok_or_else(|| err("race expects named spawns"))?;
                if !names.insert(name) {
                    return Err(err("duplicate race child"));
                }
                children.push(expr);
            }
            for arg in args {
                if !matches!(&arg.expr.kind, ExprKind::Ident(n) if names.remove(n.as_str())) {
                    return Err(err("race must select each spawned future exactly once"));
                }
            }
            (prefix, children, None)
        } else {
            let join = join_shape(body, scope)?;
            (join.prefix, Vec::new(), Some(join))
        };
        let vars = self.vars.clone();
        let closures = self.closures.clone();
        self.regions.scopes.push(None);
        self.regions.file_owners.push(Vec::new());
        for stmt in prefix {
            self.lower_stmt(stmt)?;
        }
        let mut parent = self.task.take();
        let result = if let Some(join) = join {
            self.check_sibling_captures(&join.children)?;
            self.lower_pair(capacity, join.children, join.swapped, parent.as_mut())?
        } else {
            self.check_sibling_captures(&race_children)?;
            self.lower_race(capacity, &race_children, parent.as_mut(), expected)?
        };
        self.task = parent;
        self.vars = vars;
        self.closures = closures;
        let depth = self.regions.scopes.len() - 1;
        let src = self.value_region(&result);
        self.regions
            .check_depth(src, depth, "it is the value of the task scope that owns it");
        self.drop_scopes_from(depth);
        self.regions.scopes.pop();
        self.regions.file_owners.pop();
        Ok(result)
    }
    // The first ready branch owns the result. Every pending sibling jumps
    // through the cleanup corresponding to its *current* suspension site.
    fn lower_race(
        &mut self,
        capacity: MirOperand,
        branches: &[&Expr],
        mut parent: Option<&mut Child>,
        expected: Option<&ResolvedTy>,
    ) -> Result<LoweredVal, LowerError> {
        let count = branches.len() as i64;
        let enough = self.compare(capacity, MirCmp::Ge, C(count));
        self.emit_trap_if_zero(enough, 106);
        self.schedule(Op::ScopeBeginMany, C(count));
        let round = self.fresh_bb("race_round");
        let cleanup = self.fresh_bb("race_cleanup");
        let winner = self.fresh_local("race_winner", MirType::I64);
        let dispatch: Vec<_> = branches
            .iter()
            .map(|_| self.fresh_bb("poll_candidate"))
            .collect();
        let mut children = Vec::new();
        let mut values: Vec<LoweredVal> = Vec::new();
        for (i, _) in branches.iter().enumerate() {
            let c = Child {
                pc: self.fresh_local("frame_pc", MirType::I64),
                dispatch: dispatch[i].clone(),
                start: self.fresh_bb("candidate"),
                failed: String::new(),
                next: dispatch.get(i + 1).unwrap_or(&round).clone(),
                assembled: self.fresh_bb("candidate_dropped"),
                depth: self.regions.scopes.len(),
                sites: Vec::new(),
                budget: Some(self.fresh_local("coop_rem", MirType::I64)),
                budget_used: false,
            };
            self.set_pc(&c.pc, 0);
            children.push(c);
        }
        if let Some(p) = parent.as_deref_mut()
            && let Some(pb) = p.budget.clone()
        {
            p.budget_used = true;
            self.call_coop_budget_sync(Local(pb));
        }
        self.jump(&dispatch[0]);
        for (i, (c, expr)) in children.iter_mut().zip(branches).enumerate() {
            self.start_block(c.start.clone());
            self.task = Some(c.clone());
            let value = match self.lower_expr(expr, expected)? {
                LoweredVal::StrConst(text) => self.materialize_str_const(&text)?,
                other => other,
            };
            *c = self.task.take().unwrap();
            if values.first().is_some_and(|v| v.ty() != value.ty()) {
                return Err(err("race branches must return the same type"));
            }
            values.push(value);
            if parent.is_some()
                && c.budget_used
                && let Some(b) = &c.budget
            {
                self.call_coop_budget_sync(Local(b.clone()));
            }
            self.set_pc(&winner, i as i64);
            self.jump(&cleanup);
            self.start_block(c.dispatch.clone());
            self.schedule(Op::ScopeTask, C(i as i64));
            if c.budget_used
                && let Some(b) = &c.budget
            {
                let turn = self.call_coop_turn_budget();
                self.emit(MirStmt::Assign {
                    dst: b.clone(),
                    val: turn,
                });
            }
            self.dispatch(c, false);
        }
        self.start_block(round);
        if let Some(p) = parent.as_deref_mut() {
            let abort = self.fresh_bb("abort_nested_race");
            self.park_scope(p, &abort);
            self.jump(&dispatch[0]);
            self.start_block(abort);
            self.set_pc(&winner, -1);
            self.jump(&cleanup);
        } else {
            self.schedule(Op::ScopeWait, C(0));
            self.jump(&dispatch[0]);
        }
        self.start_block(cleanup);
        let ty = values[0].ty();
        let ptr = self.alloc_aggregate("race_result", &ty)?;
        for (i, (c, v)) in children.iter().zip(&values).enumerate() {
            let keep = self.fresh_bb("keep_result");
            let drop_child = self.fresh_bb("cancel_loser");
            let selected = self.compare(Local(winner.clone()), MirCmp::Eq, C(i as i64));
            self.branch(selected, &keep, &drop_child);
            self.start_block(keep);
            self.store_val_into_words(v, &ptr, 0)?;
            self.jump(&c.assembled);
            self.start_block(drop_child);
            self.schedule(Op::ScopeCancel, C(i as i64));
            self.dispatch(c, true);
            self.start_block(c.assembled.clone());
        }
        self.schedule(Op::ScopeEnd, C(0));
        if let Some(p) = parent {
            let deliver = self.fresh_bb("deliver");
            let aborted = self.fresh_bb("cancel_parent");
            let won = self.compare(Local(winner), MirCmp::Ge, C(0));
            self.branch(won, &deliver, &aborted);
            self.start_block(aborted);
            self.drop_scopes_from(p.depth);
            self.jump(&p.assembled);
            self.start_block(deliver);
            if let Some(pb) = p.budget.clone() {
                let rem = self.call_coop_turn_budget();
                self.emit(MirStmt::Assign { dst: pb, val: rem });
                self.call_coop_budget_sync(C(-1));
            }
        }
        self.load_val_from_words(&ptr, 0, &ty)
    }

    // Nested frames yield to their parent round, preserving child PCs. Restore
    // the same parked scope before normal resumption or cancellation cleanup.
    pub(super) fn park_scope(&mut self, parent: &mut Child, cancel_nested: &str) {
        self.park_scope_with_timeout(parent, cancel_nested, C(0));
    }

    pub(super) fn park_scope_with_timeout(
        &mut self,
        parent: &mut Child,
        cancel_nested: &str,
        timeout_ms: MirOperand,
    ) {
        let resume = self.fresh_bb("resume_scope");
        let cancel = self.fresh_bb("cancel_scope");
        self.schedule(Op::ScopePark, timeout_ms);
        parent.sites.push((resume.clone(), cancel.clone()));
        self.set_pc(&parent.pc, parent.sites.len() as i64);
        self.jump(&parent.next);
        self.start_block(cancel);
        self.schedule(Op::ScopeResume, C(0));
        self.jump(cancel_nested);
        self.start_block(resume);
        self.schedule(Op::ScopeResume, C(0));
    }

    fn lower_pair(
        &mut self,
        capacity: MirOperand,
        exprs: [&Expr; 2],
        swapped: bool,
        mut parent: Option<&mut Child>,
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
            assembled: if parent.is_some() {
                self.fresh_bb("nested_ack")
            } else {
                assembled.clone()
            },
            depth: self.regions.scopes.len(),
            sites: Vec::new(),
            budget: Some(self.fresh_local("coop_rem", MirType::I64)),
            budget_used: false,
        });
        for c in &children {
            self.set_pc(&c.pc, 0);
        }
        let aborting = parent
            .as_ref()
            .map(|_| self.fresh_local("cancel_join", MirType::I64));
        if let Some(aborting) = &aborting {
            self.set_pc(aborting, 0);
            let enough = self.compare(capacity, MirCmp::Ge, C(2));
            self.emit_trap_if_zero(enough, 106);
            self.schedule(Op::ScopeBeginMany, C(2));
        } else {
            self.schedule(Op::ScopeBegin, capacity);
        }
        if let Some(p) = parent.as_deref_mut()
            && let Some(pb) = p.budget.clone()
        {
            p.budget_used = true;
            self.call_coop_budget_sync(Local(pb));
        }
        self.jump(&dispatch[0]);
        let nested = parent.is_some();
        let first = self.lower_child(&mut children[0], exprs[0], nested)?;
        let second = self.lower_child(&mut children[1], exprs[1], nested)?;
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
        if let (Some(p), Some(aborting)) = (parent.as_deref_mut(), aborting) {
            let abort = self.fresh_bb("abort_nested_join");
            self.park_scope(p, &abort);
            self.jump(&dispatch[0]);
            self.start_block(abort);
            self.set_pc(&aborting, 1);
            for (i, c) in children.iter().enumerate() {
                let next = self.fresh_bb("cancel_next");
                self.schedule(Op::ScopeCancel, C(i as i64));
                self.dispatch(c, true);
                self.start_block(c.assembled.clone());
                self.branch(Local(aborting.clone()), &next, &assembled);
                self.start_block(next);
            }
            self.schedule(Op::ScopeEnd, C(0));
            self.drop_scopes_from(p.depth);
            self.jump(&p.assembled);
        } else {
            self.schedule(Op::ScopeWait, C(0));
            self.jump(&dispatch[0]);
        }
        self.start_block(assembled);
        self.schedule(Op::ScopeEnd, C(0));
        if let Some(p) = parent
            && let Some(pb) = p.budget.clone()
        {
            let rem = self.call_coop_turn_budget();
            self.emit(MirStmt::Assign { dst: pb, val: rem });
            self.call_coop_budget_sync(C(-1));
        }
        self.join_value(&children, [first, second], swapped)
    }
    fn child_dispatchers(&mut self, children: &[Child; 2]) {
        for i in 0..2 {
            let c = &children[i];
            self.start_block(c.dispatch.clone());
            self.schedule(Op::ScopeTask, C(i as i64));
            if c.budget_used
                && let Some(b) = &c.budget
            {
                let turn = self.call_coop_turn_budget();
                self.emit(MirStmt::Assign {
                    dst: b.clone(),
                    val: turn,
                });
            }
            self.dispatch(c, false);
            self.start_block(c.failed.clone());
            self.set_pc(&c.pc, FAILED);
            self.schedule(Op::ScopeCancel, C((1 - i) as i64));
            self.dispatch(&children[1 - i], true);
        }
    }
    fn lower_child(
        &mut self,
        c: &mut Child,
        expr: &Expr,
        nested: bool,
    ) -> Result<Payload, LowerError> {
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
        if nested
            && c.budget_used
            && let Some(b) = &c.budget
        {
            self.call_coop_budget_sync(Local(b.clone()));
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

#[cfg(test)]
mod tests {
    use super::*;

    fn callee(stmts: &[MirStmt]) -> &str {
        match stmts.last() {
            Some(MirStmt::Call { callee, .. }) => callee.linkage(),
            other => panic!("expected a runtime call, got {other:?}"),
        }
    }

    #[test]
    fn every_op_routes_to_its_own_symbol() {
        let mut index =
            WorkspaceIndex::new(&[], &BTreeMap::new(), &BTreeSet::new(), crate::Tests::None);
        let mut lowerer = FnLowerer {
            index: &mut index,
            subst: BTreeMap::new(),
            channel_library: false,
            std_code: false,
            variant_heads: BTreeMap::new(),
            capture_context: "routing".into(),
            ret_ty: ResolvedTy::Unit,
            ret_out_ptr: None,
            locals: BTreeMap::new(),
            vars: BTreeMap::new(),
            closures: BTreeMap::new(),
            blocks: Vec::new(),
            cur_label: "entry".into(),
            cur_stmts: Vec::new(),
            terminated: false,
            tmp_id: 0,
            bb_id: 0,
            regions: Regions::default(),
            task: None,
            inline: Vec::new(),
            group_scope: None,
            loop_stack: Vec::new(),
            ens_guards: Vec::new(),
        };
        for op in Op::ALL.iter().copied() {
            let s = op.subsystem();
            let expected = if op.writes() {
                s.output_symbol()
            } else {
                s.input_symbol()
            };
            lowerer.call_buffer(op, "buf".into(), C(0), C(0), C(0));
            assert_eq!(callee(&lowerer.cur_stmts), expected, "{op:?}");
            assert_eq!(Subsystem::from_symbol(expected), Some((s, op.writes())));
        }
        for op in [
            Op::ScopeBegin,
            Op::ScopeBeginMany,
            Op::ScopeTask,
            Op::ScopeWait,
            Op::ScopeCancel,
            Op::ScopeEnd,
            Op::ScopePark,
            Op::ScopeResume,
        ] {
            lowerer.blocks.clear();
            lowerer.cur_stmts.clear();
            lowerer.schedule(op, C(0));
            let calls: Vec<&str> = lowerer
                .blocks
                .iter()
                .flat_map(|b| &b.stmts)
                .chain(&lowerer.cur_stmts)
                .filter_map(|s| match s {
                    MirStmt::Call { callee, .. } => Some(callee.linkage()),
                    _ => None,
                })
                .collect();
            assert_eq!(calls, [op.subsystem().input_symbol()], "{op:?}");
        }
    }
}
